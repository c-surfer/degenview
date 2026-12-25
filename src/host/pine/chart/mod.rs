//! The Pine scripts applied to one chart, run in the background. The chart hands over its bars,
//! market and look each frame with the instances it carries; every visible instance gets a
//! persistent worker (`worker`) that runs it again only when something it reads changed, and the
//! chart draws the latest output it kept. An intrabar OHLCV change is a realtime tick, a new
//! opening time closes the prior bar, and a stale result never overwrites a newer request's.

#[cfg(test)]
mod tests;
mod worker;

use super::SeriesHold;
use crate::model::chart::synthetic::Construction;
use crate::model::pine::instance::{PineInstance, StoredInput, VisualOrder};
use crate::store::scripts::registry::LibraryRegistry;
use crate::ui::kit::loading::SHOWN_AFTER;
use degenview_market_core::{Kline, Timeframe};
use degenview_pine::compiler::program::{ChartTheme, SymbolInfo, VisualOutput};
use degenview_pine::logs::LogHistory;
use degenview_pine::outputs::rebase::BarMap;
use degenview_pine::outputs::style_overrides::{StyleOverrides, StyleRow, style_rows};
use degenview_pine::syntax::token::Diagnostic;
use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::hash::{Hash, Hasher};
use std::sync::Arc;
use std::time::{Duration, Instant};
use worker::{PineWorker, WorkerBars, WorkerConfig, WorkerRequest, WorkerResult};

/// Whether a script asks where the chart is scrolled (`chart.left_visible_bar_time` and its
/// right-hand twin), the only thing about the viewport a run can depend on.
pub(crate) fn reads_visible_range(source: &str) -> bool {
    source.contains("visible_bar_time")
}

/// How long panning must pause before a run that reads the visible range follows the new
/// viewport. Continuous panning resets the wait, so a drag ends with one rebuild instead of one
/// per frame; short enough (about ten 60 fps frames) to catch up as the hand stops.
pub(crate) const VISIBLE_RANGE_DEBOUNCE: Duration = Duration::from_millis(160);

/// Whether a script may ask what colours the chart is drawn in (`chart.bg_color`,
/// `chart.fg_color`): it names one, or imports a library, whose text is not here to look in.
pub(crate) fn reads_chart_colors(source: &str) -> bool {
    ["bg_color", "fg_color", "import"]
        .iter()
        .any(|name| source.contains(name))
}

/// The library catalog a run of `source` is compiled against, for a script that imports one:
/// when a library is saved it runs again. `None` for every other script.
pub(crate) fn imported_libraries(source: &str) -> Option<u64> {
    source.contains("import").then(LibraryRegistry::revision)
}

/// Whether a script's output may depend on a series other than the chart's own bars: any
/// `request.*` call in its source. A series an imported library asks for is seen at run time
/// through [`SeriesHold::has_requests`], so a script whose library only imports it without
/// requesting anything stays cacheable.
///
/// Such an output can change without the chart's bars or the instance's source, inputs and
/// libraries changing, so it is never kept as fresh without a live run; a run confirms its
/// `request.*` series are still the ones it was computed from.
pub(crate) fn reads_external_data(source: &str) -> bool {
    source.contains("request")
}

/// A hash of every field of every candle: two series with equal fingerprints run a script the same
/// way. The chart's run revision and the Pine Studio's profiler both identify their data by it.
pub(crate) fn candles_fingerprint(candles: &[Kline]) -> u64 {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    candles.len().hash(&mut hasher);
    for candle in candles {
        candle.open_time.hash(&mut hasher);
        candle.close_time.hash(&mut hasher);
        candle.open.to_bits().hash(&mut hasher);
        candle.high.to_bits().hash(&mut hasher);
        candle.low.to_bits().hash(&mut hasher);
        candle.close.to_bits().hash(&mut hasher);
        candle.volume.to_bits().hash(&mut hasher);
    }
    hasher.finish()
}

/// Whether the last candle has closed by `now_ms`: a forming candle runs a script as a realtime
/// tick, a closed one as a bar.
pub(crate) fn last_candle_is_closed(candles: &[Kline], now_ms: i64) -> bool {
    candles.last().is_some_and(|bar| bar.close_time <= now_ms)
}

/// What a run over a series of bars depends on besides the script: the bars (by the chart's data
/// revision), the visible range for a script that reads it, and whether the last bar has closed.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct RunRevision {
    pub(crate) candles: u64,
    pub(crate) visible_range: Option<(i64, i64)>,
    pub(crate) last_is_closed: bool,
}

impl RunRevision {
    #[cfg(test)]
    pub(crate) fn of(candles: &[Kline], visible_range: Option<(i64, i64)>, now_ms: i64) -> Self {
        Self {
            candles: candles_fingerprint(candles),
            visible_range,
            last_is_closed: last_candle_is_closed(candles, now_ms),
        }
    }

    pub(crate) fn from_token(
        token: u64,
        visible_range: Option<(i64, i64)>,
        last_is_closed: bool,
    ) -> Self {
        Self {
            candles: token,
            visible_range,
            last_is_closed,
        }
    }
}

