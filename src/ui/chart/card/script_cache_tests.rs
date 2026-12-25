//! Behaviour of the per-card ready-made script output cache: instant returns to a timeframe,
//! cached output while waiting or recomputing, freshness and invalidation, styling and bounds.

use super::canvas_tests::{Harness, gather, series, wait_for_run};
use super::*;
use crate::model::ChartCanvas;
use crate::model::pine::script::{LocalScript, ScriptType};
use crate::service::work_queue::wait_until;
use crate::store::scripts::registry::{CatalogRestore, LibraryRegistry};
use degenview_market_core::market::history::SCRIPT_DEPTH;
use degenview_pine::compiler::program::InputValue;

const PANE: &str = "//@version=6\nindicator(\"CachePane\")\nplot(close)\n";
const PANE_B: &str = "//@version=6\nindicator(\"CacheSecond\")\nplot(open)\n";
const OVERLAY: &str = "//@version=6\nindicator(\"CacheOverlay\", overlay = true)\nplot(close)\n";

fn last_plot(h: &Harness, id: u64) -> Option<f64> {
    let status = h.card.pine_status(id)?;
    status
        .output
        .plots
        .first()?
        .values
        .last()
        .copied()
        .flatten()
}

fn wait_for_plot(h: &mut Harness, id: u64, expected: f64) {
    wait_until("the plot never reached the expected value", || {
        h.frame();
        last_plot(h, id).is_some_and(|value| (value - expected).abs() < 1e-6)
    });
}

fn add_bar(mut bars: Vec<Kline>, close: f64) -> Vec<Kline> {
    let index = bars.len() as i64;
    bars.push(Kline {
        open_time: index * 3_600_000,
        close_time: (index + 1) * 3_600_000 - 1,
        open: close - 1.0,
        high: close + 2.0,
        low: close - 3.0,
        close,
        volume: 10.0 + index as f64,
    });
    bars
}

fn set_dark_light(h: &mut Harness) {
    h.card.appearance_mut().canvas.background.solid = Some([0xfd, 0xf6, 0xe3, 255]);
}

fn series_of(h: &Harness, timeframe: Timeframe) -> Series {
    h.card
        .pine_series(h.symbol, h.source, Some(timeframe), &h.candles)
}

