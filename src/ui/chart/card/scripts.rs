//! The Pine scripts on a chart card: their instances and settings, the outputs the host's runs
//! hand back, the pane buttons, and the own pane an `overlay=false` script draws in.

use super::indicator_hit::{self, Targets};
use super::*;
use crate::host::pine::chart::last_candle_is_closed;
use crate::model::SmallPrices;
use crate::model::chart::price_format::MAX_DECIMALS;
use crate::model::chart::value_format::ValueFormat;
use crate::model::pine::command::ScriptCommand;
use degenview_market_core::market::history::{PAGE, SCRIPT_DEPTH};
use degenview_pine::outputs::rebase::BarMap;
use degenview_pine::outputs::{MarkerLocation, YLocation};
use std::cell::RefCell;

/// Identifies the inputs a script pane's marker/label room was measured from.
#[derive(Clone, Copy, PartialEq, Eq)]
struct PaneRoomKey {
    pine: usize,
    visible: VisibleBars,
    slot: u32,
}

/// Identifies the pane and resolved inputs a value scale was fitted from.
#[derive(Clone, Copy, PartialEq)]
struct PaneScaleKey {
    id: u64,
    pine: usize,
    visible: VisibleBars,
    shown: usize,
    shown_len: usize,
    top: u32,
    height: u32,
    room_above: u32,
    room_below: u32,
    viewport: PaneViewport,
    zoom: u64,
}

/// Identifies the inputs a pane's value labels were written from.
#[derive(Clone, Copy, PartialEq)]
struct PaneLabelsKey {
    pine: usize,
    minimum: u64,
    maximum: u64,
    height: u32,
    gap: u32,
}

/// One pane value label: its price, its text and whether it is drawn bold.
type PaneLabelEntry = (f64, String, bool);
/// The labels of one script pane's value axis.
type PaneLabels = (PaneLabelsKey, Vec<PaneLabelEntry>);

/// What the passes of one frame reuse for the script panes.
#[derive(Default)]
struct PaneMemo {
    epoch: Option<u64>,
    rooms: Vec<(PaneRoomKey, crate::ui::pine::geometry::ScriptRoom)>,
    scales: Vec<(PaneScaleKey, PriceScale)>,
    labels: Vec<PaneLabels>,
}

thread_local! {
    static PANE_MEMO: RefCell<PaneMemo> = RefCell::new(PaneMemo::default());
}

/// Runs `f` over this frame's pane memo, if a live frame is being drawn on this thread.
fn with_pane_memo<R>(f: impl FnOnce(&mut PaneMemo) -> R) -> Option<R> {
    let epoch = crate::ui::pine::geometry::frame_epoch()?;
    PANE_MEMO.with(|cell| {
        let mut memo = cell.borrow_mut();
        if memo.epoch != Some(epoch) {
            *memo = PaneMemo {
                epoch: Some(epoch),
                ..PaneMemo::default()
            };
        }
        Some(f(&mut memo))
    })
}

/// The newest bars a card's scripts run over: `SCRIPT_DEPTH` (5,000, the bound alerts keep
/// their history to) plus one `PAGE` (1,000) of slack, never more than 6,000. Alerts use
/// `SCRIPT_DEPTH` alone, not `SCRIPT_DEPTH + PAGE`.
const SCRIPT_WINDOW: usize = SCRIPT_DEPTH + PAGE;

/// How many script panes a chart remembers the scale of before it lets go of those of removed
/// scripts.
const MAX_REMEMBERED_PANES: usize = 16;

/// Chooses the slice of the chart's `bars` its scripts run over. The window is always at most
/// [`SCRIPT_WINDOW`] bars:
/// - no visible range (or a hidden view) uses the newest `SCRIPT_WINDOW` bars;
/// - a view wholly inside that newest tail keeps the tail, so panning there does not rerun the
///   script;
/// - a view older than the tail gets a page-aligned window ending at the visible region, and
///   when the visible region is wider than `SCRIPT_WINDOW` the newer end of the visible region
///   (the tail when it reaches the newest bars) wins, so the script still draws over what is on
///   screen;
/// - a view that crosses the tail boundary gets a window covering the visible region when the
///   region fits in `SCRIPT_WINDOW` (falling back to the visible end/tail when it does not),
///   instead of dropping the visible part older than the tail.
///
/// `bars` is the chart's full series and `visible_range` the open times of its visible first
/// and last bars.
fn script_window(bars: &[Kline], visible_range: Option<(i64, i64)>) -> std::ops::Range<usize> {
    let len = bars.len();
    if len <= SCRIPT_WINDOW {
        return 0..len;
    }
    let tail_start = len - SCRIPT_WINDOW;
    let Some((first_visible, last_visible)) = visible_range else {
        return tail_start..len;
    };
    let first = bars
        .partition_point(|bar| bar.open_time < first_visible)
        .min(len);
    let last = bars
        .partition_point(|bar| bar.open_time <= last_visible)
        .min(len);
    if first >= tail_start {
        return tail_start..len;
    }
    let end_page =
        |index: usize| ((index.saturating_add(PAGE - 1)) / PAGE * PAGE).clamp(SCRIPT_WINDOW, len);
    let width = last.saturating_sub(first);
    let range = if width <= SCRIPT_WINDOW {
        let aligned_end = end_page(last);
        let start = aligned_end - SCRIPT_WINDOW;
        if start <= first {
            start..aligned_end
        } else {
            // Page-aligning the end would push the start past the visible first bar: align the
            // start instead if that still covers the visible region, else cover it exactly.
            let aligned_start = first / PAGE * PAGE;
            let start = if aligned_start + SCRIPT_WINDOW >= last {
                aligned_start
            } else {
                first
            };
            let end = (start + SCRIPT_WINDOW).min(len);
            start..end
        }
    } else {
        // The visible region is wider than the window: keep its newer end (the newest tail when
        // the view reaches the newest bars).
        let end = end_page(last);
        end - SCRIPT_WINDOW..end
    };
    debug_assert!(range.len() <= SCRIPT_WINDOW);
    range
}

/// Identifies a remapped script output: its instance/output identity, the bars' revision, and
/// both the bounded window and the full chart bars it was mapped onto.
#[derive(Clone, Copy, PartialEq, Eq)]
struct RemapKey {
    id: u64,
    output: usize,
    output_bars: usize,
    bars_revision: BarsRevision,
    window_start: usize,
    window_end: usize,
    window_bars: usize,
    window_len: usize,
    full_bars: usize,
    full_len: usize,
}

/// One visible script's output laid on the full chart bars. Kept on the card (never in a global
/// cache) so replacing a market/timeframe/revision or closing the card drops it, and bounded by
/// the number of visible scripts rather than a fixed 16 entries.
pub(super) struct ScriptRemap {
    key: RemapKey,
    /// Pins the source output so its address cannot be reused while this entry is cached.
    _source: Arc<VisualOutput>,
    mapped: Arc<VisualOutput>,
}

impl ChartCard {
    /// Drops the remapped outputs cached for this card (market/timeframe change, close/hide).
    pub(crate) fn forget_script_outputs_cache(&mut self) {
        self.script_remaps.clear();
    }

    /// A run output laid on the full chart's bars through the bounded script window. Sized and
    /// mapped as the host would have done directly on full bars, without the worker having run
    /// over them. The cache is per card and keyed by the output identity, bars revision, window
    /// range and both bar slices.
    fn remap_script_output(
        &mut self,
        id: u64,
        output: Arc<VisualOutput>,
        window: &[Kline],
        bars: &[Kline],
        range: &std::ops::Range<usize>,
    ) -> Arc<VisualOutput> {
        let key = RemapKey {
            id,
            output: Arc::as_ptr(&output) as usize,
            output_bars: output.bar_count,
            bars_revision: self.bars_revision,
            window_start: range.start,
            window_end: range.end,
            window_bars: window.as_ptr() as usize,
            window_len: window.len(),
            full_bars: bars.as_ptr() as usize,
            full_len: bars.len(),
        };
        if let Some(entry) = self.script_remaps.iter().find(|entry| entry.key == key) {
            crate::perf::count("script_remap_hits", 1);
            return Arc::clone(&entry.mapped);
        }
        crate::perf::count("script_remap_calls", 1);
        self.script_remaps.retain(|entry| entry.key.id != id);
        let Some(map) = BarMap::new(window, bars) else {
            return output;
        };
        let mapped = Arc::new((*output).clone().on_bars(&map).index_fill_gaps());
        self.script_remaps.push(ScriptRemap {
            key,
            _source: Arc::clone(&output),
            mapped: Arc::clone(&mapped),
        });
        mapped
    }

    pub fn pine_instances(&self) -> &[PineInstance] {
        &self.instances
    }

    /// An instance id this card has not given out, so a script waiting to be added, or one undo
    /// brings back, never shares another's.
    pub fn reserve_instance_id(&mut self) -> u64 {
        let held = self.instances.iter().map(|i| i.id).max().unwrap_or(0);
        self.last_instance_id = self.last_instance_id.max(held) + 1;
        self.last_instance_id
    }

    /// Puts an instance with its own reserved id on the chart, after the ones already there.
    pub fn insert_pine_instance(&mut self, instance: PineInstance) {
        self.instances.push(instance);
    }

    /// Brings a pane that fills the chart back down, so every pane and the price chart show.
    pub fn restore_panes(&mut self) {
        self.maximized_pane = None;
    }