/// The chart's bars' data revision: [`revision`](Self::revision) increments on every change of
/// the bars (a fetched or restored candle, a live tick, older history, a replay cut, the chart's
/// construction), and [`full`](Self::full) names the revision of the last change that was not a
/// single forming-bar tick. A change whose `full` is at most the revision a consumer last saw is
/// a tail change alone: only the newest bar differs from what it saw.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct BarsRevision {
    pub revision: u64,
    pub full: u64,
}

/// Whether two series are the same bars, field for field and bit for bit: what equal
/// [`candles_fingerprint`]s say, without hashing. Newest first, where a live series changes.
#[cfg(test)]
fn same_bars(a: &[Kline], b: &[Kline]) -> bool {
    a.len() == b.len()
        && a.iter().rev().zip(b.iter().rev()).all(|(a, b)| {
            a.open_time == b.open_time
                && a.close_time == b.close_time
                && a.open.to_bits() == b.open.to_bits()
                && a.high.to_bits() == b.high.to_bits()
                && a.low.to_bits() == b.low.to_bits()
                && a.close.to_bits() == b.close.to_bits()
                && a.volume.to_bits() == b.volume.to_bits()
        })
}

/// Whether a run requested at `since` is slow enough, at `now`, to show as busy.
fn is_slow(since: Option<Instant>, now: Instant) -> bool {
    since.is_some_and(|since| now.saturating_duration_since(since) >= SHOWN_AFTER)
}

/// What the bars a run goes over are: the market, and how the chart draws it. Two runs of one
/// script over equal series differ only by what the script, its inputs or the colours changed, so
/// what the earlier drew still describes the bars and can stay up while the next runs. Another
/// series (a new market, timeframe, chart type or construction) is drawn on other bars: what was
/// computed for the old ones means nothing on them and is never shown.
#[derive(Clone, Debug, PartialEq)]
pub struct Series {
    /// The market and the kind of chart: what `syminfo.*` and `chart.is_*` read.
    pub symbol: SymbolInfo,
    /// The timeframe of the market's candles, when the chart knows it.
    pub timeframe: Option<Timeframe>,
    /// How a price-based type builds its bars out of those candles; `None` for a chart drawing
    /// them as they are.
    pub construction: Option<Construction>,
    /// The length of the chart's bars, when their times cannot say (price-based charts).
    pub bar_seconds: Option<f64>,
}

/// What the chart drawing this frame hands its scripts.
pub struct ChartFrame<'a> {
    /// The bars the chart is: the market's candles, or the bars a price-based type built.
    pub bars: &'a [Kline],
    /// The revision of `bars`: its monotonic id and the id of its last non-tail change.
    pub bars_revision: BarsRevision,
    /// What those bars are.
    pub series: Series,
    /// The colours the chart is drawn on: what `chart.bg_color` and `chart.fg_color` read.
    pub theme: ChartTheme,
    /// The open times of the first and last bar on screen, for a script that reads them.
    pub visible_range: Option<(i64, i64)>,
}

/// One run's `log.*()` messages. The epoch tells a restarted run from the one before it, which
/// the instance id cannot.
pub struct PineLogs<'a> {
    pub epoch: u64,
    pub history: &'a LogHistory,
}

/// How one instance's run went: what it computed and whether it failed.
pub struct InstanceStatus<'a> {
    pub output: &'a VisualOutput,
    pub error: Option<&'a Diagnostic>,
}

/// The script an output was computed from: the source, inputs and library catalog revision it
/// ran with. An output can stay up after its run was replaced by a changed script or failed one,
/// so its origin travels with it instead of being assumed from the current run.
#[derive(Clone)]
struct Origin {
    source: Arc<str>,
    inputs: HashMap<String, StoredInput>,
    libraries: Option<u64>,
}

impl Origin {
    fn new(source: Arc<str>, inputs: HashMap<String, StoredInput>, libraries: Option<u64>) -> Self {
        Self {
            source,
            inputs,
            libraries,
        }
    }

    fn of(run: &Run) -> Self {
        Self::new(Arc::clone(&run.source), run.inputs.clone(), run.libraries)
    }

    fn matches_script(&self, instance: &PineInstance) -> bool {
        (Arc::ptr_eq(&self.source, &instance.source) || self.source == instance.source)
            && self.inputs == instance.inputs
            && self.libraries == imported_libraries(&instance.source)
    }
}

/// An output with the bars it was computed over, and its origin. Its bar 0 is the first of them,
/// and a script that stopped covers only as many as it got through.
#[derive(Clone)]
struct Computed {
    output: Arc<VisualOutput>,
    bars: Arc<Vec<Kline>>,
    origin: Origin,
}

/// How an output was last made ready to draw: the style choices, and where the run's bars lie
/// among the chart's.
struct Styling {
    overrides: HashMap<String, String>,
    /// The chart's bars `map` was read from: while they are these, it holds.
    bars: Arc<Vec<Kline>>,
    map: Option<BarMap>,
}

/// Where a run's output lay among the chart's bars, valid while both bar snapshots are the same.
struct MapCache {
    bars: Arc<Vec<Kline>>,
    output_bars: Arc<Vec<Kline>>,
    map: Option<BarMap>,
}

/// What a script has shown of itself, which holds whatever bars it runs over: where it draws and
/// what can be restyled. The output these are read from may be of other bars than the run holding
/// this, so nothing else of it is handed out. It remembers the script the shown output came from,
/// so an old script's rows are not served while a changed source, inputs or library compiles or
/// after the new run fails and the old last valid output stays up.
struct Declared {
    output: Arc<VisualOutput>,
    origin: Origin,
}