#[test]
fn returning_to_a_timeframe_shows_its_cached_output_at_once_without_a_worker() {
    let mut h = Harness::new(ChartCanvas::default());
    h.card.set_timeframe(Timeframe::HOUR_4);
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));
    let series4 = series_of(&h, Timeframe::HOUR_4);
    assert!(h.card.script_cache_has_entry_for_tests(&series4, id));
    let bars4 = h.candles.clone();

    // A detour to another timeframe: its own run and cache entry.
    h.card.set_timeframe(Timeframe::HOUR_1);
    h.card.stop_scripts();
    wait_for_run(&mut h, id);
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));
    assert_eq!(h.card.script_cache_series_count_for_tests(), 2);

    // Back on the first timeframe with the same bars: the cached output is drawn on the first
    // frame and no worker is started.
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.card.stop_scripts();
    h.candles = bars4;
    let (shapes, pointer) = h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert_eq!(
        h.card.pine_status(id).map(|status| status.output.bar_count),
        Some(h.candles.len())
    );
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
    assert!(
        gather(&shapes)
            .texts
            .iter()
            .any(|(_, text, _)| text.contains("CachePane")),
        "the legend names the cached script on the same frame"
    );
    assert!(
        h.card.pine_style_rows(id).is_some(),
        "style rows have a cached fallback without a run"
    );
    let rect = pointer.rect.expect("the chart's rectangle");
    let snapshot = super::snapshot_tests::snapshot_shapes(&h, rect, false);
    assert!(
        super::snapshot_tests::dumped(&snapshot)
            .iter()
            .any(|shape| shape.contains("CachePane")),
        "the snapshot draws the cached script"
    );
    let instance = h.card.pine_instances()[0].clone();
    assert!(
        h.card
            .current_pine_status(
                &instance,
                "BTCUSDT",
                DataSource::Binance,
                Timeframe::HOUR_4,
                &h.candles
            )
            .is_some()
    );
    assert!(
        h.card
            .current_pine_status(
                &instance,
                "BTCUSDT",
                DataSource::Binance,
                Timeframe::HOUR_6,
                &h.candles
            )
            .is_none(),
        "a foreign timeframe has no cached status"
    );
    assert!(
        h.card
            .current_pine_status(
                &instance,
                "ETHUSDT",
                DataSource::Binance,
                Timeframe::HOUR_4,
                &h.candles
            )
            .is_none(),
        "a foreign market has no cached status"
    );
    let frozen = h
        .card
        .snapshot_outputs(&super::snapshot_tests::input(&h, false));
    assert!(
        frozen.has_plots_for_tests(),
        "the snapshot sees the cached output"
    );

    for _ in 0..4 {
        let (shapes, _) = h.frame();
        assert_eq!(h.card.pane_count(), 1);
        assert_eq!(h.card.pine_generation_for_tests(id), None);
        assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
        assert!(
            gather(&shapes)
                .texts
                .iter()
                .any(|(_, text, _)| text.contains("CachePane"))
        );
    }

    // Styled memo: unchanged frames reuse the same Arc, and the window snapshot is shared with
    // the entry's computed bars.
    let instance = h.card.pine_instances()[0].clone();
    let first = h
        .card
        .script_cache_styled_arc_for_tests(&series4, &h.candles, &instance)
        .expect("cached output");
    let second = h
        .card
        .script_cache_styled_arc_for_tests(&series4, &h.candles, &instance)
        .expect("cached output");
    assert!(Arc::ptr_eq(&first, &second), "the styled Arc is stable");
    let stored = h
        .card
        .script_cache_stored_window_for_tests(&series4)
        .expect("stored window");
    let bars = h
        .card
        .script_cache_entry_bars_for_tests(&series4, id)
        .expect("entry bars");
    assert!(
        Arc::ptr_eq(&stored, &bars),
        "the window snapshot and the entry share their bars"
    );
}

#[test]
fn waiting_for_history_shows_the_same_series_cached_output_but_never_another_series() {
    let mut h = Harness::new(ChartCanvas::default());
    h.card.set_timeframe(Timeframe::HOUR_4);
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    assert_eq!(h.card.pane_count(), 1);

    h.card.set_scripts_waiting(true);
    // Same series: cached output is laid out again on the first waiting frame, no worker.
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert!(h.card.pine_status(id).is_some());
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);

    // Another timeframe has no cached output: nothing is shown, no worker runs.
    h.card.set_timeframe(Timeframe::HOUR_1);
    for _ in 0..3 {
        h.frame();
        assert!(h.card.pine_status(id).is_none());
        assert_eq!(h.card.pane_count(), 0);
        assert_eq!(h.card.pine_generation_for_tests(id), None);
        assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
    }

    // Another market's series never uses the cached one either.
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.source = DataSource::Alpaca;
    h.symbol = "AAPL";
    h.frame();
    assert!(h.card.pine_status(id).is_none());
    assert_eq!(h.card.pane_count(), 0);
    assert_eq!(h.card.pine_generation_for_tests(id), None);

    h.source = DataSource::Binance;
    h.symbol = "BTCUSDT";
    h.frame();
    assert_eq!(
        h.card.pane_count(),
        1,
        "the matching market's series is back"
    );

    // Another construction is another series too.
    h.card.set_chart_type(ChartType::HeikinAshi);
    h.frame();
    assert!(h.card.pine_status(id).is_none());
    assert_eq!(h.card.pane_count(), 0);
    assert_eq!(h.card.pine_generation_for_tests(id), None);

    h.card.set_chart_type(ChartType::Candles);
    h.card.set_scripts_waiting(false);
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
    assert_eq!(h.card.pane_count(), 1);
}

