//! Ready-made Pine outputs kept on the card by series: switching back to a timeframe shows its
//! indicators at once while a changed series or setting recomputes in the background.
//!
//! The cache holds no run, worker, session or requested series; it keeps only the computed
//! output, the bars it was computed over (shared by every instance of a frame) and the identity
//! and bars stamps needed to tell a fresh entry from a stale one. Styled outputs are memoized so
//! unchanged frames reuse the same `Arc` and the card's remap cache hits.

use crate::host::pine::chart::{
    BarsMeta, BarsRevision, CacheCapture, InstanceStatus, Series, candles_fingerprint,
    imported_libraries, reads_chart_colors, reads_visible_range,
};
use crate::model::pine::instance::{PineInstance, StoredInput, VisualOrder};
use degenview_market_core::{Kline, Timeframe};
use degenview_pine::compiler::program::{ChartTheme, VisualOutput};
use degenview_pine::outputs::rebase::BarMap;
use degenview_pine::outputs::style_overrides::{StyleOverrides, StyleRow, style_rows};
use degenview_pine::syntax::token::Diagnostic;
use std::collections::HashMap;
use std::sync::Arc;

/// How many series (timeframes/markets/chart types) one card keeps outputs for, newest first.
pub(crate) const MAX_SERIES: usize = 4;

/// The bars a cached output was computed over, by revision, shape and content fingerprint.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(crate) struct BarsStamp {
    revision: BarsRevision,
    meta: BarsMeta,
    fingerprint: u64,
}

struct MapMemo {
    window: Arc<Vec<Kline>>,
    output_bars: Arc<Vec<Kline>>,
    map: Option<BarMap>,
}

struct StyledMemo {
    window: Arc<Vec<Kline>>,
    output_bars: Arc<Vec<Kline>>,
    overrides: HashMap<String, String>,
    styled: Arc<VisualOutput>,
}

struct Entry {
    source: Arc<str>,
    inputs: HashMap<String, StoredInput>,
    libraries: Option<u64>,
    theme: ChartTheme,
    visible_range: Option<(i64, i64)>,
    last_is_closed: bool,
    bars: BarsStamp,
    output: Arc<VisualOutput>,
    output_bars: Arc<Vec<Kline>>,
    error: Option<Diagnostic>,
    own_data: bool,
    /// The output may depend on another series (`request.*`, own data): never fresh without a run.
    external_data: bool,
    map: Option<MapMemo>,
    styled: Option<StyledMemo>,
}

impl Entry {
    fn bars_match(&mut self, stamp: BarsStamp) -> bool {
        if self.bars.revision == stamp.revision && self.bars.meta == stamp.meta {
            return true;
        }
        if self.bars.fingerprint == stamp.fingerprint {
            // Same bars with another revision (a timeframe switch re-numbers the chart): keep the
            // fast revision+shape path for the next frame.
            self.bars.revision = stamp.revision;
            self.bars.meta = stamp.meta;
            return true;
        }
        false
    }

    /// Whether the entry was computed for `instance`'s source, inputs and libraries.
    fn matches_instance(&self, instance: &PineInstance) -> bool {
        (Arc::ptr_eq(&self.source, &instance.source) || self.source == instance.source)
            && self.inputs == instance.inputs
            && self.libraries == imported_libraries(&instance.source)
    }

    fn identity_matches(
        &self,
        instance: &PineInstance,
        theme: ChartTheme,
        visible_range: Option<(i64, i64)>,
        last_is_closed: bool,
    ) -> bool {
        if !self.matches_instance(instance) {
            return false;
        }
        if reads_chart_colors(&instance.source) && self.theme != theme {
            return false;
        }
        let expected_range = if reads_visible_range(&instance.source) {
            visible_range
        } else {
            None
        };
        self.visible_range == expected_range && self.last_is_closed == last_is_closed
    }