impl Declared {
    fn new(output: Arc<VisualOutput>, origin: Origin) -> Self {
        Self { output, origin }
    }

    /// An output with nothing drawn that says where the script draws.
    fn placement(&self) -> Arc<VisualOutput> {
        Arc::new(self.output.placement())
    }

    fn style_rows(&self) -> Vec<StyleRow> {
        style_rows(&self.output)
    }

    fn matches_script(&self, instance: &PineInstance) -> bool {
        self.origin.matches_script(instance)
    }
}

/// One instance's last run, cached so the chart does not recompile every frame.
struct Run {
    source: Arc<str>,
    inputs: HashMap<String, StoredInput>,
    /// The series the run was started for: its output is of these bars.
    series: Series,
    /// The chart colours the script ran against; a script that reads them runs again when they
    /// change.
    theme: ChartTheme,
    /// See [`imported_libraries`].
    libraries: Option<u64>,
    worker: PineWorker,
    /// The `request.*` series the worker's run reads, and until it has replayed those of the run
    /// it replaced. Dropped with the run, which releases them.
    held_series: SeriesHold,
    requested: Option<RunRevision>,
    /// The bars of that request: what the next result is computed over.
    requested_bars: Arc<Vec<Kline>>,
    /// The visible range a pan is waiting to send, and when it last changed. Only a range-reading
    /// script has one; a pan alone is debounced until the range holds still.
    pending_visible_range: Option<(i64, i64)>,
    visible_range_changed_at: Option<Instant>,
    /// The library catalog revision this run was started for; a change starts a new run.
    catalog_revision: u64,
    /// The full-bar epoch the worker's controller has been sent (`None` before its first request).
    sent_full: Option<u64>,
    /// Where the last output's bars lie among the chart's, kept for as long as neither the
    /// chart's full bars snapshot nor the output's bars changed.
    map_cache: Option<MapCache>,
    generation: u64,
    /// Which run of this chart this is; a restart (new source, inputs, symbol) is a new epoch.
    epoch: u64,
    /// The `log.*()` messages the run wrote. They belong to the run, not to an output generation:
    /// a result whose output went stale still carries messages nothing else will deliver.
    logs: LogHistory,
    /// From the last run that compiled, this one or one it replaced. `None` until one is in: a
    /// script claims no pane before its declaration says which.
    declared: Option<Declared>,
    /// What was computed over `series`: this run's latest result, or until it has one what the run
    /// it replaced last drew cleanly over the same series. `None` while there is neither, and the
    /// run is still to be answered.
    output: Option<Computed>,
    /// The runtime failure that stopped this run early.
    error: Option<Diagnostic>,
    /// The last run that finished without a runtime failure: what stays on screen while a newer
    /// source fails to run.
    last_valid: Option<Computed>,
    /// What the chart draws: [`Self::drawing`] as last made, and what for (`None` until the first
    /// styling and after a new result).
    styled: Arc<VisualOutput>,
    styled_with: Option<Styling>,
    /// When the run in flight was first requested; `None` while its latest result is in.
    busy_since: Option<Instant>,
    /// The revision of the request the current output was last confirmed for by the worker.
    confirmed: Option<RunRevision>,
    /// The effective revision of the latest frame that asked this run for an output.
    effective: Option<RunRevision>,
    /// A worker result arrived for the current output and awaits the card's output cache.
    capture_pending: bool,
}

impl Run {
    /// Whether this run is of `instance` as it is applied now, over the bars of `series`: what it
    /// computed describes them.
    fn is_of(&self, instance: &PineInstance, series: &Series) -> bool {
        self.source == instance.source
            && self.inputs == instance.inputs
            && self.series == *series
            // Only a script that imports libraries depends on the catalog: another script keeps
            // its compiled run when a library is saved (the same rule as `configured` below).
            && (self.libraries.is_none() || self.catalog_revision == LibraryRegistry::revision())
    }