    /// Opens a script's own pane if it is folded to its title strip.
    pub fn unfold_pane(&mut self, id: u64) {
        if let Some(instance) = self.instances.iter_mut().find(|i| i.id == id) {
            instance.pane.collapsed = false;
        }
    }

    /// Replaces every instance (restoring a saved chart).
    /// Replaces the chart's scripts. A script that stays as it was written keeps its run, its
    /// outputs and its logs: only those that go, or come back with another source, start over.
    pub fn set_pine_instances(&mut self, instances: Vec<PineInstance>) {
        let stays = |old: &PineInstance| {
            instances
                .iter()
                .any(|new| new.id == old.id && new.source == old.source)
        };
        for old in self.instances.iter().filter(|old| !stays(old)) {
            self.pine.remove(old.id);
        }
        self.instances = instances;
        self.script_remaps.clear();
        self.script_cache.clear();
        let present: std::collections::BTreeSet<u64> =
            self.instances.iter().map(|instance| instance.id).collect();
        self.pane_vertical.retain(|id, _| present.contains(id));
        self.pin_panes_on_draw.retain(|id| present.contains(id));
        self.pane_auto_ranges.retain(|id, _| present.contains(id));
        self.forget_absent_declarations();
    }

    /// Lets go of what was compiled for scripts no longer on the chart.
    fn forget_absent_declarations(&self) {
        self.declarations
            .retain(|id| self.instances.iter().any(|instance| instance.id == id));
    }

    /// Lets `update` change the scripts where they are; returns whether it changed any. The next
    /// frame runs a changed script again, keeping what it drew until then and its logging switch:
    /// unlike [`Self::set_pine_instances`], nothing is taken off the chart.
    pub fn update_pine_instances(
        &mut self,
        mut update: impl FnMut(&mut PineInstance) -> bool,
    ) -> bool {
        let mut changed = false;
        for instance in &mut self.instances {
            changed |= update(instance);
        }
        changed
    }

    /// Applies a script to the chart, after the ones already there. Returns the new instance's id.
    pub fn add_pine_instance(
        &mut self,
        script_id: Option<String>,
        name: &str,
        source: &str,
    ) -> u64 {
        let id = self.reserve_instance_id();
        self.insert_pine_instance(PineInstance::new(id, script_id, name, source));
        id
    }

    pub fn remove_pine_instance(&mut self, id: u64) {
        self.instances.retain(|instance| instance.id != id);
        self.pine.remove(id);
        self.script_cache.remove_instance(id);
        self.pane_vertical.remove(&id);
        self.pin_panes_on_draw.remove(&id);
        self.pane_auto_ranges.remove(&id);
        self.script_remaps.clear();
        self.forget_absent_declarations();
    }

    /// The value viewport of the script pane `id`: automatic unless the user placed its range.
    pub(super) fn pane_viewport(&self, id: u64) -> PaneViewport {
        self.pane_vertical.get(&id).copied().unwrap_or_default()
    }

    /// Sets a pane's value viewport, dropping the entry when it is back to Auto.
    pub(super) fn set_pane_viewport(&mut self, id: u64, viewport: PaneViewport) {
        if viewport.is_default() {
            self.pane_vertical.remove(&id);
        } else {
            self.pane_vertical.insert(id, viewport);
        }
    }

    /// The pane's remembered stretch: how far its axis drag zoomed it (`1.0` is none).
    pub(super) fn pane_zoom(&self, id: u64) -> f64 {
        self.instances
            .iter()
            .find(|instance| instance.id == id)
            .and_then(|instance| instance.pane.zoom)
            .unwrap_or(1.0)
    }

    /// Sets a pane's remembered stretch, dropping it at the natural scale.
    pub(super) fn set_pane_zoom(&mut self, id: u64, zoom: f64) {
        if let Some(instance) = self.instances.iter_mut().find(|i| i.id == id) {
            instance.pane.zoom = (zoom != 1.0).then_some(zoom);
        }
    }

    /// Whether the script pane `id` fits its values to the screen: no manual range, no axis
    /// stretch and no pin waiting for the first frame of a new market. The checked "Auto" of its
    /// axis.
    pub fn pane_fits_screen(&self, id: u64) -> bool {
        self.pane_viewport(id).is_auto()
            && !self.pin_panes_on_draw.contains(&id)
            && self.pane_zoom(id) == 1.0
    }

    /// Puts a script pane's value axis back to Auto at its natural scale.
    pub fn reset_pane_scale(&mut self, id: u64) {
        if let Some(viewport) = self.pane_vertical.get_mut(&id) {
            viewport.reset();
        }
        self.pane_vertical.remove(&id);
        self.pin_panes_on_draw.remove(&id);
        self.set_pane_zoom(id, 1.0);
    }

    /// TradingView's "Auto" on a pane: turns Auto off by holding the range the pane last drew,
    /// and on (the reset) when it is off. Before the first frame there is nothing to pin.
    pub fn toggle_pane_autoscale(&mut self, id: u64) {
        if !self.pane_fits_screen(id) {
            self.reset_pane_scale(id);
        } else if let Some(range) = self.pane_auto_ranges.get(&id).copied()
            && range.is_valid(false)
        {
            self.set_pane_viewport(
                id,
                PaneViewport {
                    manual: Some(range),
                },
            );
        }
    }