    fn is_fresh(
        &mut self,
        instance: &PineInstance,
        theme: ChartTheme,
        visible_range: Option<(i64, i64)>,
        last_is_closed: bool,
        stamp: BarsStamp,
        window: &Arc<Vec<Kline>>,
    ) -> bool {
        // A script reading another series (`request.*`, own data, an importing library) can have
        // its output changed by that series being rewritten while the chart's bars and this
        // entry's identity stay the same. Only a live run, which checks its held series, may
        // confirm it: never take it as fresh from the cache alone.
        !self.external_data
            && self.identity_matches(instance, theme, visible_range, last_is_closed)
            && self.bars_match(stamp)
            && self.ensure_fits(window)
    }

    fn refresh_map(&mut self, window: &Arc<Vec<Kline>>) {
        if let Some(memo) = &self.map
            && Arc::ptr_eq(&memo.window, window)
            && Arc::ptr_eq(&memo.output_bars, &self.output_bars)
        {
            return;
        }
        crate::perf::count("script_cache_bar_maps", 1);
        let map = crate::perf::timing("script_cache_map.ns", || {
            BarMap::new(&self.output_bars, window)
        });
        self.map = Some(MapMemo {
            window: Arc::clone(window),
            output_bars: Arc::clone(&self.output_bars),
            map,
        });
    }

    fn ensure_fits(&mut self, window: &Arc<Vec<Kline>>) -> bool {
        self.refresh_map(window);
        self.map.as_ref().is_some_and(|memo| memo.map.is_some())
    }

    fn styled(
        &mut self,
        overrides: &HashMap<String, String>,
        window: &Arc<Vec<Kline>>,
    ) -> Option<Arc<VisualOutput>> {
        if let Some(memo) = &self.styled
            && Arc::ptr_eq(&memo.window, window)
            && Arc::ptr_eq(&memo.output_bars, &self.output_bars)
            && memo.overrides == *overrides
        {
            crate::perf::count("script_cache_style_hits", 1);
            return Some(Arc::clone(&memo.styled));
        }
        self.refresh_map(window);
        let map = self.map.as_ref()?.map.clone()?;
        crate::perf::count("script_cache_style_builds", 1);
        let styled = Arc::new(
            StyleOverrides::new(overrides.clone())
                .apply(&self.output)
                .on_bars(&map)
                .index_fill_gaps(),
        );
        self.styled = Some(StyledMemo {
            window: Arc::clone(window),
            output_bars: Arc::clone(&self.output_bars),
            overrides: overrides.clone(),
            styled: Arc::clone(&styled),
        });
        Some(styled)
    }
}

struct Slot {
    series: Series,
    entries: HashMap<u64, Entry>,
    /// The window bars every styled output of this series is laid on. Kept while the bars' open
    /// times stay the same, so an unchanged frame builds no new bar map or output.
    window: Option<Arc<Vec<Kline>>>,
}

/// Whether two slices have the same bar open times (length and ends, as bars are strictly
/// ordered): what a `BarMap` actually reads of its chart bars.
fn same_open_shape(a: &[Kline], b: &[Kline]) -> bool {
    a.len() == b.len()
        && a.first().map(|bar| bar.open_time) == b.first().map(|bar| bar.open_time)
        && a.last().map(|bar| bar.open_time) == b.last().map(|bar| bar.open_time)
}

impl Slot {
    fn window_bars(&mut self, window: &[Kline]) -> Arc<Vec<Kline>> {
        if let Some(bars) = &self.window
            && same_open_shape(bars, window)
        {
            return Arc::clone(bars);
        }
        let bars = Arc::new(window.to_vec());
        self.window = Some(Arc::clone(&bars));
        bars
    }
}

/// The computed outputs of a card's scripts, per series, newest series first.
#[derive(Default)]
pub(crate) struct ScriptOutputCache {
    slots: Vec<Slot>,
    /// The series whose cached output the last frame displayed (for status/style queries without a
    /// run).
    displayed: Option<Series>,
    /// The bars state the last fingerprint was worked out for.
    last_stamp: Option<BarsStamp>,
}