    fn status(&self) -> Option<InstanceStatus<'_>> {
        self.output.as_ref().map(|computed| InstanceStatus {
            output: &computed.output,
            error: self.error.as_ref(),
        })
    }

    /// Where the output's bars lie among `bars`; `None` while there is no output, or none that
    /// is of these bars.
    fn bar_map(&self, bars: &[Kline]) -> Option<BarMap> {
        crate::perf::count("run_bar_maps", 1);
        crate::perf::timing("bar_map.ns", || {
            BarMap::new(&self.output.as_ref()?.bars, bars)
        })
    }

    /// `output` with the style choices applied and laid on the chart's bars as `map` says, or
    /// only where the script draws without one.
    fn drawing(
        &self,
        overrides: &HashMap<String, String>,
        map: Option<&BarMap>,
    ) -> Arc<VisualOutput> {
        crate::perf::count("run_drawings", 1);
        crate::perf::timing("drawing.ns", || match (&self.output, map) {
            (Some(computed), Some(map)) => Arc::new(
                StyleOverrides::new(overrides.clone())
                    .apply(&computed.output)
                    .on_bars(map)
                    .index_fill_gaps(),
            ),
            _ => self
                .declared
                .as_ref()
                .map_or_else(Arc::default, Declared::placement),
        })
    }

    /// The last drawing made, if it is the one `overrides` and `map` ask for.
    fn styled_as(
        &self,
        overrides: &HashMap<String, String>,
        map: Option<&BarMap>,
    ) -> Option<&Arc<VisualOutput>> {
        let made = self.styled_with.as_ref()?;
        (made.overrides == *overrides && made.map.as_ref() == map).then_some(&self.styled)
    }

    /// Makes `styled` again if the style choices, the output or where its bars lie changed.
    fn restyle(&mut self, overrides: &HashMap<String, String>, bars: &Arc<Vec<Kline>>) {
        if self
            .styled_with
            .as_ref()
            .is_some_and(|made| Arc::ptr_eq(&made.bars, bars) && made.overrides == *overrides)
        {
            crate::perf::count("restyle_early", 1);
            return;
        }
        let map = match self
            .output
            .as_ref()
            .map(|computed| Arc::clone(&computed.bars))
        {
            Some(output_bars) => {
                if let Some(cache) = &self.map_cache
                    && Arc::ptr_eq(&cache.bars, bars)
                    && Arc::ptr_eq(&cache.output_bars, &output_bars)
                {
                    crate::perf::count("bar_map_cache_hits", 1);
                    cache.map.clone()
                } else {
                    let map = self.bar_map(bars);
                    self.map_cache = Some(MapCache {
                        bars: Arc::clone(bars),
                        output_bars,
                        map: map.clone(),
                    });
                    map
                }
            }
            None => {
                // No output yet: there is no map to remember, and caching `None` would hide the
                // first result that arrives on the same chart bars.
                self.map_cache = None;
                None
            }
        };
        if self.styled_as(overrides, map.as_ref()).is_none() {
            self.styled = self.drawing(overrides, map.as_ref());
        }
        self.styled_with = Some(Styling {
            overrides: overrides.clone(),
            bars: Arc::clone(bars),
            map,
        });
    }
}

/// What identifies a bar series as it changes for the runs: its length and the ends of its
/// history. Checked in O(1) to notice a caller that changed bars without a revision (tests) or a
/// tail tick (whose full change was a revision ago).
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BarsMeta {
    len: usize,
    first_open: i64,
    last_open: i64,
    last_close_time: i64,
    last_open_bits: u64,
    last_high_bits: u64,
    last_low_bits: u64,
    last_close_bits: u64,
    last_volume_bits: u64,
}

impl BarsMeta {
    pub(crate) fn of(bars: &[Kline]) -> Self {
        let last = bars.last();
        Self {
            len: bars.len(),
            first_open: bars.first().map_or(0, |bar| bar.open_time),
            last_open: last.map_or(0, |bar| bar.open_time),
            last_close_time: last.map_or(0, |bar| bar.close_time),
            last_open_bits: last.map_or(0, |bar| bar.open.to_bits()),
            last_high_bits: last.map_or(0, |bar| bar.high.to_bits()),
            last_low_bits: last.map_or(0, |bar| bar.low.to_bits()),
            last_close_bits: last.map_or(0, |bar| bar.close.to_bits()),
            last_volume_bits: last.map_or(0, |bar| bar.volume.to_bits()),
        }
    }
}

/// The bars the runs were last handed, shared by every request made from them. `full` keeps the
/// last full snapshot's values (their open times are all styling and bar maps read); a tail
/// tick's newest bar lives in `tail` until the next full change. Tests also keep a fingerprint
/// of the full snapshot, checked only under `cfg(test)`.
struct HandedBars {
    full: Arc<Vec<Kline>>,
    #[cfg(test)]
    fingerprint: u64,
    /// The effective revision token of the latest bars state (changes with every revision or
    /// with an unannounced bar change seen here).
    token: u64,
    /// The token of the last full (non-tail) change: the epoch tail requests belong to.
    full_epoch: u64,
    /// The newest bar after a tail tick, until a full change replaces `full`.
    tail: Option<Kline>,
    /// The caller's revision last seen.
    input_revision: u64,
    meta: BarsMeta,
}

/// The runs of the scripts on one chart, by instance id.
#[derive(Default)]
pub struct ChartRuns {
    runs: HashMap<u64, Run>,
    /// Counts the runs this chart started, so each gets an epoch of its own: an instance id is
    /// reused once its script is removed, a run is never.
    epochs: u64,
    /// The instances whose realtime messages are not kept (the pane's Disable logging). The script
    /// keeps running; only what it writes from now on is left out.
    logging_paused: HashSet<u64>,
    handed: Option<HandedBars>,
    /// The next effective bars token, handed to runs as their data revision.
    handed_tokens: u64,
    /// Tests only: a fixed clock for the visible-range debounce, so a pan and its wait are
    /// deterministic without sleeping.
    #[cfg(test)]
    test_now: Option<Instant>,
}

/// What one run has for the card's output cache: an output confirmed for the frame's current
/// bars and look, with the identity it was computed with.
pub(crate) struct CacheCapture {
    pub(crate) id: u64,
    pub(crate) source: Arc<str>,
    pub(crate) inputs: HashMap<String, StoredInput>,
    pub(crate) libraries: Option<u64>,
    pub(crate) theme: ChartTheme,
    pub(crate) visible_range: Option<(i64, i64)>,
    pub(crate) last_is_closed: bool,
    pub(crate) output: Arc<VisualOutput>,
    pub(crate) output_bars: Arc<Vec<Kline>>,
    pub(crate) error: Option<Diagnostic>,
    pub(crate) own_data: bool,
    /// See [`reads_external_data`]: the run asked for another series, or the source may.
    pub(crate) external_data: bool,
}