#[test]
fn leaving_the_wait_on_unchanged_bars_is_fresh_but_changed_bars_recompute() {
    let mut h = Harness::new(ChartCanvas::default());
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    let full_bars = h.candles.clone();

    h.card.set_scripts_waiting(true);
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    h.card.set_scripts_waiting(false);
    for _ in 0..3 {
        h.frame();
        assert_eq!(h.card.pine_generation_for_tests(id), None);
        assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
        assert_eq!(
            h.card.pine_status(id).map(|status| status.output.bar_count),
            Some(full_bars.len())
        );
    }

    // Waiting on a shorter history of the same series still shows the cached output.
    h.card.set_scripts_waiting(true);
    h.candles = full_bars[..200].to_vec();
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert!(h.card.pine_status(id).is_some());
    assert_eq!(h.card.pine_generation_for_tests(id), None);

    // The wait ends on different bars (the cached output was of 300): it is laid out stale and a
    // worker recomputes in the background.
    h.card.set_scripts_waiting(false);
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    assert!(h.card.pine_status(id).is_some());
    let last_close = h.candles.last().expect("a bar").close;
    wait_for_plot(&mut h, id, last_close);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));
    assert_eq!(
        h.card.pine_status(id).map(|status| status.output.bar_count),
        Some(200)
    );
}

#[test]
fn a_tail_tick_shows_the_cached_output_while_the_worker_recomputes() {
    let mut h = Harness::new(ChartCanvas::default());
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    let old_close = h.candles.last().expect("a bar").close;
    assert_eq!(last_plot(&h, id), Some(old_close));
    h.card.stop_scripts();

    let new_close = old_close + 5.0;
    {
        let last = h.candles.last_mut().expect("a bar");
        last.close = new_close;
        last.high = last.high.max(new_close);
    }
    h.card.note_candle_tick();
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert_eq!(
        last_plot(&h, id),
        Some(old_close),
        "the cached output stays up while the worker recomputes"
    );
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    wait_for_plot(&mut h, id, new_close);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));

    // The updated output is cached: a fresh return needs no worker.
    h.card.stop_scripts();
    h.frame();
    assert_eq!(last_plot(&h, id), Some(new_close));
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
}

#[test]
fn a_new_bar_shows_the_cached_output_and_then_updates_the_cache() {
    let mut h = Harness::new(ChartCanvas::default());
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    h.card.stop_scripts();
    let new_close = 200.0;
    h.candles = add_bar(std::mem::take(&mut h.candles), new_close);
    h.card.note_candles_changed();
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert_eq!(
        h.card.pine_generation_for_tests(id),
        Some(1),
        "the new bar starts a worker"
    );
    wait_for_plot(&mut h, id, new_close);
    assert_eq!(
        h.card.pine_status(id).map(|status| status.output.bar_count),
        Some(h.candles.len())
    );
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));
    h.card.stop_scripts();
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(
        h.card.pine_status(id).map(|status| status.output.bar_count),
        Some(h.candles.len())
    );
}

#[test]
fn changed_inputs_show_the_cached_output_while_recomputing() {
    let mut h = Harness::new(ChartCanvas::default());
    let script = "//@version=6\nindicator(\"CacheInputs\")\n\
        len = input.int(1, \"Len\")\nplot(ta.sma(close, len))";
    let id = h.card.add_pine_instance(None, "CacheInputs", script);
    wait_for_run(&mut h, id);
    let old_close = h.candles.last().expect("a bar").close;
    assert_eq!(last_plot(&h, id), Some(old_close));
    h.card.stop_scripts();
    let inputs = HashMap::from([("len".to_owned(), InputValue::Int(3))]);
    h.card.set_pine_instance_inputs(id, &inputs);
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert_eq!(
        last_plot(&h, id),
        Some(old_close),
        "old inputs' output stays up while recomputing"
    );
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    let expected: f64 = h.candles[h.candles.len() - 3..]
        .iter()
        .map(|bar| bar.close)
        .sum::<f64>()
        / 3.0;
    wait_for_plot(&mut h, id, expected);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));
    h.card.stop_scripts();
    h.frame();
    assert_eq!(last_plot(&h, id), Some(expected));
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
}