impl ScriptOutputCache {
    /// Drops every cached series (market change, script list replaced, preview source change).
    pub(crate) fn clear(&mut self) {
        self.slots.clear();
        self.displayed = None;
        self.last_stamp = None;
    }

    /// Forgets which series is on screen (scripts stopped), keeping the cached outputs.
    pub(crate) fn clear_displayed(&mut self) {
        self.displayed = None;
    }

    pub(crate) fn set_displayed(&mut self, series: Option<Series>) {
        self.displayed = series;
    }

    /// Drops one instance from every series (the script was removed from the card).
    pub(crate) fn remove_instance(&mut self, id: u64) {
        for slot in &mut self.slots {
            slot.entries.remove(&id);
        }
        self.slots.retain(|slot| !slot.entries.is_empty());
    }

    /// Drops the cached outputs of `timeframe` (a rewritten, restarted or emptied history).
    pub(crate) fn invalidate_timeframe(&mut self, timeframe: Timeframe) {
        self.slots
            .retain(|slot| slot.series.timeframe != Some(timeframe));
        if self.displayed.as_ref().and_then(|series| series.timeframe) == Some(timeframe) {
            self.displayed = None;
        }
        self.last_stamp = None;
    }

    fn slot_index(&self, series: &Series) -> Option<usize> {
        self.slots.iter().position(|slot| slot.series == *series)
    }

    fn touch(&mut self, series: &Series) -> Option<usize> {
        let index = self.slot_index(series)?;
        if index != 0 {
            let slot = self.slots.remove(index);
            self.slots.insert(0, slot);
        }
        Some(0)
    }

    /// The bars stamp for `window`: the fast revision+shape path when they did not change, and a
    /// content fingerprint once when they did.
    pub(crate) fn stamp_for(&mut self, window: &[Kline], revision: BarsRevision) -> BarsStamp {
        let meta = BarsMeta::of(window);
        if let Some(last) = self.last_stamp
            && last.revision == revision
            && last.meta == meta
        {
            return last;
        }
        let stamp = BarsStamp {
            revision,
            meta,
            fingerprint: candles_fingerprint(window),
        };
        self.last_stamp = Some(stamp);
        stamp
    }

    /// Stores the output of one run confirmed for the frame's current bars and look.
    pub(crate) fn store_capture(
        &mut self,
        series: &Series,
        stamp: BarsStamp,
        window: &[Kline],
        capture: CacheCapture,
    ) {
        let slot = match self.slot_index(series) {
            Some(index) => {
                let slot = self.slots.remove(index);
                self.slots.insert(0, slot);
                &mut self.slots[0]
            }
            None => {
                if self.slots.len() >= MAX_SERIES {
                    self.slots.pop();
                }
                self.slots.insert(
                    0,
                    Slot {
                        series: series.clone(),
                        entries: HashMap::new(),
                        window: None,
                    },
                );
                &mut self.slots[0]
            }
        };
        if same_open_shape(&capture.output_bars, window) {
            slot.window = Some(Arc::clone(&capture.output_bars));
        } else if slot
            .window
            .as_ref()
            .is_none_or(|bars| !same_open_shape(bars, window))
        {
            slot.window = Some(Arc::new(window.to_vec()));
        }
        slot.entries.insert(
            capture.id,
            Entry {
                source: capture.source,
                inputs: capture.inputs,
                libraries: capture.libraries,
                theme: capture.theme,
                visible_range: capture.visible_range,
                last_is_closed: capture.last_is_closed,
                bars: stamp,
                output: capture.output,
                output_bars: capture.output_bars,
                error: capture.error,
                own_data: capture.own_data,
                external_data: capture.external_data,
                map: None,
                styled: None,
            },
        );
    }