    /// The resolved value scale of the script pane `id`, fitted to what the script draws over
    /// `visible` unless the user placed its range.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn pane_scale(
        &self,
        id: u64,
        pine: &VisualOutput,
        visible: VisibleBars,
        shown: &[Kline],
        plot: Rect,
        slot: f32,
        zoom: f64,
    ) -> PriceScale {
        let viewport = self.pane_viewport(id);
        let room = pane_room(pine, visible, slot);
        let key = PaneScaleKey {
            id,
            pine: pine as *const VisualOutput as usize,
            visible,
            shown: shown.as_ptr() as usize,
            shown_len: shown.len(),
            top: plot.top().to_bits(),
            height: plot.height().to_bits(),
            room_above: room.above.to_bits(),
            room_below: room.below.to_bits(),
            viewport,
            zoom: zoom.to_bits(),
        };
        let cached = with_pane_memo(|memo| {
            memo.scales
                .iter()
                .find(|(seen, _)| *seen == key)
                .map(|(_, scale)| scale.clone())
        })
        .flatten();
        if let Some(scale) = cached {
            return scale;
        }
        crate::perf::count("pane_scale", 1);
        let (low, high) =
            crate::ui::pine::geometry::pane_domain(pine, visible, shown, PANE_VALUE_PADDING);
        let (low, high) = pane_range_from_domain(low, high, room, plot.height());
        let fitted = PriceRange::new(low, high);
        let auto = VerticalViewport { zoom, manual: None }.resolve(fitted, false);
        let range = viewport.resolve(auto);
        let scale = PriceScale::linear(range.minimum, range.maximum, plot.top(), plot.height());
        let _ = with_pane_memo(|memo| memo.scales.push((key, scale.clone())));
        scale
    }

    /// Whether the script pane `id` has a drawn, readable value scale this frame: room to show
    /// its values, a visible script that is not still waiting for its inputs, actual output to
    /// scale, and something in it to fit.
    pub(super) fn pane_can_scale(
        &self,
        id: u64,
        pine: &VisualOutput,
        visible: VisibleBars,
        shown: &[Kline],
        pane: Rect,
    ) -> bool {
        shows_values(pane)
            && !self
                .instances
                .iter()
                .any(|instance| instance.id == id && !instance.visible)
            && self.pending_script(id).is_none()
            && crate::ui::pine::geometry::pane_has_scale(pine, visible, shown)
    }

    /// [`Self::pane_scale`] when the pane has room to show its values and something to scale.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn readable_pane_scale(
        &self,
        id: u64,
        pine: &VisualOutput,
        visible: VisibleBars,
        shown: &[Kline],
        price_plot: Rect,
        pane: Rect,
        slot: f32,
        zoom: f64,
    ) -> Option<PriceScale> {
        (shows_values(pane) && crate::ui::pine::geometry::pane_has_scale(pine, visible, shown))
            .then(|| {
                self.pane_scale(
                    id,
                    pine,
                    visible,
                    shown,
                    pane_plot(price_plot, pane),
                    slot,
                    zoom,
                )
            })
    }

    /// Keeps what each script pane drew this frame, for its drawings to stay on while the script
    /// has no output (hidden, failed, or running again after an edit). A pane that drew nothing
    /// yet (a script still waiting for its inputs) keeps what it had.
    fn remember_pane_scales(&mut self, outputs: &[frame::Placed]) {
        for (output, _, id) in outputs {
            if !output.overlay && output.bar_count > 0 && *id != PREVIEW_INSTANCE {
                self.pane_scales.insert(*id, Arc::clone(output));
            }
        }
        if self.pane_scales.len() > MAX_REMEMBERED_PANES {
            let instances = &self.instances;
            self.pane_scales
                .retain(|id, _| instances.iter().any(|instance| instance.id == *id));
        }
    }

    /// The remembered output of every script pane that has none this frame (its script is hidden,
    /// failed, or has not answered since it was edited): what its scale is read from, so the
    /// pane's drawings stay where they were. A pane with an output of its own draws that.
    pub(super) fn held_pane_scales(
        &self,
        outputs: &[frame::Placed],
    ) -> HashMap<u64, Arc<VisualOutput>> {
        outputs
            .iter()
            .filter(|(output, _, id)| {
                !output.overlay && output.bar_count == 0 && *id != PREVIEW_INSTANCE
            })
            .filter_map(|(_, _, id)| Some((*id, Arc::clone(self.pane_scales.get(id)?))))
            .collect()
    }

    /// Makes the change a person or an agent asked for. Returns whether any script differs.
    pub fn apply_script_command(&mut self, command: &ScriptCommand) -> bool {
        let before = self.instances.clone();
        match command {
            ScriptCommand::Remove(id) => {
                self.remove_pine_instance(*id);
                if self.maximized_pane == Some(*id) {
                    self.maximized_pane = None;
                }
            }
            ScriptCommand::MoveTo(id, index) => self.move_pine_instance(*id, *index),
            ScriptCommand::Change(id, change) => {
                if let Some(inputs) = &change.inputs {
                    self.set_pine_instance_inputs(*id, inputs);
                }
                if let Some(style) = &change.style {
                    self.set_pine_instance_style(*id, style.clone());
                }
                if let Some(visible) = change.visible {
                    self.set_pine_visible(*id, visible);
                }
                if let Some(order) = change.order {
                    self.set_pine_visual_order(*id, order);
                }
            }
        }
        self.instances != before
    }

    /// The changes the card's own controls asked for since the last call, for the workspace to
    /// make as undo steps.
    pub fn take_script_commands(&mut self) -> Vec<ScriptCommand> {
        std::mem::take(&mut self.script_commands)
    }

    /// Does what the card's own controls asked for, at once: for a card no workspace owns, which
    /// keeps no history (the Pine Studio's preview).
    pub fn run_script_commands(&mut self) {
        for command in self.take_script_commands() {
            self.apply_script_command(&command);
        }
    }

    /// Moves an instance to `index` (clamped); draw order follows list order.
    pub fn move_pine_instance(&mut self, id: u64, index: usize) {
        if let Some(from) = self.instances.iter().position(|i| i.id == id) {
            let instance = self.instances.remove(from);
            let to = index.min(self.instances.len());
            self.instances.insert(to, instance);
        }
    }

    /// Sends an instance's visuals in front of or behind the chart's own candles; a restyle, so it
    /// never reruns the script.
    pub fn set_pine_visual_order(&mut self, id: u64, order: VisualOrder) {
        if let Some(instance) = self.instances.iter_mut().find(|i| i.id == id) {
            instance.visual_order = order;
        }
    }

    pub fn set_pine_visible(&mut self, id: u64, visible: bool) {
        if let Some(instance) = self.instances.iter_mut().find(|i| i.id == id) {
            instance.visible = visible;
        }
    }

    /// Sets an instance's style overrides; the next frame draws with them.
    pub fn set_pine_instance_style(&mut self, id: u64, overrides: HashMap<String, String>) {
        if let Some(instance) = self.instances.iter_mut().find(|i| i.id == id) {
            instance.style_overrides = overrides;
        }
    }

    /// Whether a script on this card reads the user's own data.
    pub fn pine_reads_own_data(&self) -> bool {
        self.pine.read_own_data() || self.script_cache.displayed_own_data(&self.instances)
    }

    /// What the user can restyle in an instance's output, as the script itself draws it. `None`
    /// until the script has run.
    pub fn pine_style_rows(&self, id: u64) -> Option<Vec<StyleRow>> {
        let instance = self.instances.iter().find(|instance| instance.id == id)?;
        self.pine
            .style_rows(instance)
            .or_else(|| self.script_cache.style_rows(instance, self.timeframe))
    }

    /// Sets an instance's input overrides; its next run uses them.
    pub fn set_pine_instance_inputs(&mut self, id: u64, inputs: &HashMap<String, InputValue>) {
        if let Some(instance) = self.instances.iter_mut().find(|i| i.id == id) {
            instance.set_input_values(inputs);
        }
    }

    /// The messages an instance's script wrote with `log.*()` in its current run.
    pub fn pine_logs(&self, id: u64) -> Option<PineLogs<'_>> {
        self.pine.logs(id)
    }

    /// Forgets the messages kept for an instance's run. The run goes on and writes more.
    pub fn clear_pine_logs(&mut self, id: u64) {
        self.pine.clear_logs(id);
    }

    /// Whether an instance keeps the messages it writes in realtime.
    pub fn pine_logging(&self, id: u64) -> bool {
        self.pine.logging(id)
    }

    /// Turns the keeping of an instance's realtime messages on or off. Messages already kept stay.
    pub fn set_pine_logging(&mut self, id: u64, enabled: bool) {
        self.pine.set_logging(id, enabled);
    }

    /// Whether a script on this chart is visible, so it runs: the chart is asked for the history
    /// scripts are meant to run over.
    pub fn runs_scripts(&self) -> bool {
        self.instances.iter().any(|instance| instance.visible)
    }

    /// Whether the visible scripts are held back until the chart's history is complete.
    #[cfg(test)]
    pub(crate) fn scripts_waiting(&self) -> bool {
        self.scripts_waiting
    }

    /// Holds the visible scripts back (`waiting`) or lets them start on the bars now held.
    /// Entering the wait drops the runs and pane geometry of the bars they were over, so no
    /// output of another timeframe or an incomplete history stays on screen.
    pub(crate) fn set_scripts_waiting(&mut self, waiting: bool) {
        if self.scripts_waiting == waiting {
            return;
        }
        self.scripts_waiting = waiting;
        if waiting {
            crate::perf::count("scripts_wait_begin", 1);
            self.stop_scripts();
        } else {
            crate::perf::count("scripts_wait_end", 1);
        }
    }

    /// Drops every script run and the geometry derived from its output (a market/timeframe change
    /// or a fresh history behind the candles); the scripts start again when next drawn.
    pub(crate) fn stop_scripts(&mut self) {
        self.pine.stop_all();
        self.forget_script_outputs_cache();
        self.script_cache.clear_displayed();
        self.script_extent = OverlayExtent::default();
        self.pane_auto_ranges.clear();
        self.pane_ids.clear();
    }

    /// Drops the cached ready-made outputs of one timeframe (its history was rewritten, restarted
    /// or emptied): the old values must not stand over bars that now mean something else.
    pub(crate) fn invalidate_script_outputs(&mut self, timeframe: Timeframe) {
        self.script_cache.invalidate_timeframe(timeframe);
    }

    pub fn pine_status(&self, id: u64) -> Option<InstanceStatus<'_>> {
        self.pine
            .status(id)
            .or_else(|| self.script_cache.displayed_status(id, &self.instances))
    }

    /// [`Self::pine_status`] of `instance` as it is applied now, on the chart of `symbol` from
    /// `candles` on `timeframe`: `None` where the last run is of something else, as on a chart no
    /// frame has drawn since it changed.
    pub fn current_pine_status(
        &self,
        instance: &PineInstance,
        symbol: &str,
        source: DataSource,
        timeframe: Timeframe,
        candles: &[Kline],
    ) -> Option<InstanceStatus<'_>> {
        let series = self.pine_series(symbol, source, Some(timeframe), candles);
        self.pine
            .status_of(instance, &series)
            .or_else(|| self.script_cache.status_for(instance, &series))
    }

    /// Whether the instance's latest run has been going on long enough to show a busy state. A
    /// hidden instance has no run, so it is never busy.
    pub fn pine_busy(&self, id: u64, now: Instant) -> bool {
        self.pine.busy(id, now)
    }

    /// Which request `id`'s script run is on, if it has one.
    #[cfg(test)]
    pub(crate) fn pine_generation_for_tests(&self, id: u64) -> Option<u64> {
        self.pine.generation_for_tests(id)
    }

    /// `(worker updates, worker rebuilds)` of `id`'s script run, if it has one.
    #[cfg(test)]
    pub(crate) fn pine_worker_counts_for_tests(&self, id: u64) -> Option<(u64, u64)> {
        self.pine.worker_counts_for_tests(id)
    }

    #[cfg(test)]
    pub(crate) fn pine_series_for_tests(
        &self,
        symbol: &str,
        source: DataSource,
        timeframe: Timeframe,
        candles: &[Kline],
    ) -> Series {
        self.pine_series(symbol, source, Some(timeframe), candles)
    }

    #[cfg(test)]
    pub(crate) fn script_cache_series_count_for_tests(&self) -> usize {
        self.script_cache.series_count()
    }

    #[cfg(test)]
    pub(crate) fn script_cache_entry_count_for_tests(&self) -> usize {
        self.script_cache.entry_count()
    }

    #[cfg(test)]
    pub(crate) fn script_cache_has_entry_for_tests(&self, series: &Series, id: u64) -> bool {
        self.script_cache.has_entry(series, id)
    }

    #[cfg(test)]
    pub(crate) fn script_cache_entry_matches_instance_for_tests(
        &self,
        series: &Series,
        instance: &PineInstance,
    ) -> Option<bool> {
        self.script_cache
            .entry_matches_instance_for_tests(series, instance)
    }

    #[cfg(test)]
    pub(crate) fn script_cache_timeframes_for_tests(&self) -> Vec<Option<Timeframe>> {
        self.script_cache.series_timeframes()
    }

    #[cfg(test)]
    pub(crate) fn script_cache_stored_window_for_tests(
        &self,
        series: &Series,
    ) -> Option<Arc<Vec<Kline>>> {
        self.script_cache.stored_window(series)
    }

    #[cfg(test)]
    pub(crate) fn script_cache_entry_bars_for_tests(
        &self,
        series: &Series,
        id: u64,
    ) -> Option<Arc<Vec<Kline>>> {
        self.script_cache.entry_bars(series, id)
    }

    #[cfg(test)]
    pub(crate) fn script_cache_styled_arc_for_tests(
        &mut self,
        series: &Series,
        window: &[Kline],
        instance: &PineInstance,
    ) -> Option<Arc<VisualOutput>> {
        self.script_cache.styled_arc(series, window, instance)
    }

    #[cfg(test)]
    pub(crate) fn remapped_output_for_tests(&self, id: u64) -> Option<Arc<VisualOutput>> {
        self.script_remaps
            .iter()
            .find(|entry| entry.key.id == id)
            .map(|entry| Arc::clone(&entry.mapped))
    }

    // The single-script preview (Pine Studio): one instance, id 0, that keeps its last good
    // output while a newer source fails to run.

    /// Makes this card Pine Studio's preview chart (see the `preview` field).
    pub fn set_preview(&mut self) {
        self.preview = true;
        self.script_cache.clear();
    }

    /// Where the last frame's status line and legend ended: what is laid over the chart stands
    /// under it.
    pub fn readouts_bottom(&self) -> f32 {
        self.readouts_bottom.get()
    }

    /// Sets (or clears) the one script the preview chart runs.
    pub fn set_pine_source(&mut self, source: Option<String>) {
        self.script_cache.clear();
        match source {
            Some(source) => match self.instances.first_mut() {
                Some(instance) if instance.id == PREVIEW_INSTANCE => {
                    instance.source = source.into()
                }
                _ => {
                    let mut instance =
                        PineInstance::new(PREVIEW_INSTANCE, None, "Preview", &source);
                    instance.set_input_values(&self.preview_inputs);
                    self.instances = vec![instance];
                    self.script_remaps.clear();
                    self.forget_absent_declarations();
                    self.pine.stop_all();
                }
            },
            None => {
                self.instances.clear();
                self.pane_vertical.clear();
                self.pin_panes_on_draw.clear();
                self.pane_auto_ranges.clear();
                self.script_remaps.clear();
                self.forget_absent_declarations();
                self.pine.stop_all();
            }
        }
        let present: std::collections::BTreeSet<u64> =
            self.instances.iter().map(|instance| instance.id).collect();
        self.pane_vertical.retain(|id, _| present.contains(id));
        self.pin_panes_on_draw.retain(|id| present.contains(id));
        self.pane_auto_ranges.retain(|id, _| present.contains(id));
    }

    /// Sets the input overrides the preview script runs with.
    pub fn set_pine_inputs(&mut self, inputs: HashMap<String, InputValue>) {
        self.set_pine_instance_inputs(PREVIEW_INSTANCE, &inputs);
        self.preview_inputs = inputs;
    }

    /// The preview run's runtime failure, if it stopped early.
    pub fn pine_error(&self) -> Option<&Diagnostic> {
        self.pine.error(PREVIEW_INSTANCE)
    }

    /// Whether a preview run has finished cleanly, so a later failure leaves real output up.
    pub fn has_valid_pine_output(&self) -> bool {
        self.pine.has_valid_output(PREVIEW_INSTANCE)
    }

    /// The preview run's output (strategy report, alerts), for the Report tab.
    pub fn pine_visual(&self) -> Option<&VisualOutput> {
        self.pine.output(PREVIEW_INSTANCE)
    }

    /// [`Self::pine_visual`] with the bars it was computed over.
    pub fn pine_computed(&self) -> Option<(&VisualOutput, &[Kline])> {
        self.pine.computed(PREVIEW_INSTANCE)
    }

    /// What the scripts run over when the chart draws `symbol` from `candles` on `timeframe`.
    pub(super) fn pine_series(
        &self,
        symbol: &str,
        source: DataSource,
        timeframe: Option<Timeframe>,
        candles: &[Kline],
    ) -> Series {
        let chart_type = self.plotted_type(source);
        let construction = self.construction_of(chart_type);
        Series {
            symbol: body::symbol_info(symbol, source, chart_type, self.session),
            timeframe,
            construction,
            bar_seconds: body::source_bar_seconds(candles, timeframe, construction.is_some()),
        }
    }

    /// What `chart.bg_color` and `chart.fg_color` read: the background this chart is drawn with,
    /// its own or the theme's, and a foreground readable on it.
    pub fn script_theme(&self) -> ChartTheme {
        CanvasStyle::resolve(&self.appearance.canvas)
            .fill
            .script_theme(theme::background())
    }

    /// The visible instances' outputs in order, from the runs the host keeps for them: this frame
    /// hands them the bars it draws, so a run starts again when what the script reads changed.
    ///
    /// The runs are handed a bounded window of the chart's bars (the newest [`SCRIPT_WINDOW`], or
    /// the visible region when panned further back), not the whole held history. Their outputs are
    /// laid back on the chart's full bars so drawing and panning see the same bar numbers as before.
    pub(super) fn pine_outputs(
        &mut self,
        ctx: &egui::Context,
        series: Series,
        bars: &[Kline],
    ) -> Vec<frame::Placed> {
        if self.scripts_waiting {
            crate::perf::count("scripts_wait_frames", 1);
            if self.preview {
                self.script_remaps.clear();
                return Vec::new();
            }
            let visible_range = self.visible_open_range(bars);
            let range = script_window(bars, visible_range);
            let window = &bars[range.clone()];
            let outputs = self
                .script_cache
                .waiting_outputs(&series, window, &self.instances);
            if outputs.is_empty() {
                self.script_cache.clear_displayed();
                self.script_remaps.clear();
                return Vec::new();
            }
            // The cached output of the same series still stands over the incomplete history: no
            // worker runs until the history is ready.
            self.script_cache.set_displayed(Some(series));
            let truncated = range.start > 0 || range.end < bars.len();
            return self.place_script_outputs(outputs, window, bars, &range, truncated);
        }
        let visible_range = self.visible_open_range(bars);
        // Pine Studio's preview chooses its own history range (up to 99,000 bars), so only a
        // workspace chart's scripts are bounded to the recent tail.
        let range = if self.preview {
            0..bars.len()
        } else {
            script_window(bars, visible_range)
        };
        let window = &bars[range.clone()];
        crate::perf::count("script_window_bars", window.len() as u64);
        let truncated = range.start > 0 || range.end < bars.len();
        if truncated {
            crate::perf::count("script_window_truncated", 1);
        }
        let theme = self.script_theme();
        let cache_enabled = !self.preview;
        let now_ms = crate::clock::now_ms();
        let last_is_closed = last_candle_is_closed(window, series.symbol.market_time_ms(now_ms));
        if cache_enabled && self.pine.is_empty() {
            let stamp = self.script_cache.stamp_for(window, self.bars_revision);
            if let Some(outputs) = self.script_cache.fresh_outputs(
                &series,
                window,
                stamp,
                theme,
                visible_range,
                last_is_closed,
                &self.instances,
            ) {
                self.script_cache.set_displayed(Some(series));
                return self.place_script_outputs(outputs, window, bars, &range, truncated);
            }
        }
        let chart = ChartFrame {
            bars: window,
            bars_revision: self.bars_revision,
            series: series.clone(),
            theme,
            visible_range,
        };
        let run_outputs = self.pine.update(ctx, &chart, &self.instances);
        if cache_enabled {
            let captures = self.pine.take_cache_captures(&series);
            if !captures.is_empty() {
                let stamp = self.script_cache.stamp_for(window, self.bars_revision);
                for capture in captures {
                    self.script_cache
                        .store_capture(&series, stamp, window, capture);
                }
            }
        }
        let mut run_outputs: HashMap<u64, (Arc<VisualOutput>, VisualOrder)> = run_outputs
            .into_iter()
            .map(|(output, order, id)| (id, (output, order)))
            .collect();
        let mut outputs = Vec::new();
        let mut used_cache = false;
        for instance in self.instances.iter().filter(|instance| instance.visible) {
            let run_output = run_outputs.remove(&instance.id);
            if let Some((output, _)) = &run_output
                && self.pine.has_output_for_series(instance.id, &series)
            {
                outputs.push((Arc::clone(output), instance.visual_order, instance.id));
                continue;
            }
            if cache_enabled
                && let Some(output) = self.script_cache.styled_entry(&series, window, instance)
            {
                used_cache = true;
                outputs.push((output, instance.visual_order, instance.id));
                continue;
            }
            if let Some((output, _)) = run_output {
                outputs.push((output, instance.visual_order, instance.id));
            }
        }
        if cache_enabled && used_cache {
            self.script_cache.set_displayed(Some(series));
        } else {
            self.script_cache.clear_displayed();
        }
        self.place_script_outputs(outputs, window, bars, &range, truncated)
    }

    /// Remaps outputs computed over the bounded script window onto the full chart bars, fills in
    /// the empty panes of scripts without an output, and adds the pending pane scripts.
    fn place_script_outputs(
        &mut self,
        outputs: Vec<frame::Placed>,
        window: &[Kline],
        bars: &[Kline],
        range: &std::ops::Range<usize>,
        truncated: bool,
    ) -> Vec<frame::Placed> {
        let mut remapped = Vec::with_capacity(outputs.len());
        let mut kept_ids = Vec::new();
        for (output, order, id) in outputs {
            let output = if truncated {
                kept_ids.push(id);
                self.remap_script_output(id, output, window, bars, range)
            } else {
                output
            };
            remapped.push((output, order, id));
        }
        if truncated {
            // One cache entry per visible script output; entries of removed scripts go.
            self.script_remaps
                .retain(|entry| kept_ids.contains(&entry.key.id));
        } else {
            self.script_remaps.clear();
        }
        self.remember_pane_scales(&remapped);
        let mut outputs = self.with_empty_panes(remapped);
        // A script waiting for its inputs that draws under the chart has its pane already, empty.
        outputs.extend(
            self.setup
                .pending
                .iter()
                .filter(|pending| !pending.overlay)
                .map(|pending| (Arc::default(), VisualOrder::Script, pending.id)),
        );
        outputs
    }

    /// `outputs`, in the order of the scripts, with an empty one for every script that draws
    /// under the chart and has none: a hidden script keeps its pane, and one not yet run has it
    /// from the start.
    pub(super) fn with_empty_panes(&self, outputs: Vec<frame::Placed>) -> Vec<frame::Placed> {
        let mut rest = outputs.into_iter().peekable();
        let mut placed = Vec::new();
        for instance in &self.instances {
            let before = placed.len();
            while let Some(output) = rest.next_if(|(_, _, id)| *id == instance.id) {
                placed.push(output);
            }
            if placed.len() > before || instance.id == PREVIEW_INSTANCE {
                continue;
            }
            let declared = self.declarations.of_instance(instance.id, &instance.source);
            if declared.valid && !declared.overlay {
                placed.push((Arc::default(), VisualOrder::Script, instance.id));
            }
        }
        placed.extend(rest);
        placed
    }

    /// Takes a pane button. Order and removal change the chart's scripts, which the workspace does
    /// (`take_script_commands`); folding and maximizing are the pane's own layout.
    pub(super) fn apply_pane_action(&mut self, id: u64, action: PaneAction) {
        match action {
            PaneAction::MoveUp | PaneAction::MoveDown => {
                let Some(position) = self.pane_ids.iter().position(|pane| *pane == id) else {
                    return;
                };
                let neighbour = if action == PaneAction::MoveUp {
                    position.checked_sub(1)
                } else {
                    Some(position + 1)
                }
                .and_then(|index| self.pane_ids.get(index).copied());
                // Panes are drawn in the order of their scripts, so a pane trades places with its
                // neighbour by taking the neighbour's place in the instance list.
                if let Some(other) = neighbour
                    && let Some(index) = self.instances.iter().position(|i| i.id == other)
                {
                    self.script_commands.push(ScriptCommand::MoveTo(id, index));
                    // The next click, before the next frame, sees the new order.
                    if let Some(at) = self.pane_ids.iter().position(|pane| *pane == other) {
                        self.pane_ids.swap(position, at);
                    }
                }
            }
            PaneAction::ToggleCollapse => {
                if let Some(instance) = self.instances.iter_mut().find(|i| i.id == id) {
                    instance.pane.collapsed = !instance.pane.collapsed;
                }
                if self.maximized_pane == Some(id) {
                    self.maximized_pane = None;
                }
            }
            PaneAction::ToggleMaximize => {
                if self.maximized_pane == Some(id) {
                    self.maximized_pane = None;
                } else {
                    // A maximized pane is expanded: that is the state it returns to.
                    if let Some(instance) = self.instances.iter_mut().find(|i| i.id == id) {
                        instance.pane.collapsed = false;
                    }
                    self.maximized_pane = Some(id);
                }
            }
            PaneAction::Remove => self.script_commands.push(ScriptCommand::Remove(id)),
        }
    }

    /// Collapses every visible pane if any is expanded, or expands them all if all are collapsed.
    pub(super) fn toggle_all_panes_collapsed(&mut self) {
        if self.pane_ids.is_empty() {
            return;
        }
        let any_expanded = self
            .instances
            .iter()
            .any(|i| self.pane_ids.contains(&i.id) && !i.pane.collapsed);
        let target = any_expanded;
        for instance in &mut self.instances {
            if self.pane_ids.contains(&instance.id) {
                instance.pane.collapsed = target;
            }
        }
    }
}