#[test]
fn changed_chart_colours_show_the_cached_output_while_recomputing() {
    let mut h = Harness::new(ChartCanvas::default());
    let script = "//@version=6\nindicator(\"CacheTheme\")\nplot(color.r(chart.bg_color))";
    let id = h.card.add_pine_instance(None, "CacheTheme", script);
    wait_for_run(&mut h, id);
    let old = last_plot(&h, id).expect("plot");
    h.card.stop_scripts();
    set_dark_light(&mut h);
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert_eq!(last_plot(&h, id), Some(old));
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    wait_for_plot(&mut h, id, 0xfd as f64);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));
    h.card.stop_scripts();
    h.frame();
    assert_eq!(last_plot(&h, id), Some(0xfd as f64));
    assert_eq!(h.card.pine_generation_for_tests(id), None);
}

#[test]
fn changed_visible_range_show_the_cached_output_while_recomputing() {
    let mut h = Harness::new(ChartCanvas::default());
    h.card.set_visible_candles(60);
    let script = "//@version=6\nindicator(\"CacheRange\", overlay = true)\nplot(chart.left_visible_bar_time)\n";
    let id = h.card.add_pine_instance(None, "CacheRange", script);
    wait_for_run(&mut h, id);
    let old_range = h.card.visible_open_range(&h.candles).expect("range");
    assert_eq!(last_plot(&h, id), Some(old_range.0 as f64));
    h.card.stop_scripts();

    h.card.set_visible_candles(120);
    h.frame();
    assert_eq!(h.card.pane_count(), 0, "an overlay draws no pane");
    assert_eq!(
        last_plot(&h, id),
        Some(old_range.0 as f64),
        "the old view's cached output stays up while recomputing"
    );
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    let new_range = h.card.visible_open_range(&h.candles).expect("range");
    assert_ne!(new_range, old_range);
    wait_for_plot(&mut h, id, new_range.0 as f64);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));
    h.card.stop_scripts();
    h.frame();
    assert_eq!(last_plot(&h, id), Some(new_range.0 as f64));
    assert_eq!(h.card.pine_generation_for_tests(id), None);
}

#[test]
fn changed_library_show_the_cached_output_while_recomputing() {
    let _restore = CatalogRestore::new();
    let library = |one: i64| LocalScript {
        id: "cache-script-lib".into(),
        name: "CacheScriptLib".into(),
        script_type: ScriptType::Library,
        source: format!("//@version=6\nlibrary(\"CacheScriptLib\")\nexport one() =>\n    {one}\n"),
        latest_revision_id: None,
        created_at_ms: 0,
        modified_at_ms: 0,
        is_favorite: false,
        compile_record: None,
    };
    LibraryRegistry::publish(&[library(1)]);
    let mut h = Harness::new(ChartCanvas::default());
    let script = "//@version=6\nindicator(\"CacheLib\")\n\
        import me/CacheScriptLib/1 as lib\nplot(lib.one())\n";
    let id = h.card.add_pine_instance(None, "CacheLib", script);
    wait_for_run(&mut h, id);
    assert_eq!(last_plot(&h, id), Some(1.0));
    h.card.stop_scripts();
    LibraryRegistry::publish(&[library(2)]);
    h.frame();
    assert_eq!(h.card.pane_count(), 1);
    assert_eq!(
        last_plot(&h, id),
        Some(1.0),
        "the old library's output stays up while recompiling"
    );
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    wait_for_plot(&mut h, id, 2.0);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), Some((1, 1)));
    h.card.stop_scripts();
    h.frame();
    assert_eq!(last_plot(&h, id), Some(2.0));
    assert_eq!(h.card.pine_generation_for_tests(id), None);
}