    /// Styled outputs of every visible instance when every one of them has a fresh entry for
    /// `series` and `window`, else `None`.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn fresh_outputs(
        &mut self,
        series: &Series,
        window: &[Kline],
        stamp: BarsStamp,
        theme: ChartTheme,
        visible_range: Option<(i64, i64)>,
        last_is_closed: bool,
        instances: &[PineInstance],
    ) -> Option<Vec<(Arc<VisualOutput>, VisualOrder, u64)>> {
        if !instances.iter().any(|instance| instance.visible) {
            return None;
        }
        self.touch(series)?;
        let slot = &mut self.slots[0];
        let window_bars = slot.window_bars(window);
        let mut outputs = Vec::with_capacity(instances.len());
        for instance in instances.iter().filter(|instance| instance.visible) {
            let entry = slot.entries.get_mut(&instance.id)?;
            if !entry.is_fresh(
                instance,
                theme,
                visible_range,
                last_is_closed,
                stamp,
                &window_bars,
            ) {
                return None;
            }
            let styled = entry.styled(&instance.style_overrides, &window_bars)?;
            outputs.push((styled, instance.visual_order, instance.id));
        }
        Some(outputs)
    }

    /// Cached outputs for the visible instances of the series after it matched, whether fresh or
    /// stale, laid on `window` (only those that fit it). Never starts a run.
    pub(crate) fn waiting_outputs(
        &mut self,
        series: &Series,
        window: &[Kline],
        instances: &[PineInstance],
    ) -> Vec<(Arc<VisualOutput>, VisualOrder, u64)> {
        let Some(index) = self.touch(series) else {
            return Vec::new();
        };
        let slot = &mut self.slots[index];
        let window_bars = slot.window_bars(window);
        let mut outputs = Vec::new();
        for instance in instances.iter().filter(|instance| instance.visible) {
            let Some(entry) = slot.entries.get_mut(&instance.id) else {
                continue;
            };
            if let Some(styled) = entry.styled(&instance.style_overrides, &window_bars) {
                outputs.push((styled, instance.visual_order, instance.id));
            }
        }
        outputs
    }

    /// One cached entry styled for the visible instance, when the series matches and the entry
    /// fits `window` (stale display while a worker recomputes).
    pub(crate) fn styled_entry(
        &mut self,
        series: &Series,
        window: &[Kline],
        instance: &PineInstance,
    ) -> Option<Arc<VisualOutput>> {
        let index = self.touch(series)?;
        let slot = &mut self.slots[index];
        let window_bars = slot.window_bars(window);
        let entry = slot.entries.get_mut(&instance.id)?;
        entry.styled(&instance.style_overrides, &window_bars)
    }

    /// A cached entry laid directly on the bars a snapshot draws (which are the full chart bars,
    /// not the bounded script window).
    pub(crate) fn snapshot_style(
        &self,
        series: &Series,
        id: u64,
        overrides: &HashMap<String, String>,
        bars: &[Kline],
    ) -> Option<Arc<VisualOutput>> {
        let slot = self.slots.iter().find(|slot| slot.series == *series)?;
        let entry = slot.entries.get(&id)?;
        let map = BarMap::new(&entry.output_bars, bars)?;
        Some(Arc::new(
            StyleOverrides::new(overrides.clone())
                .apply(&entry.output)
                .on_bars(&map)
                .index_fill_gaps(),
        ))
    }

    /// The status of an instance's displayed cached output, if it is visible and has an entry for
    /// the series the card last showed.
    pub(crate) fn displayed_status(
        &self,
        id: u64,
        instances: &[PineInstance],
    ) -> Option<InstanceStatus<'_>> {
        if !instances
            .iter()
            .any(|instance| instance.id == id && instance.visible)
        {
            return None;
        }
        let series = self.displayed.as_ref()?;
        let slot = self.slots.iter().find(|slot| slot.series == *series)?;
        let entry = slot.entries.get(&id)?;
        Some(InstanceStatus {
            output: &entry.output,
            error: entry.error.as_ref(),
        })
    }

    /// The status of `instance` from an entry of `series` (and matching identity), for views that
    /// ask about a chart no frame has drawn since.
    pub(crate) fn status_for(
        &self,
        instance: &PineInstance,
        series: &Series,
    ) -> Option<InstanceStatus<'_>> {
        if !instance.visible {
            return None;
        }
        let slot = self.slots.iter().find(|slot| slot.series == *series)?;
        let entry = slot.entries.get(&instance.id)?;
        if !entry.matches_instance(instance) {
            return None;
        }
        Some(InstanceStatus {
            output: &entry.output,
            error: entry.error.as_ref(),
        })
    }

    /// What can be restyled in an instance's cached output, if the script no longer has a run.
    /// Only the displayed series is considered, and only an entry computed for this instance's
    /// current source, inputs, libraries and timeframe: another timeframe or an old script must
    /// not leak its rows.
    pub(crate) fn style_rows(
        &self,
        instance: &PineInstance,
        timeframe: Option<Timeframe>,
    ) -> Option<Vec<StyleRow>> {
        if !instance.visible {
            return None;
        }
        let series = self.displayed.as_ref()?;
        if series.timeframe != timeframe {
            return None;
        }
        let slot = self.slots.iter().find(|slot| slot.series == *series)?;
        let entry = slot.entries.get(&instance.id)?;
        if !entry.matches_instance(instance) {
            return None;
        }
        Some(style_rows(&entry.output))
    }

    /// Whether any visible instance's displayed cached output was computed reading the user's own
    /// data.
    pub(crate) fn displayed_own_data(&self, instances: &[PineInstance]) -> bool {
        let Some(series) = self.displayed.as_ref() else {
            return false;
        };
        let Some(slot) = self.slots.iter().find(|slot| slot.series == *series) else {
            return false;
        };
        instances.iter().any(|instance| {
            instance.visible
                && slot
                    .entries
                    .get(&instance.id)
                    .is_some_and(|entry| entry.own_data)
        })
    }

    #[cfg(test)]
    pub(crate) fn series_count(&self) -> usize {
        self.slots.len()
    }

    #[cfg(test)]
    pub(crate) fn entry_count(&self) -> usize {
        self.slots.iter().map(|slot| slot.entries.len()).sum()
    }

    #[cfg(test)]
    pub(crate) fn entry_matches_instance_for_tests(
        &self,
        series: &Series,
        instance: &PineInstance,
    ) -> Option<bool> {
        let slot = self.slots.iter().find(|slot| slot.series == *series)?;
        Some(slot.entries.get(&instance.id)?.matches_instance(instance))
    }

    #[cfg(test)]
    pub(crate) fn has_entry(&self, series: &Series, id: u64) -> bool {
        self.slots
            .iter()
            .find(|slot| slot.series == *series)
            .is_some_and(|slot| slot.entries.contains_key(&id))
    }

    #[cfg(test)]
    pub(crate) fn series_timeframes(&self) -> Vec<Option<Timeframe>> {
        self.slots
            .iter()
            .map(|slot| slot.series.timeframe)
            .collect()
    }

    /// The window snapshot `series` holds, if any (for memory/Arc stability tests).
    #[cfg(test)]
    pub(crate) fn stored_window(&self, series: &Series) -> Option<Arc<Vec<Kline>>> {
        self.slots
            .iter()
            .find(|slot| slot.series == *series)?
            .window
            .clone()
    }

    #[cfg(test)]
    pub(crate) fn entry_bars(&self, series: &Series, id: u64) -> Option<Arc<Vec<Kline>>> {
        self.slots
            .iter()
            .find(|slot| slot.series == *series)?
            .entries
            .get(&id)
            .map(|entry| Arc::clone(&entry.output_bars))
    }

    #[cfg(test)]
    pub(crate) fn styled_arc(
        &mut self,
        series: &Series,
        window: &[Kline],
        instance: &PineInstance,
    ) -> Option<Arc<VisualOutput>> {
        self.styled_entry(series, window, instance)
    }
}