/// Whether a script pane drawn in `rect` shows its values, and is not shrunk to its title strip.
pub(super) fn shows_values(rect: egui::Rect) -> bool {
    rect.height() > crate::model::chart::canvas::COLLAPSED_PANE_HEIGHT
}

/// The hidden scale of an overlay with `scale = scale.none`: fitted to the values it has on the
/// bars `visible` shows, and laid across the band of the price scale `band` with the chart's own
/// margins, so the overlay sits where a second price scale would put it. It is linear whatever
/// the price axis does, and nothing on screen reads it. Its `location.absolute` markers and its
/// labels at a price get their room here, as what hangs off a candle does on the price axis.
pub(super) fn own_scale(
    pine: &VisualOutput,
    visible: VisibleBars,
    margins: chart::canvas::ChartMargins,
    band: &PriceScale,
    slot: f32,
) -> PriceScale {
    let (low, high) = crate::ui::pine::geometry::pane_value_range(pine, visible, 0.0);
    use crate::ui::pine::geometry::{label_room, marker_room, shown_labels, shown_markers};
    let markers = shown_markers(pine, visible).filter(|m| m.location == MarkerLocation::Absolute);
    let labels = shown_labels(pine, visible).filter(|label| label.yloc == YLocation::Price);
    let room = marker_room(markers, slot).max(label_room(labels, slot));
    let (above, below) = room_shares(room, band.height);
    let (minimum, maximum) = chart::canvas::price_range(low, high, margins, (above, below), false);
    PriceScale::linear(minimum, maximum, band.top, band.height)
}