#[test]
fn styles_apply_to_cached_output_without_a_worker() {
    let mut h = Harness::new(ChartCanvas::default());
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    h.card.stop_scripts();
    h.candles = add_bar(std::mem::take(&mut h.candles), 200.0);
    h.card.note_candles_changed();
    h.frame();
    // Start from the stale path, finish the run once, then stop it and use the cache.
    wait_for_plot(&mut h, id, 200.0);
    h.card.stop_scripts();
    h.frame();
    let series = series_of(&h, Timeframe::HOUR_1);
    let instance = h.card.pine_instances()[0].clone();
    let unstyled = h
        .card
        .script_cache_styled_arc_for_tests(&series, &h.candles, &instance)
        .expect("cached");
    let rows = h.card.pine_style_rows(id).expect("style rows");
    let mut overrides = HashMap::new();
    overrides.insert(format!("{}.width", rows[0].id()), "3".to_owned());
    h.card.set_pine_instance_style(id, overrides);
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
    let styled_instance = h.card.pine_instances()[0].clone();
    let styled = h
        .card
        .script_cache_styled_arc_for_tests(&series, &h.candles, &styled_instance)
        .expect("cached");
    assert!(
        !Arc::ptr_eq(&unstyled, &styled),
        "the style builds a new drawing"
    );
    assert_eq!(styled.plots[0].line_width, 3);
    let again = h
        .card
        .script_cache_styled_arc_for_tests(&series, &h.candles, &styled_instance)
        .expect("cached");
    assert!(Arc::ptr_eq(&styled, &again));
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
    assert_eq!(h.card.pane_count(), 1);
}

#[test]
fn hidden_removed_and_added_scripts_follow_the_cache() {
    let mut h = Harness::new(ChartCanvas::default());
    let a = h.card.add_pine_instance(None, "CachePane", PANE);
    let b = h.card.add_pine_instance(None, "CacheSecond", PANE_B);
    wait_for_run(&mut h, a);
    wait_for_run(&mut h, b);
    assert_eq!(h.card.pane_count(), 2);
    let series = series_of(&h, Timeframe::HOUR_1);
    assert_eq!(h.card.script_cache_entry_count_for_tests(), 2);
    let bars_a = h
        .card
        .script_cache_entry_bars_for_tests(&series, a)
        .expect("a");
    let bars_b = h
        .card
        .script_cache_entry_bars_for_tests(&series, b)
        .expect("b");
    assert!(
        Arc::ptr_eq(&bars_a, &bars_b),
        "one frame's bars are shared between the instances"
    );

    h.card.stop_scripts();
    h.frame();
    assert_eq!(h.card.pane_count(), 2);
    assert_eq!(h.card.pine_generation_for_tests(a), None);
    assert_eq!(h.card.pine_generation_for_tests(b), None);

    // A hidden script draws no output and launches no worker; its pane stays empty, and
    // showing it again is fresh from the cache.
    h.card.set_pine_visible(b, false);
    h.frame();
    assert_eq!(h.card.pane_count(), 2, "a hidden pane keeps its empty pane");
    assert!(h.card.pine_status(b).is_none());
    assert_eq!(h.card.pine_generation_for_tests(a), None);
    assert_eq!(h.card.pine_generation_for_tests(b), None);
    assert_eq!(
        h.card.pine_status(b).and_then(|status| status
            .output
            .plots
            .first()
            .map(|plot| plot.values.len())),
        None
    );
    h.card.set_pine_visible(b, true);
    h.frame();
    assert_eq!(h.card.pane_count(), 2);
    assert!(h.card.pine_status(b).is_some());
    assert_eq!(h.card.pine_generation_for_tests(a), None);
    assert_eq!(h.card.pine_generation_for_tests(b), None);

    // Visual order changes never rerun the script.
    h.card.set_pine_visual_order(b, VisualOrder::Front);
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(a), None);
    assert_eq!(h.card.pine_generation_for_tests(b), None);

    // Removing one forgets its cached entry; the other stays fresh.
    h.card.remove_pine_instance(a);
    assert!(!h.card.script_cache_has_entry_for_tests(&series, a));
    assert!(h.card.script_cache_has_entry_for_tests(&series, b));
    h.frame();
    assert!(h.card.pine_status(a).is_none());
    assert_eq!(h.card.pane_count(), 1);
    assert_eq!(h.card.pine_generation_for_tests(b), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(b), None);

    // A newly added script has no entry, so it is computed; the cached one keeps its output up.
    let c = h.card.add_pine_instance(None, "CacheOverlay", OVERLAY);
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(c), Some(1));
    assert!(h.card.pine_status(b).is_some());
    wait_for_run(&mut h, c);
    assert!(h.card.pine_status(c).is_some());
    assert_eq!(h.card.pane_count(), 1, "the new script is an overlay");
}