impl ChartRuns {
    /// Whether no instance has a run (all runs were stopped, or none started yet).
    pub(crate) fn is_empty(&self) -> bool {
        self.runs.is_empty()
    }

    /// Whether instance `id` has a run with a computed output of `series` to draw now.
    pub(crate) fn has_output_for_series(&self, id: u64, series: &Series) -> bool {
        self.runs.get(&id).is_some_and(|run| {
            run.declared.is_some() && run.output.is_some() && run.series == *series
        })
    }

    /// Takes the outputs whose latest worker result was confirmed for the frame's current state,
    /// for the card's output cache.
    pub(crate) fn take_cache_captures(&mut self, series: &Series) -> Vec<CacheCapture> {
        let mut captures = Vec::new();
        for (&id, run) in self.runs.iter_mut() {
            if !run.capture_pending {
                continue;
            }
            let Some(confirmed) = run.confirmed else {
                run.capture_pending = false;
                continue;
            };
            if run.effective != Some(confirmed) || run.series != *series {
                continue;
            }
            run.capture_pending = false;
            if run.declared.is_none() || run.error.is_some() {
                continue;
            }
            let Some(computed) = run.output.as_ref() else {
                continue;
            };
            let own_data = run.held_series.read_own_data();
            captures.push(CacheCapture {
                id,
                source: Arc::clone(&computed.origin.source),
                inputs: computed.origin.inputs.clone(),
                libraries: computed.origin.libraries,
                theme: run.theme,
                visible_range: confirmed.visible_range,
                last_is_closed: confirmed.last_is_closed,
                output: Arc::clone(&computed.output),
                output_bars: Arc::clone(&computed.bars),
                error: run.error.clone(),
                own_data,
                external_data: own_data
                    || run.held_series.has_requests()
                    || reads_external_data(&run.source),
            });
        }
        captures
    }

    /// Whether a script here reads the user's own data, so that what it drew may carry it.
    pub fn read_own_data(&self) -> bool {
        self.runs
            .values()
            .any(|run| run.held_series.read_own_data())
    }

    /// Stops every run; the next frame starts the visible instances afresh over a full snapshot.
    /// Logging choices stay.
    pub fn stop_all(&mut self) {
        self.runs.clear();
        self.handed = None;
    }

    /// Stops instance `id`'s run and forgets its logging choice (the script was removed).
    pub fn remove(&mut self, id: u64) {
        self.runs.remove(&id);
        self.logging_paused.remove(&id);
    }

    /// What the user can restyle in an instance's output, as the script itself draws it: a matter
    /// of the script, so it stays known while it runs again over other bars, but not while it
    /// runs another source, inputs or library catalog. `None` until the script has run.
    pub fn style_rows(&self, instance: &PineInstance) -> Option<Vec<StyleRow>> {
        let declared = self.runs.get(&instance.id)?.declared.as_ref()?;
        declared
            .matches_script(instance)
            .then(|| declared.style_rows())
    }