/// How a script's pane writes its numbers: as its declaration says, else with places chosen for
/// the value.
pub(super) fn pane_format(pine: &VisualOutput) -> ValueFormat {
    ValueFormat::declared(pine.format.as_deref(), pine.precision, PriceFormat::AUTO)
}

/// The value labels a script pane writes on its axis, with the value each stands at and whether it
/// is bold. The painter and the axis width both read this, so the axis is as wide as the labels it
/// draws. `scale` is the pane's resolved scale, so the labels follow a range placed by hand.
pub(super) fn pane_labels(
    pine: &VisualOutput,
    scale: &PriceScale,
    style: &CanvasStyle,
) -> Vec<(f64, String, bool)> {
    let initial_gap = style.price_label_gap();
    let key = PaneLabelsKey {
        pine: pine as *const VisualOutput as usize,
        minimum: scale.minimum.to_bits(),
        maximum: scale.maximum.to_bits(),
        height: scale.height.to_bits(),
        gap: initial_gap.to_bits(),
    };
    let cached = with_pane_memo(|memo| {
        memo.labels
            .iter()
            .find(|(seen, _)| *seen == key)
            .map(|(_, labels)| labels.clone())
    })
    .flatten();
    if let Some(labels) = cached {
        return labels;
    }
    crate::perf::count("pane_labels", 1);
    let (low, high) = (scale.minimum, scale.maximum);
    let plot_height = scale.height;
    let y = |value: f64| (f64::from(plot_height) * (high - value) / (high - low)) as f32;
    // A pane is short: it keeps at least two labels, closer together if it must.
    let mut gap = initial_gap;
    let mut marks = Vec::new();
    for _ in 0..4 {
        marks = degenview_chart_core::axis::price::marks(
            &degenview_chart_core::axis::price::PriceAxis {
                top: high,
                bottom: low,
                height: plot_height,
                min_gap: gap,
                decimals: None,
                logarithmic: false,
                y: &y,
            },
        );
        if marks.len() >= 2 {
            break;
        }
        gap /= 2.0;
    }
    let ticks: Vec<f64> = marks.iter().map(|mark| mark.value).collect();
    let step = tick_step(&ticks);
    let format = pane_format(pine);
    let labels: Vec<(f64, String, bool)> = marks
        .into_iter()
        .map(|mark| {
            // A tick that is zero up to rounding is zero: "0", not eight decimals of nothing, or
            // zero as the declared format writes it, never "-0".
            let zero = mark.value.abs() < (high - low).abs() * 1e-9;
            let label = match format {
                ValueFormat::Price(_) if zero => "0".to_owned(),
                _ => format.tick(if zero { 0.0 } else { mark.value }, step),
            };
            (mark.value, label, mark.bold)
        })
        .collect();
    let _ = with_pane_memo(|memo| memo.labels.push((key, labels.clone())));
    labels
}

/// Points a script pane leaves above and below its values, for the outermost axis labels.
pub(super) const PANE_INSET: f32 = 6.0;

/// Share of a pane's value range padded above and below: 0.5%, not the 10% a price chart uses.
/// The oscillator then fills the pane instead of collapsing into a thin band in its middle.
const PANE_VALUE_PADDING: f64 = 0.005;