#[test]
fn the_cache_keeps_the_last_four_series_and_clears_on_market_changes() {
    let mut h = Harness::new(ChartCanvas::default());
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    let timeframes = [
        Timeframe::HOUR_1,
        Timeframe::HOUR_4,
        Timeframe::DAY_1,
        Timeframe::MINUTE_5,
        Timeframe::MINUTE_15,
    ];
    for timeframe in timeframes {
        h.card.set_timeframe(timeframe);
        h.card.stop_scripts();
        wait_for_run(&mut h, id);
    }
    assert_eq!(h.card.script_cache_series_count_for_tests(), 4);
    let stored = h.card.script_cache_timeframes_for_tests();
    assert!(!stored.contains(&Some(Timeframe::HOUR_1)), "{stored:?}");
    for timeframe in &timeframes[1..] {
        assert!(
            stored.contains(&Some(*timeframe)),
            "{timeframe:?}: {stored:?}"
        );
    }

    // Touching a stored series makes it recent, so the oldest of the others goes on eviction.
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.card.stop_scripts();
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(
        h.card.script_cache_timeframes_for_tests()[0],
        Some(Timeframe::HOUR_4)
    );

    h.card.set_timeframe(Timeframe::HOUR_6);
    h.card.stop_scripts();
    wait_for_run(&mut h, id);
    assert_eq!(h.card.script_cache_series_count_for_tests(), 4);
    let stored = h.card.script_cache_timeframes_for_tests();
    assert!(!stored.contains(&Some(Timeframe::DAY_1)), "{stored:?}");
    assert!(stored.contains(&Some(Timeframe::HOUR_4)), "{stored:?}");
    assert!(stored.contains(&Some(Timeframe::HOUR_6)), "{stored:?}");

    // Another timeframe of the same market keeps the cache; another symbol clears it.
    let before = h.card.script_cache_series_count_for_tests();
    h.card
        .set_market(DataSource::Binance, "BTCUSDT", Timeframe::HOUR_1);
    h.card
        .set_market(DataSource::Binance, "BTCUSDT", Timeframe::HOUR_4);
    assert_eq!(h.card.script_cache_series_count_for_tests(), before);
    h.card
        .set_market(DataSource::Binance, "ETHUSDT", Timeframe::HOUR_4);
    assert_eq!(h.card.script_cache_series_count_for_tests(), 0);
    assert_eq!(h.card.script_cache_entry_count_for_tests(), 0);
    let _ = id;
}