    /// The messages an instance's script wrote with `log.*()` in its current run.
    pub fn logs(&self, id: u64) -> Option<PineLogs<'_>> {
        self.runs.get(&id).map(|run| PineLogs {
            epoch: run.epoch,
            history: &run.logs,
        })
    }

    /// Forgets the messages kept for an instance's run. The run goes on and writes more.
    pub fn clear_logs(&mut self, id: u64) {
        if let Some(run) = self.runs.get_mut(&id) {
            run.logs.clear();
        }
    }

    /// Whether an instance keeps the messages it writes in realtime.
    pub fn logging(&self, id: u64) -> bool {
        !self.logging_paused.contains(&id)
    }

    /// Turns the keeping of an instance's realtime messages on or off. Messages already kept stay.
    pub fn set_logging(&mut self, id: u64, enabled: bool) {
        if enabled {
            self.logging_paused.remove(&id);
        } else {
            self.logging_paused.insert(id);
        }
    }

    /// The instance's output and failure over the series of the run it has, once there is a
    /// result. For a view of the chart that run was started by; see [`Self::status_of`].
    pub fn status(&self, id: u64) -> Option<InstanceStatus<'_>> {
        self.runs.get(&id)?.status()
    }

    /// [`Self::status`] of `instance` as it is applied now over `series`, `None` where the run is
    /// of something else: what to answer when no frame may have brought the runs up to date.
    pub fn status_of(
        &self,
        instance: &PineInstance,
        series: &Series,
    ) -> Option<InstanceStatus<'_>> {
        self.runs
            .get(&instance.id)
            .filter(|run| run.is_of(instance, series))?
            .status()
    }

    /// Whether the instance's latest run has been going on long enough to show a busy state. A
    /// hidden instance has no run, so it is never busy.
    pub fn busy(&self, id: u64, now: Instant) -> bool {
        self.runs
            .get(&id)
            .is_some_and(|run| is_slow(run.busy_since, now))
    }

    /// The runtime failure that stopped the instance's run early.
    pub fn error(&self, id: u64) -> Option<&Diagnostic> {
        self.runs.get(&id)?.error.as_ref()
    }

    /// Whether a run of the instance has finished cleanly, so a later failure leaves real output
    /// up.
    pub fn has_valid_output(&self, id: u64) -> bool {
        self.runs
            .get(&id)
            .is_some_and(|run| run.last_valid.is_some())
    }

    /// The instance's output as the script made it (strategy report, alerts), on the run's own bar
    /// numbers, once a script that compiled has computed one.
    pub fn output(&self, id: u64) -> Option<&VisualOutput> {
        self.computed(id).map(|(output, _)| output)
    }

    /// [`Self::output`] with the bars it was computed over, which the chart's may have moved on
    /// from. A script that stopped got through only the first of them.
    pub fn computed(&self, id: u64) -> Option<(&VisualOutput, &[Kline])> {
        let run = self.runs.get(&id)?;
        run.declared.as_ref()?;
        let computed = run.output.as_ref()?;
        Some((&computed.output, &computed.bars))
    }

    /// The visible instances' last styled outputs for a chart of `bars` of `series`, in order and
    /// laid on those bars: of a run over another series, only where its script draws. Unlike
    /// [`Self::update`] it starts and requests nothing.
    pub fn last_outputs(
        &self,
        instances: &[PineInstance],
        series: &Series,
        bars: &[Kline],
    ) -> Vec<(Arc<VisualOutput>, VisualOrder, u64)> {
        instances
            .iter()
            .filter(|instance| instance.visible)
            .filter_map(|instance| {
                let run = self.runs.get(&instance.id)?;
                let declared = run.declared.as_ref()?;
                let output = if run.series != *series {
                    declared.placement()
                } else {
                    let overrides = &instance.style_overrides;
                    let map = run.bar_map(bars);
                    run.styled_as(overrides, map.as_ref())
                        .map_or_else(|| run.drawing(overrides, map.as_ref()), Arc::clone)
                };
                Some((output, instance.visual_order, instance.id))
            })
            .collect()
    }

    /// The visible instances' styled outputs in order, laid on the chart's bars, after taking in
    /// what their workers finished and asking for a run of each whose script, inputs, market, look
    /// or bars changed.
    pub fn update(
        &mut self,
        repaint: &egui::Context,
        chart: &ChartFrame<'_>,
        instances: &[PineInstance],
    ) -> Vec<(Arc<VisualOutput>, VisualOrder, u64)> {
        crate::perf::timing("runs_update.ns", || {
            if instances.iter().all(|instance| !instance.visible) {
                self.runs.clear();
                self.handed = None;
                return Vec::new();
            }
            let now_ms = crate::clock::now_ms();
            let debounce_now = self.current_instant();
            let (full, tail, token, full_epoch) = {
                let handed = self.handed_bars(chart.bars, chart.bars_revision);
                (
                    Arc::clone(&handed.full),
                    handed.tail.clone(),
                    handed.token,
                    handed.full_epoch,
                )
            };
            let revision = RunRevision::from_token(
                token,
                chart.visible_range,
                last_candle_is_closed(chart.bars, chart.series.symbol.market_time_ms(now_ms)),
            );
            let visible_ids: HashSet<u64> = instances
                .iter()
                .filter(|instance| instance.visible)
                .map(|instance| instance.id)
                .collect();
            self.runs.retain(|id, _| visible_ids.contains(id));
            let mut outputs = Vec::new();
            for instance in instances.iter().filter(|i| i.visible) {
                let configured = self.runs.get(&instance.id).is_some_and(|run| {
                    run.is_of(instance, &chart.series)
                        // Another background is a reason to run again only for a script that reads it.
                        && (run.theme == chart.theme || !reads_chart_colors(&instance.source))
                        // A series it requested was rewritten: its earlier bars are computed again.
                        && !run.held_series.restated()
                        && run.libraries == imported_libraries(&instance.source)
                });
                if !configured {
                    self.start(repaint, chart, instance);
                }
                let Some(run) = self.runs.get_mut(&instance.id) else {
                    continue;
                };
                while let Ok(result) = run.worker.results.try_recv() {
                    let WorkerResult {
                        generation,
                        output,
                        changed,
                        error,
                        mut logs,
                        placement_known,
                        reload,
                        libraries,
                    } = result;
                    if self.logging_paused.contains(&instance.id) {
                        logs.events.retain(|event| !event.realtime);
                    }
                    run.logs.apply(logs);
                    if generation != run.generation {
                        crate::perf::count("run_stale_results", 1);
                        continue;
                    }
                    run.busy_since = None;
                    run.catalog_revision = libraries;
                    if reload {
                        // The tail lacked its full snapshot: ask for a full request again.
                        run.sent_full = None;
                        run.requested = None;
                    } else {
                        run.error = error.clone();
                        if changed {
                            let computed = Computed {
                                output,
                                bars: Arc::clone(&run.requested_bars),
                                origin: Origin::of(run),
                            };
                            let shown = match (&error, run.last_valid.clone()) {
                                (None, _) => {
                                    run.last_valid = Some(computed.clone());
                                    computed
                                }
                                (Some(_), Some(valid)) => valid,
                                (Some(_), None) => computed,
                            };
                            let compiled = placement_known || run.last_valid.is_some();
                            if compiled {
                                run.declared = Some(Declared::new(
                                    Arc::clone(&shown.output),
                                    shown.origin.clone(),
                                ));
                            } else {
                                run.declared = None;
                            }
                            run.output = Some(shown);
                            run.styled_with = None;
                            run.map_cache = None;
                        } else if placement_known
                            && run.declared.is_none()
                            && let Some(existing) = run.output.as_ref()
                        {
                            run.declared = Some(Declared::new(
                                Arc::clone(&existing.output),
                                existing.origin.clone(),
                            ));
                            run.styled_with = None;
                        }
                    }
                    if reload {
                        run.confirmed = None;
                        run.capture_pending = false;
                    } else {
                        run.confirmed = run.requested;
                        run.capture_pending = true;
                    }
                }
                // Only a script that reads the visible range depends on where the chart is scrolled:
                // for every other one, panning is not a reason to run it again.
                let (revision, visible_range) = if reads_visible_range(&instance.source) {
                    (revision, chart.visible_range)
                } else {
                    (
                        RunRevision {
                            visible_range: None,
                            ..revision
                        },
                        None,
                    )
                };
                run.effective = Some(revision);
                let mut send_request = run.requested != Some(revision);
                if send_request {
                    // A pan alone (same data revision, same bar-close state, only the visible
                    // range moved) waits for the hand to stop; any other change runs at once.
                    let only_visible_range = run.requested.is_some_and(|requested| {
                        requested.candles == revision.candles
                            && requested.last_is_closed == revision.last_is_closed
                            && requested.visible_range != revision.visible_range
                    });
                    if only_visible_range {
                        let same_pending = run.visible_range_changed_at.is_some()
                            && run.pending_visible_range == visible_range;
                        if !same_pending {
                            run.pending_visible_range = visible_range;
                            run.visible_range_changed_at = Some(debounce_now);
                        }
                        let changed_at = run.visible_range_changed_at.unwrap_or(debounce_now);
                        let elapsed = debounce_now.saturating_duration_since(changed_at);
                        if elapsed < VISIBLE_RANGE_DEBOUNCE {
                            send_request = false;
                            crate::perf::count("run_visible_range_deferred", 1);
                            if let Some(left) = VISIBLE_RANGE_DEBOUNCE.checked_sub(elapsed) {
                                repaint.request_repaint_after(left);
                            }
                        }
                    } else {
                        run.pending_visible_range = None;
                        run.visible_range_changed_at = None;
                    }
                } else {
                    run.pending_visible_range = None;
                    run.visible_range_changed_at = None;
                }
                if send_request {
                    run.pending_visible_range = None;
                    run.visible_range_changed_at = None;
                    run.confirmed = None;
                    run.capture_pending = false;
                    run.generation = run.generation.wrapping_add(1);
                    run.requested = Some(revision);
                    crate::perf::count("run_worker_requests", 1);
                    if visible_range.is_some() {
                        crate::perf::count("run_visible_range_requests", 1);
                    }
                    let bars = if run.sent_full == Some(full_epoch) {
                        if let Some(last) = &tail {
                            crate::perf::count("run_tail_requests", 1);
                            WorkerBars::Tail {
                                last: last.clone(),
                                revision: token,
                                full_revision: full_epoch,
                            }
                        } else {
                            run.requested_bars = Arc::clone(&full);
                            WorkerBars::Full {
                                bars: Arc::clone(&full),
                                tail: None,
                                revision: token,
                                full_revision: full_epoch,
                            }
                        }
                    } else {
                        run.sent_full = Some(full_epoch);
                        run.requested_bars = Arc::clone(&full);
                        WorkerBars::Full {
                            bars: Arc::clone(&full),
                            tail: tail.clone(),
                            revision: token,
                            full_revision: full_epoch,
                        }
                    };
                    run.worker.request(WorkerRequest {
                        generation: run.generation,
                        bars,
                        visible_range,
                        now_ms,
                    });
                    run.busy_since.get_or_insert_with(Instant::now);
                }
                if let Some(since) = run.busy_since {
                    // The chip shows the indicator from the first frame past the threshold.
                    if let Some(left) = SHOWN_AFTER.checked_sub(since.elapsed()) {
                        repaint.request_repaint_after(left);
                    }
                }
                crate::perf::count("run_restyles", 1);
                crate::perf::timing("restyle.ns", || {
                    run.restyle(&instance.style_overrides, &full)
                });
                if run.declared.is_some() {
                    outputs.push((Arc::clone(&run.styled), instance.visual_order, instance.id));
                }
            }
            outputs
        })
    }

    /// Starts a new run of `instance` over the chart's series, in a new epoch. Until it has its
    /// own output, what the run it replaces last drew cleanly stays up if it was of the same
    /// series. What the script declared stays known whatever the bars are, and however many runs
    /// are replaced before one answers, so the chart does not lose and regain panes.
    fn start(&mut self, repaint: &egui::Context, chart: &ChartFrame<'_>, instance: &PineInstance) {
        self.epochs += 1;
        let previous = self.runs.remove(&instance.id);
        let last_valid = previous
            .as_ref()
            .filter(|run| run.series == chart.series)
            .and_then(|run| run.last_valid.clone());
        let held_series = previous
            .as_ref()
            .map(|run| run.held_series.succeeding())
            .unwrap_or_default();
        let declared = previous.and_then(|run| run.declared);
        let libraries = LibraryRegistry::revision();
        let worker = PineWorker::new(
            WorkerConfig {
                theme: chart.theme,
                source: instance.source.to_string(),
                inputs: instance.input_values(),
                symbol: chart.series.symbol.clone(),
                bar_seconds: chart.series.bar_seconds,
                timeframe: chart.series.timeframe,
                series: held_series.clone(),
                libraries,
            },
            repaint.clone(),
        );
        self.runs.insert(
            instance.id,
            Run {
                source: instance.source.clone(),
                inputs: instance.inputs.clone(),
                series: chart.series.clone(),
                theme: chart.theme,
                libraries: imported_libraries(&instance.source),
                worker,
                held_series,
                requested: None,
                requested_bars: Arc::default(),
                pending_visible_range: None,
                visible_range_changed_at: None,
                catalog_revision: libraries,
                sent_full: None,
                map_cache: None,
                generation: 0,
                epoch: self.epochs,
                logs: LogHistory::default(),
                declared,
                styled: Arc::default(),
                styled_with: None,
                output: last_valid.clone(),
                error: None,
                last_valid,
                busy_since: None,
                confirmed: None,
                effective: None,
                capture_pending: false,
            },
        );
    }

    /// `bars` as the runs are handed them: a new snapshot only on a full change; on a tail tick
    /// just the newest bar is kept, and an unchanged revision or unchanged displayed bars touch
    /// nothing.
    fn handed_bars(&mut self, bars: &[Kline], revision: BarsRevision) -> &HandedBars {
        enum Action {
            Idle,
            Sync,
            Tail,
            Full,
        }
        let meta = BarsMeta::of(bars);
        let action = match &self.handed {
            None => Action::Full,
            Some(handed) if handed.input_revision == revision.revision && handed.meta == meta => {
                Action::Idle
            }
            Some(handed)
                if revision.full <= handed.input_revision
                    && meta == handed.meta
                    && !bars.is_empty() =>
            {
                // The caller numbered a new tick, but the displayed bars are identical to what
                // the runs already saw: only remember the caller's revision.
                Action::Sync
            }
            Some(handed) => {
                let tail = revision.full <= handed.input_revision
                    && meta.len == handed.meta.len
                    && meta.first_open == handed.meta.first_open
                    && meta.last_open == handed.meta.last_open
                    && !bars.is_empty();
                if tail { Action::Tail } else { Action::Full }
            }
        };
        crate::perf::timing("handed_bars.ns", || match action {
            Action::Idle => {
                crate::perf::count("handed_revision_hits", 1);
            }
            Action::Sync => {
                crate::perf::count("handed_revision_hits", 1);
                let handed = self.handed.as_mut().expect("bars were handed before");
                handed.input_revision = revision.revision;
            }
            Action::Tail => {
                crate::perf::count("handed_tail_calls", 1);
                crate::perf::count("handed_tail_bars", 1);
                self.handed_tokens = self.handed_tokens.wrapping_add(1);
                let token = self.handed_tokens;
                let last = bars.last().expect("a tail change has a newest bar").clone();
                let handed = self.handed.as_mut().expect("bars were handed before");
                handed.tail = Some(last);
                handed.token = token;
                handed.input_revision = revision.revision;
                handed.meta = meta;
            }
            Action::Full => {
                crate::perf::count("handed_copy_calls", 1);
                crate::perf::count("handed_copy_bars", bars.len() as u64);
                self.handed_tokens = self.handed_tokens.wrapping_add(1);
                let token = self.handed_tokens;
                self.handed = Some(HandedBars {
                    full: Arc::new(bars.to_vec()),
                    #[cfg(test)]
                    fingerprint: candles_fingerprint(bars),
                    token,
                    full_epoch: token,
                    tail: None,
                    input_revision: revision.revision,
                    meta,
                });
            }
        });
        self.handed.as_ref().expect("bars were just handed")
    }

    /// The clock the visible-range debounce reads: real time, or a test's fixed instant.
    fn current_instant(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }

    /// Tests only: fixes the debounce clock, or returns it to real time.
    #[cfg(test)]
    pub(crate) fn set_test_now(&mut self, now: Option<Instant>) {
        self.test_now = now;
    }

    /// What keeps the series instance `id`'s run reads.
    #[cfg(test)]
    pub(crate) fn held_series_for_tests(&self, id: u64) -> Option<SeriesHold> {
        self.runs.get(&id).map(|run| run.held_series.clone())
    }

    /// Which request instance `id`'s run is on.
    #[cfg(test)]
    pub(crate) fn generation_for_tests(&self, id: u64) -> Option<u64> {
        self.runs.get(&id).map(|run| run.generation)
    }

    /// `(worker updates, worker rebuilds)` for instance `id`'s run, if it has one.
    #[cfg(test)]
    pub(crate) fn worker_counts_for_tests(&self, id: u64) -> Option<(u64, u64)> {
        self.runs.get(&id).map(|run| run.worker.counts_for_tests())
    }

    /// What instance `id`'s last run drew, with its style applied.
    #[cfg(test)]
    pub(crate) fn styled_for_tests(&self, id: u64) -> Option<&VisualOutput> {
        self.runs.get(&id).map(|run| &*run.styled)
    }
}