/// The part of a script pane its values are drawn in: top and bottom leave just enough room for
/// the outermost axis labels.
pub(super) fn pane_plot(price_plot: Rect, pane: Rect) -> Rect {
    Rect::from_min_max(
        Pos2::new(price_plot.left(), pane.top() + PANE_INSET),
        Pos2::new(price_plot.right(), pane.bottom() - PANE_INSET),
    )
}

/// `room` over and under a scale `height` points high, as shares of it.
fn room_shares(room: crate::ui::pine::geometry::ScriptRoom, height: f32) -> (f64, f64) {
    let height = f64::from(height.max(1.0));
    (
        f64::from(room.above) / height,
        f64::from(room.below) / height,
    )
}

/// The room a script pane keeps past its values for the markers and labels it draws on the
/// `visible` bars, at `slot` points from bar to bar.
fn pane_room(
    pine: &VisualOutput,
    visible: VisibleBars,
    slot: f32,
) -> crate::ui::pine::geometry::ScriptRoom {
    let key = PaneRoomKey {
        pine: pine as *const VisualOutput as usize,
        visible,
        slot: slot.to_bits(),
    };
    let cached = with_pane_memo(|memo| {
        memo.rooms
            .iter()
            .find(|(seen, _)| *seen == key)
            .map(|(_, room)| *room)
    })
    .flatten();
    if let Some(room) = cached {
        return room;
    }
    let room = {
        use crate::ui::pine::geometry::{label_room, marker_room, shown_labels, shown_markers};
        marker_room(shown_markers(pine, visible), slot)
            .max(label_room(shown_labels(pine, visible), slot))
    };
    let _ = with_pane_memo(|memo| memo.rooms.push((key, room)));
    room
}

/// A pane's value range from its padded domain, its marker/label room and plot height.
fn pane_range_from_domain(
    low: f64,
    high: f64,
    room: crate::ui::pine::geometry::ScriptRoom,
    height: f32,
) -> (f64, f64) {
    let (above, below) = room_shares(room, height);
    // The room gives way as on the price axis, here the padding being the margins.
    let spare = chart::canvas::MARKER_ROOM_SHARE
        * (1.0 - 2.0 * PANE_VALUE_PADDING / (1.0 + 2.0 * PANE_VALUE_PADDING));
    let fit = (spare / (above + below)).min(1.0);
    let (above, below) = (above * fit, below * fit);
    let total = (high - low) / (1.0 - above - below);
    (low - total * below, high + total * above)
}

/// The values at the bottom and top of a script pane `height` points high with `slot` points
/// from bar to bar: what the script draws and the chart prices it hangs things off, padded, with
/// room past them for its markers and labels; then stretched by `zoom`, the pane's axis drag.
fn pane_range(
    pine: &VisualOutput,
    visible: VisibleBars,
    shown: &[Kline],
    height: f32,
    slot: f32,
    zoom: f64,
) -> (f64, f64) {
    let (low, high) =
        crate::ui::pine::geometry::pane_domain(pine, visible, shown, PANE_VALUE_PADDING);
    let room = pane_room(pine, visible, slot);
    let (low, high) = pane_range_from_domain(low, high, room, height);
    let fitted = PriceRange::new(low, high);
    let shown = VerticalViewport { zoom, manual: None }.resolve(fitted, false);
    (shown.minimum, shown.maximum)
}

/// The automatic value range of a script pane, fitted to what the script draws over the
/// `visible` bars in a plot `height` points tall, stretched by `zoom` when the axis was dragged.
pub(super) fn pane_auto_range(
    pine: &VisualOutput,
    visible: VisibleBars,
    shown: &[Kline],
    height: f32,
    slot: f32,
    zoom: f64,
) -> PriceRange {
    let (low, high) = pane_range(pine, visible, shown, height, slot, zoom);
    PriceRange::new(low, high)
}

/// The range a script pane shows: its placed range if it has one, else the automatic range.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn pane_range_with(
    viewport: PaneViewport,
    pine: &VisualOutput,
    visible: VisibleBars,
    shown: &[Kline],
    plot: Rect,
    slot: f32,
    zoom: f64,
) -> PriceRange {
    let auto = pane_auto_range(pine, visible, shown, plot.height(), slot, zoom);
    viewport.resolve(auto)
}

/// The value scale of a script pane in `plot`: the automatic range fitted to what the script
/// draws over the `visible` bars, unless the user placed the pane's range.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn pane_scale_with(
    viewport: PaneViewport,
    pine: &VisualOutput,
    visible: VisibleBars,
    shown: &[Kline],
    plot: Rect,
    slot: f32,
    zoom: f64,
) -> PriceScale {
    let range = pane_range_with(viewport, pine, visible, shown, plot, slot, zoom);
    PriceScale::linear(range.minimum, range.maximum, plot.top(), plot.height())
}

/// The value scale of a script pane, fitted to what the script draws over the `visible` bars.
#[cfg_attr(not(test), allow(dead_code))]
#[allow(dead_code)]
pub(super) fn pane_scale(
    pine: &VisualOutput,
    visible: VisibleBars,
    shown: &[Kline],
    plot: Rect,
    slot: f32,
    zoom: f64,
) -> PriceScale {
    pane_scale_with(
        PaneViewport::default(),
        pine,
        visible,
        shown,
        plot,
        slot,
        zoom,
    )
}

/// The scale a value can be read on in the script pane at `pane`. A folded pane, and one with
/// nothing to scale (a script still waiting for its inputs), has none.
#[allow(dead_code)]
pub(super) fn readable_pane_scale(
    pine: &VisualOutput,
    visible: VisibleBars,
    shown: &[Kline],
    price_plot: Rect,
    pane: Rect,
    slot: f32,
    zoom: f64,
) -> Option<PriceScale> {
    (shows_values(pane) && crate::ui::pine::geometry::pane_has_scale(pine, visible, shown)).then(
        || {
            let plot = pane_plot(price_plot, pane);
            pane_scale(pine, visible, shown, plot, slot, zoom)
        },
    )
}

/// A script pane a drawing can be made on or picked in: where its values are drawn and the scale
/// they are read on.
#[allow(dead_code)]
pub(super) struct PaneInput {
    /// The script's instance id, which the pane's drawings are filed under.
    pub id: u64,
    /// The pane, with its axis.
    pub rect: Rect,
    /// The part of it the values are drawn in.
    pub area: Rect,
    pub scale: PriceScale,
    pub format: PriceFormat,
}

impl PaneInput {
    /// The step one arrow key moves a drawing by, in the pane's own values: a unit of the last
    /// place its values are written with.
    #[allow(dead_code)]
    pub(super) fn step(&self) -> f64 {
        10f64.powi(-i32::from(self.format.decimals.unwrap_or(0)))
    }
}

/// The panes that show values and can have drawings: not a folded one, one with nothing to scale
/// yet, or the preview of a script being written.
#[allow(dead_code)]
pub(super) fn pane_inputs(
    pane_rects: &[Rect],
    specs: &[PaneSpec],
    outputs: &[(u64, &Arc<VisualOutput>)],
    bars: &[Kline],
    view: &super::view::View,
    price_plot: Rect,
) -> Vec<PaneInput> {
    let shown = &bars[view.start..view.end];
    pane_rects
        .iter()
        .zip(specs)
        .zip(outputs)
        .filter(|(_, (id, _))| *id != PREVIEW_INSTANCE)
        .filter_map(|((rect, spec), (id, pine))| {
            let scale = readable_pane_scale(
                pine,
                view.visible,
                shown,
                price_plot,
                *rect,
                view.slot_width,
                spec.zoom,
            )?;
            Some(PaneInput {
                id: *id,
                rect: *rect,
                area: pane_plot(price_plot, *rect),
                format: pane_price_format(pine, &scale),
                scale,
            })
        })
        .collect()
}

/// The crosshair's tag for a value in the pane of `pine`: in the script's declared format. A
/// script's values are not prices, so without one the chart's price format is not theirs either:
/// one pane writes every tag with the same places, taken from its range: a thousandth of it or
/// finer, which is finer than a pointer can aim. So a value near zero on a wide range is not given
/// digits nobody can mean, and the longest tag is at one of the range's ends.
pub(super) fn pane_tag_label(pine: &VisualOutput, scale: &PriceScale, value: f64) -> String {
    match pane_format(pine) {
        ValueFormat::Price(_) => {
            let span = (scale.maximum - scale.minimum).abs();
            let places = (3.0 - span.log10().floor()).clamp(0.0, f64::from(MAX_DECIMALS)) as u8;
            let format = PriceFormat {
                decimals: Some(places),
                small: SmallPrices::Decimals,
                in_units: false,
            };
            scale.tag_label(format, value)
        }
        declared => declared.text(Some(value)),
    }
}

/// The places a pane's values are written with when its script declares none: from its range.
fn range_format(scale: &PriceScale) -> PriceFormat {
    let span = (scale.maximum - scale.minimum).abs();
    let places = (3.0 - span.log10().floor()).clamp(0.0, f64::from(MAX_DECIMALS)) as u8;
    PriceFormat {
        decimals: Some(places),
        small: SmallPrices::Decimals,
        in_units: false,
    }
}