#[test]
fn replacing_the_scripts_or_preview_clears_and_bypasses_the_cache() {
    let mut h = Harness::new(ChartCanvas::default());
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    assert_eq!(h.card.script_cache_entry_count_for_tests(), 1);
    let instances = h.card.pine_instances().to_vec();
    h.card.set_pine_instances(instances);
    assert_eq!(h.card.script_cache_entry_count_for_tests(), 0);

    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    assert_eq!(h.card.script_cache_entry_count_for_tests(), 1);
    h.card.set_pine_source(Some(PANE.to_owned()));
    assert_eq!(h.card.script_cache_entry_count_for_tests(), 0);

    // The Pine Studio preview never caches: stopping its run starts a new worker.
    let mut preview = Harness::new(ChartCanvas::default());
    preview.card.set_preview();
    preview.card.set_pine_source(Some(PANE.to_owned()));
    wait_for_run(&mut preview, PREVIEW_INSTANCE);
    assert_eq!(preview.card.script_cache_entry_count_for_tests(), 0);
    preview.card.stop_scripts();
    preview.frame();
    assert_eq!(
        preview.card.pine_generation_for_tests(PREVIEW_INSTANCE),
        Some(1)
    );
    assert_eq!(preview.card.script_cache_entry_count_for_tests(), 0);
}

#[test]
fn a_long_chart_reuses_the_cached_styled_output_and_remap() {
    let mut h = Harness::new(ChartCanvas::default());
    h.candles = series(SCRIPT_DEPTH + 1_500);
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    h.card.stop_scripts();
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    let mapped = h
        .card
        .remapped_output_for_tests(id)
        .expect("the truncated window was remapped");
    assert_eq!(mapped.bar_count, h.candles.len());
    assert_eq!(h.card.pane_count(), 1);
    h.frame();
    let mapped_again = h
        .card
        .remapped_output_for_tests(id)
        .expect("the remap stays cached");
    assert!(
        Arc::ptr_eq(&mapped, &mapped_again),
        "the styled Arc is stable so the remap key hits"
    );
    assert_eq!(h.card.pine_generation_for_tests(id), None);
}

#[test]
fn cached_snapshot_and_status_do_not_leak_across_a_market_or_timeframe() {
    let mut h = Harness::new(ChartCanvas::default());
    h.card.set_timeframe(Timeframe::DAY_1);
    let id = h.card.add_pine_instance(None, "CachePane", PANE);
    wait_for_run(&mut h, id);
    h.card.stop_scripts();
    let instance = h.card.pine_instances()[0].clone();
    assert!(
        h.card
            .current_pine_status(
                &instance,
                "BTCUSDT",
                DataSource::Binance,
                Timeframe::DAY_1,
                &h.candles
            )
            .is_some(),
        "the cached series still answers its own status"
    );
    assert!(
        h.card
            .current_pine_status(
                &instance,
                "BTCUSDT",
                DataSource::Binance,
                Timeframe::HOUR_4,
                &h.candles
            )
            .is_none(),
        "another timeframe is not given the cached status"
    );
    assert!(
        h.card
            .current_pine_status(
                &instance,
                "ETHUSDT",
                DataSource::Binance,
                Timeframe::DAY_1,
                &h.candles
            )
            .is_none(),
        "another market is not given the cached status"
    );
    // A snapshot of the cached series works without a run.
    let snapshot = h
        .card
        .snapshot_outputs(&super::snapshot_tests::input(&h, false));
    assert!(snapshot.has_plots_for_tests());

    // Another timeframe's snapshot has no output over the old series.
    h.card.set_timeframe(Timeframe::HOUR_4);
    let snapshot = h
        .card
        .snapshot_outputs(&super::snapshot_tests::input(&h, false));
    assert!(
        !snapshot.has_plots_for_tests(),
        "a foreign timeframe never uses the cache"
    );
    h.card.set_timeframe(Timeframe::DAY_1);
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert!(h.card.pine_status(id).is_some());
    // A style change on the cached output never starts a worker.
    let rows = h.card.pine_style_rows(id).expect("style rows");
    h.card.set_pine_instance_style(
        id,
        HashMap::from([(format!("{}.width", rows[0].id()), "2".to_owned())]),
    );
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
}