/// How a drawing on the pane of `pine` writes a value (a line's tag, a ruler's readout, a
/// level's label): with the places the script declares, else those its range calls for. Units of
/// a declared percent or volume format are not written: a drawing's labels are plain numbers.
pub(super) fn pane_price_format(pine: &VisualOutput, scale: &PriceScale) -> PriceFormat {
    match pane_format(pine) {
        ValueFormat::Fixed(places) | ValueFormat::Percent(places) => PriceFormat {
            decimals: Some(places),
            small: SmallPrices::Decimals,
            in_units: false,
        },
        ValueFormat::Price(_) | ValueFormat::Volume => range_format(scale),
    }
}

/// A script pane whose value axis can be stretched.
#[allow(dead_code)]
pub(super) struct PaneAxis {
    /// The script's instance id.
    pub id: u64,
    /// The pane, with its axis.
    pub rect: Rect,
    /// The part of it the values are drawn in.
    pub area: Rect,
}

/// The panes whose axis answers a drag: those that show values and write them, so not a folded
/// one, one standing on a remembered scale, or the preview of a script being written.
pub(super) fn pane_axes(layout: &frame::FrameLayout) -> Vec<PaneAxis> {
    layout
        .pane_rects
        .iter()
        .zip(&layout.pane_outputs)
        .filter(|(rect, (id, pine))| {
            *id != PREVIEW_INSTANCE && pine.bar_count > 0 && shows_values(**rect)
        })
        .map(|(rect, (id, _))| PaneAxis {
            id: *id,
            rect: *rect,
            area: pane_plot(layout.plot, *rect),
        })
        .collect()
}

/// Paints one script pane with the resolved value scale `scale`: its grid, axis labels, the
/// script's layer and the user's drawings around it (under and over the script's own plots).
#[allow(clippy::too_many_arguments)]
fn paint_script_pane(
    painter: &egui::Painter,
    pane: Rect,
    plot: Rect,
    pine: &VisualOutput,
    shown: &[Kline],
    visible: VisibleBars,
    slot_width: f32,
    scale: PriceScale,
    labels: Vec<(f64, String, bool)>,
    x_for_index: &dyn Fn(i64) -> f32,
    width_for: &dyn Fn(i64) -> f32,
    style: &CanvasStyle,
    tick_xs: &[f32],
    pointer: Option<Pos2>,
    click: Option<Pos2>,
    drawings: &mut dyn FnMut(Pass, &egui::Painter, Rect, &PriceScale),
) -> DrawnPane {
    let y_for = |value: f64| scale.y(value);
    if let Some(grid) = style.vertical_grid {
        for x in tick_xs {
            if *x >= plot.left() && *x <= plot.right() {
                canvas::vertical(painter, *x, (plot.top(), plot.bottom()), grid);
            }
        }
    }
    for (value, label, bold) in labels {
        let y = y_for(value);
        if !y.is_finite() || y < plot.top() - 0.5 || y > plot.bottom() + 0.5 {
            continue;
        }
        if let Some(grid) = style.horizontal_grid {
            canvas::horizontal(painter, (plot.left(), plot.right()), y, grid);
        }
        price_text::paint_weighted(
            painter,
            Pos2::new(pane.right() - 7.0, y),
            Align2::RIGHT_CENTER,
            &label,
            style.price_font(),
            style.text_color,
            bold,
        );
    }
    // The user's drawings sit under the script's plots, as on TradingView.
    drawings(Pass::Under, painter, plot, &scale);
    let layer = PineLayer {
        pine,
        candles: shown,
        tail: visible.tail,
        in_pane: true,
        plot,
        // `location.top` and `bottom` stand from the lines the highest and lowest values reach.
        margins: {
            let (low, high) = crate::ui::pine::geometry::pane_domain(pine, visible, shown, 0.0);
            egui::Rangef::new(scale.y(high), scale.y(low))
        },
        slot_width,
        x_for_index,
        width_for,
        y_for: &y_for,
        // What hangs off a bar stands at that bar's price, read on the pane's own scale.
        price_y: &y_for,
        inverted: false,
    };
    let clipped = painter.with_clip_rect(plot.expand2(Vec2::new(0.0, 0.0)));
    layer.draw_background(&clipped);
    layer.draw_foreground(&clipped);
    drawings(Pass::Over, painter, plot, &scale);
    // Tables pin to the plot's corners and are never price-anchored, so they sit outside the
    // series clip.
    let tables = layer.draw_tables(painter);
    // The tooltip of a label or cell under the pointer, measured only while it is over the pane.
    let tooltip = pointer
        .filter(|pointer| plot.contains(*pointer) && layer.has_tooltips())
        .and_then(|pointer| {
            chart_render::target_at(&layer.hover_targets(painter), pointer).cloned()
        });
    let clicked = click.is_some_and(|at| {
        plot.contains(at)
            && indicator_hit::covers(painter, at, Targets::LINES_AND_MESHES, |painter| {
                layer.draw_targets(painter);
                layer.draw_trades_in_front(painter);
            })
    });
    DrawnPane {
        tooltip,
        tables,
        clicked,
    }
}

/// The own pane under the candles for `overlay=false` scripts, ported from `PineScriptPaneView`:
/// a value axis fitted to the script's outputs, sharing the price chart's horizontal layout so
/// bar slots line up with the candles above (the time axis stays up there). The pane takes the
/// canvas' grid, scale text and separator like the price chart does, each with its own scale.
#[allow(dead_code)]
#[allow(clippy::too_many_arguments)]
pub(super) fn draw_script_pane(
    painter: &egui::Painter,
    pane: Rect,
    price_plot: Rect,
    pine: &VisualOutput,
    shown: &[Kline],
    visible: VisibleBars,
    slot_width: f32,
    zoom: f64,
    x_for_index: &dyn Fn(i64) -> f32,
    width_for: &dyn Fn(i64) -> f32,
    style: &CanvasStyle,
    tick_xs: &[f32],
    pointer: Option<Pos2>,
    click: Option<Pos2>,
    drawings: &mut dyn FnMut(Pass, &egui::Painter, Rect, &PriceScale),
) -> DrawnPane {
    let plot = pane_plot(price_plot, pane);
    if plot.height() <= 1.0 {
        return DrawnPane::default();
    }
    let scale = pane_scale(pine, visible, shown, plot, slot_width, zoom);
    let labels = pane_labels(pine, &scale, style);
    paint_script_pane(
        painter,
        pane,
        plot,
        pine,
        shown,
        visible,
        slot_width,
        scale,
        labels,
        x_for_index,
        width_for,
        style,
        tick_xs,
        pointer,
        click,
        drawings,
    )
}

impl ChartCard {
    /// The own pane under the candles for the `overlay=false` script `id`, ported from
    /// `PineScriptPaneView`: a value axis fitted to the script's outputs (or its placed range),
    /// sharing the price chart's horizontal layout so bar slots line up with the candles above
    /// (the time axis stays up there). The pane takes the canvas' grid, scale text and separator
    /// like the price chart does, each with its own scale.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_script_pane(
        &self,
        painter: &egui::Painter,
        id: u64,
        pane: Rect,
        price_plot: Rect,
        pine: &VisualOutput,
        shown: &[Kline],
        visible: VisibleBars,
        slot_width: f32,
        zoom: f64,
        x_for_index: &dyn Fn(i64) -> f32,
        width_for: &dyn Fn(i64) -> f32,
        style: &CanvasStyle,
        tick_xs: &[f32],
        pointer: Option<Pos2>,
        click: Option<Pos2>,
        drawings: &mut dyn FnMut(Pass, &egui::Painter, Rect, &PriceScale),
    ) -> DrawnPane {
        let plot = pane_plot(price_plot, pane);
        if plot.height() <= 1.0 {
            return DrawnPane::default();
        }
        let scale = self.pane_scale(id, pine, visible, shown, plot, slot_width, zoom);
        let labels = pane_labels(pine, &scale, style);
        paint_script_pane(
            painter,
            pane,
            plot,
            pine,
            shown,
            visible,
            slot_width,
            scale,
            labels,
            x_for_index,
            width_for,
            style,
            tick_xs,
            pointer,
            click,
            drawings,
        )
    }
}
/// What a script pane's drawing leaves for the parts painted over it.
#[derive(Default)]
pub(super) struct DrawnPane {
    /// The tooltip of the label or table cell under the pointer.
    pub tooltip: Option<HoverTarget>,
    /// Where the script's tables stand, for the pane's buttons to keep clear of.
    pub tables: Vec<Rect>,
    /// Whether the click given was on what the script drew.
    pub clicked: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::host::pine::chart::BarsRevision;
    use crate::service::work_queue::wait_until;
    use degenview_market_core::{DataSource, Timeframe};
    use degenview_pine::outputs::{
        BoxOutput, DISPLAY_PANE, FontFamily, LineExtend, LineOutput, LineStyle, PlotLineStyle,
        PlotOutput, PlotStyle, PolylineOutput, PolylinePoint, Size, TextAlign,
    };

    fn bars(count: usize) -> Vec<Kline> {
        (0..count)
            .map(|index| Kline {
                open_time: index as i64 * 3_600_000,
                close_time: (index as i64 + 1) * 3_600_000 - 1,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.0 + index as f64 * 0.01,
                volume: 1.0,
            })
            .collect()
    }

    #[test]
    fn script_window_is_strictly_bounded_and_covers_the_visible_region_when_it_fits() {
        let all = bars(99_000);
        assert_eq!(script_window(&all, None), 93_000..99_000);
        let visible = Some((all[98_950].open_time, all[98_999].open_time));
        assert_eq!(script_window(&all, visible), 93_000..99_000);
        // A view wholly older than the tail gets a bounded window containing it.
        let deep_visible = Some((all[20_000].open_time, all[20_200].open_time));
        let deep = script_window(&all, deep_visible);
        assert_eq!(deep.len(), SCRIPT_WINDOW);
        assert!(deep.start <= 20_000 && deep.end > 20_200, "{deep:?}");
        assert!(deep.end <= 20_200 + PAGE);
        // A visible region crossing the tail boundary is covered on both sides of it.
        let crossing = Some((all[91_900].open_time, all[92_500].open_time));
        let range = script_window(&all, crossing);
        assert_eq!(range.len(), SCRIPT_WINDOW);
        assert!(range.start <= 91_900 && range.end > 92_500, "{range:?}");
        // A narrow region whose page-aligned end would push the start past it still fits.
        let shifted = Some((all[19_600].open_time, all[25_000].open_time));
        let range = script_window(&all, shifted);
        assert_eq!(range.len(), SCRIPT_WINDOW);
        assert!(range.start <= 19_600 && range.end > 25_000, "{range:?}");
        // A visible region wider than the window keeps the newer (visible/tail) end.
        let wide = Some((all[88_000].open_time, all[98_999].open_time));
        let range = script_window(&all, wide);
        assert_eq!(range.len(), SCRIPT_WINDOW);
        assert_eq!(range.end, all.len());
        assert!(range.start <= 98_999, "{range:?}");
        let wide_older = Some((all[10_000].open_time, all[20_000].open_time));
        let range = script_window(&all, wide_older);
        assert_eq!(range.len(), SCRIPT_WINDOW);
        assert!(range.end > 20_000 && range.start <= 20_000, "{range:?}");
        // Short histories are handed whole.
        let short = bars(1_000);
        assert_eq!(script_window(&short, None), 0..1_000);
    }

    fn line_output(x1: i64, x2: i64) -> LineOutput {
        LineOutput {
            id: 0,
            x1,
            y1: 10.0,
            x2,
            y2: 20.0,
            color: 0,
            width: 1,
            style: LineStyle::Solid,
            extend: LineExtend::None,
            time_anchored: false,
            force_overlay: false,
        }
    }

    fn polyline(index: i64) -> PolylineOutput {
        PolylineOutput {
            id: 0,
            points: vec![PolylinePoint { index, price: 10.0 }],
            closed: false,
            line_color: None,
            fill_color: None,
            style: LineStyle::Solid,
            width: 1,
            curved: false,
            time_anchored: false,
            force_overlay: false,
        }
    }

    fn output_over_window(window_len: usize, offset: f64) -> VisualOutput {
        VisualOutput {
            bar_count: window_len,
            plots: vec![PlotOutput {
                ahead: Default::default(),
                id: 0,
                title: None,
                values: (0..window_len)
                    .map(|index| Some(index as f64 + offset))
                    .collect(),
                color: 0,
                line_width: 1,
                style: PlotStyle::Line,
                line_style: PlotLineStyle::default(),
                colors: Vec::new(),
                display: DISPLAY_PANE,
                hist_base: 0.0,
                offset: 0,
                force_overlay: false,
                editable: true,
                show_last: None,
                drawn_from: 0,
            }],
            lines: vec![line_output(2, 10)],
            polylines: vec![polyline(5)],
            boxes: vec![BoxOutput {
                id: 0,
                left: 4,
                top: 12.0,
                right: 8,
                bottom: 8.0,
                border_color: None,
                border_width: 1,
                background_color: None,
                border_style: LineStyle::Solid,
                extend: LineExtend::None,
                text: String::new(),
                text_color: 0,
                text_size: Size::Normal,
                text_horizontal_align: TextAlign::default(),
                text_vertical_align: TextAlign::default(),
                text_font_family: FontFamily::Default,
                time_anchored: false,
                force_overlay: false,
            }],
            ..VisualOutput::default()
        }
    }

    #[test]
    fn remap_moves_plots_lines_and_drawings_onto_the_full_chart_bars() {
        let full = bars(80);
        let range = 30..50;
        let window = &full[range.clone()];
        let output = Arc::new(output_over_window(window.len(), 1.0));
        let mut card = ChartCard::default();
        let mapped = card.remap_script_output(0, Arc::clone(&output), window, &full, &range);
        assert_eq!(mapped.bar_count, full.len());
        let values = &mapped.plots[0].values;
        assert_eq!(values.len(), full.len());
        assert!(values[..30].iter().all(Option::is_none));
        for (bar, value) in values[30..50].iter().enumerate() {
            assert_eq!(*value, Some(1.0 + bar as f64), "bar {bar}");
        }
        assert!(values[50..].iter().all(Option::is_none));
        assert_eq!((mapped.lines[0].x1, mapped.lines[0].x2), (32, 40));
        assert_eq!(mapped.polylines[0].points[0].index, 35);
        assert_eq!((mapped.boxes[0].left, mapped.boxes[0].right), (34, 38));
        assert!(Arc::ptr_eq(&mapped, &card.script_remaps[0].mapped));
    }

    #[test]
    fn remap_cache_is_per_card_has_no_sixteen_entry_cap_and_tracks_revision_and_identity() {
        let full = bars(80);
        let range = 30..50;
        let window = &full[range.clone()];
        let mut card = ChartCard::default();
        let sources: Vec<_> = (0..20u64)
            .map(|id| Arc::new(output_over_window(window.len(), id as f64)))
            .collect();
        let first: Vec<_> = (0..20u64)
            .map(|id| {
                card.remap_script_output(
                    id,
                    Arc::clone(&sources[id as usize]),
                    window,
                    &full,
                    &range,
                )
            })
            .collect();
        assert_eq!(
            card.script_remaps.len(),
            20,
            "one entry per visible script, not 16"
        );
        let second: Vec<_> = (0..20u64)
            .map(|id| {
                card.remap_script_output(
                    id,
                    Arc::clone(&sources[id as usize]),
                    window,
                    &full,
                    &range,
                )
            })
            .collect();
        for id in 0..20usize {
            assert!(
                Arc::ptr_eq(&first[id], &second[id]),
                "script {id} reuses its mapped output"
            );
        }

        // A new bars revision must not reuse the old mapping.
        card.bars_revision = BarsRevision {
            revision: card.bars_revision.revision + 1,
            full: card.bars_revision.full + 1,
        };
        let after_revision =
            card.remap_script_output(0, Arc::clone(&sources[0]), window, &full, &range);
        assert!(
            !Arc::ptr_eq(&first[0], &after_revision),
            "a revision change invalidates the cached remap"
        );

        // A different output identity for the same script id replaces its entry, no stale hit.
        let replacement = Arc::new(output_over_window(window.len(), 99.0));
        let remapped = card.remap_script_output(0, Arc::clone(&replacement), window, &full, &range);
        assert!(!Arc::ptr_eq(&after_revision, &remapped));
        assert_eq!(remapped.plots[0].values[30], Some(99.0));
        assert_eq!(card.script_remaps.len(), 20);

        // Shrinking/changing the window range (window slice) misses as well.
        let other_range = 20..40;
        let other_window = &full[other_range.clone()];
        let moved = card.remap_script_output(
            0,
            Arc::clone(&replacement),
            other_window,
            &full,
            &other_range,
        );
        assert!(!Arc::ptr_eq(&remapped, &moved));
        assert_eq!(moved.plots[0].values[20], Some(99.0));
    }

    #[test]
    #[ignore]
    fn perf_script_window_99k() {
        crate::perf::enable_for_tests();
        let bars = bars(99_000);
        let mut card = ChartCard::default();
        let id = card.add_pine_instance(None, "S", "//@version=6\nindicator(\"S\")\nplot(close)");
        card.set_market(DataSource::Binance, "BTCUSDT", Timeframe::HOUR_1);
        crate::perf::reset();
        let ctx = egui::Context::default();
        let mut outputs = Vec::new();
        wait_until("the script ran over the bounded window", || {
            let series = card.pine_series(
                "BTCUSDT",
                DataSource::Binance,
                Some(Timeframe::HOUR_1),
                &bars,
            );
            outputs = card.pine_outputs(&ctx, series, &bars);
            card.pine.computed(id).is_some()
        });
        let snapshot = crate::perf::snapshot();
        let value = |name: &str| {
            snapshot
                .iter()
                .find(|(key, _)| *key == name)
                .map_or(0, |(_, value)| *value)
        };
        let handed = value("handed_copy_bars");
        assert_eq!(handed, SCRIPT_WINDOW as u64, "the worker only got the tail");
        let (_, computed_bars) = card.pine.computed(id).expect("computed");
        assert_eq!(computed_bars.len(), SCRIPT_WINDOW);
        assert!(
            outputs
                .iter()
                .any(|(output, ..)| output.bar_count == bars.len()),
            "outputs are laid back on the full chart bars"
        );
        println!(
            "PERF script_window bars={} script_window_bars={} script_window_truncated={} handed_copy_bars={handed} worker_rebuilds={} bar_maps={} remap_calls={} remap_hits={}",
            bars.len(),
            value("script_window_bars"),
            value("script_window_truncated"),
            value("worker_rebuilds"),
            value("run_bar_maps"),
            value("script_remap_calls"),
            value("script_remap_hits"),
        );
    }
}
