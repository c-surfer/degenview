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

#[test]
fn cached_style_rows_follow_the_current_instance_series_and_script() {
    let script_a = "//@version=6\nindicator(\"StyleA\")\nlen = input.int(1, \"Len\")\nplot(close)\nplot(open)\n";
    let script_b = "//@version=6\nindicator(\"StyleB\")\nplot(high)\n";
    let script_c = "//@version=6\nindicator(\"StyleC\")\nplot(low)\nplot(close)\nplot(open)\n";
    let mut h = Harness::new(ChartCanvas::default());
    h.card.set_timeframe(Timeframe::HOUR_4);
    let a = h.card.add_pine_instance(None, "StyleA", script_a);
    let c = h.card.add_pine_instance(None, "StyleC", script_c);
    wait_for_run(&mut h, a);
    wait_for_run(&mut h, c);
    h.card.stop_scripts();
    h.frame();

    // The matching cached instance gets its own rows, not another script's.
    assert_eq!(h.card.pine_style_rows(a).map(|rows| rows.len()), Some(2));
    assert_eq!(h.card.pine_style_rows(c).map(|rows| rows.len()), Some(3));

    // Inputs are part of the instance identity: old rows are not served for the new inputs.
    let changed_inputs = HashMap::from([("len".to_owned(), InputValue::Int(20))]);
    h.card.set_pine_instance_inputs(a, &changed_inputs);
    assert!(h.card.pine_style_rows(a).is_none());
    h.card.set_pine_instance_inputs(a, &HashMap::new());
    assert_eq!(h.card.pine_style_rows(a).map(|rows| rows.len()), Some(2));

    // Another source under the same id is another script: its rows are not the old script's.
    h.card.update_pine_instances(|instance| {
        if instance.id == a {
            instance.source = script_b.into();
            true
        } else {
            false
        }
    });
    assert!(h.card.pine_style_rows(a).is_none());
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(a), Some(1));
    assert!(
        h.card.pine_style_rows(a).is_none(),
        "the old script's rows are dropped while the new script compiles"
    );
    wait_until("the edited script's rows never arrived", || {
        h.frame();
        h.card.pine_style_rows(a).map(|rows| rows.len()) == Some(1)
    });
    assert_eq!(
        h.card.pine_style_rows(a).map(|rows| rows.len()),
        Some(1),
        "the new script's rows are shown once it has run"
    );

    // Another timeframe has no cached rows for this script, even while the old slot is kept.
    h.card.set_timeframe(Timeframe::HOUR_1);
    h.card.stop_scripts();
    assert!(
        h.card
            .script_cache_has_entry_for_tests(&series_of(&h, Timeframe::HOUR_4), c)
    );
    assert!(h.card.pine_style_rows(c).is_none());
    h.frame();
    assert!(h.card.pine_style_rows(c).is_none());
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.card.stop_scripts();
    h.frame();
    assert_eq!(h.card.pine_style_rows(c).map(|rows| rows.len()), Some(3));

    // Removing the instance drops its rows; a mixed-up series never keeps them.
    h.card.remove_pine_instance(a);
    assert!(h.card.pine_style_rows(a).is_none());
    h.card.stop_scripts();
    h.card
        .set_market(DataSource::Binance, "BTCUSDT", Timeframe::HOUR_4);
    h.card
        .set_market(DataSource::Binance, "ETHUSDT", Timeframe::HOUR_4);
    assert!(h.card.pine_style_rows(c).is_none());
}

#[test]
fn a_request_security_script_is_never_fresh_from_the_cache_after_a_restated_series() {
    use degenview_data_core::{DataKind, Observation, SymbolCode, SymbolDefinition, Values};
    use degenview_market::ports::series::SeriesLibrary;
    const HOUR: i64 = 3_600_000;

    let code = SymbolCode::parse("CACHE_EXT_RESTATE").unwrap();
    crate::service::custom::add_for_test(SymbolDefinition::new(
        code.clone(),
        "test",
        DataKind::Ticks,
    ));
    let store = crate::service::custom::library().observations().unwrap();
    let write_series = |price: f64| {
        let observations: Vec<_> = (1..300)
            .map(|hour| Observation::at(hour * HOUR, Values::Tick { price }))
            .collect();
        store.write(&code, &observations).unwrap();
    };
    let script = format!(
        "//@version=6\nindicator(\"CacheExternal\")\n\
         plot(request.security(\"CUSTOM:{}\", \"60\", close))\n",
        code.as_str()
    );

    write_series(777.0);
    let mut h = Harness::new(ChartCanvas::default());
    let id = h.card.add_pine_instance(None, "CacheExternal", &script);
    wait_for_plot(&mut h, id, 777.0);

    // A live run restarts when the requested series is rewritten, and shows the new value.
    write_series(888.0);
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    assert_eq!(
        last_plot(&h, id),
        Some(777.0),
        "the old output stays up while the restated run computes"
    );
    wait_for_plot(&mut h, id, 888.0);

    // Returning to the same series after stopping does not take the cached output as fresh:
    // the worker runs again, while the cached output stands in until it answers.
    h.card.stop_scripts();
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    assert_eq!(
        last_plot(&h, id),
        Some(888.0),
        "the cached output is shown while the external script reruns"
    );
    wait_until("the external script worker never finished", || {
        h.frame();
        h.card.pine_worker_counts_for_tests(id) == Some((1, 1))
    });

    // A later rewrite is picked up after a stop/return too, never showing the old value forever.
    h.card.stop_scripts();
    write_series(999.0);
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    assert_eq!(last_plot(&h, id), Some(888.0));
    wait_for_plot(&mut h, id, 999.0);

    // Waiting shows the cached output and no worker; leaving the wait starts the worker rather
    // than taking the request.security entry as fresh.
    h.card.stop_scripts();
    write_series(1_111.0);
    h.card.set_scripts_waiting(true);
    h.frame();
    assert_eq!(last_plot(&h, id), Some(999.0));
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
    h.card.set_scripts_waiting(false);
    h.frame();
    assert_eq!(h.card.pine_generation_for_tests(id), Some(1));
    assert_eq!(last_plot(&h, id), Some(999.0));
    wait_for_plot(&mut h, id, 1_111.0);
}

const CACHE_STYLE_SOURCE: &str = "//@version=6\nindicator(\"CacheStyleA\")\n\
    len = input.int(1, \"Len\")\n\
    if len == 20\n    runtime.error(\"stop\")\n\
    plot(close, title = \"OldClose\")\nplot(open, title = \"OldOpen\")\n";
const CACHE_STYLE_RUNTIME_FAILURE: &str = "//@version=6\nindicator(\"CacheRuntimeFail\")\n\
    if bar_index == 2\n    runtime.error(\"stop\")\nplot(low, title = \"NewLow\")\n";
const CACHE_STYLE_COMPILE_FAILURE: &str = "//@version=6\nindicator(\"CacheCompileFail\")\n\
    plot(no_such_function(), title = \"Broken\")\n";

fn wait_for_script_error(h: &mut Harness, ids: &[u64]) {
    wait_until("the script never reported its error", || {
        h.frame();
        ids.iter().all(|id| {
            h.card
                .pine_status(*id)
                .is_some_and(|status| status.error.is_some())
        })
    });
}

fn assert_no_old_titles(rows: &[degenview_pine::outputs::style_overrides::StyleRow]) {
    for row in rows {
        assert!(
            row.title != "OldClose" && row.title != "OldOpen",
            "the old output's row leaked: {}",
            row.title
        );
    }
}

#[test]
fn a_failed_source_change_never_borrows_the_last_valid_outputs_rows_or_cache_origin() {
    let mut h = Harness::new(ChartCanvas::default());
    h.card.set_timeframe(Timeframe::HOUR_4);
    let a = h
        .card
        .add_pine_instance(None, "CacheStyleA", CACHE_STYLE_SOURCE);
    let b = h
        .card
        .add_pine_instance(None, "CacheStyleA", CACHE_STYLE_SOURCE);
    wait_for_run(&mut h, a);
    wait_for_run(&mut h, b);
    let old_bars = h.card.pine_status(a).expect("status").output.bar_count;
    assert_eq!(h.card.pine_style_rows(a).map(|rows| rows.len()), Some(2));
    assert_eq!(h.card.pine_style_rows(b).map(|rows| rows.len()), Some(2));
    let series4 = series_of(&h, Timeframe::HOUR_4);
    assert!(h.card.script_cache_has_entry_for_tests(&series4, a));
    assert!(h.card.script_cache_has_entry_for_tests(&series4, b));

    // `a` stops compiling, `b` stops at runtime: both keep their last valid output up.
    h.card.update_pine_instances(|instance| {
        if instance.id == a {
            instance.source = CACHE_STYLE_COMPILE_FAILURE.into();
            true
        } else if instance.id == b {
            instance.source = CACHE_STYLE_RUNTIME_FAILURE.into();
            true
        } else {
            false
        }
    });
    assert!(h.card.pine_style_rows(a).is_none());
    assert!(h.card.pine_style_rows(b).is_none());
    wait_for_script_error(&mut h, &[a, b]);
    for id in [a, b] {
        let status = h.card.pine_status(id).expect("a status");
        assert!(status.error.is_some());
        assert_eq!(status.output.bar_count, old_bars, "the old output stays up");
        assert_eq!(status.output.plots.len(), 2, "the old output stays up");
        assert!(
            h.card.pine_style_rows(id).is_none(),
            "the old output's rows are not offered for the changed source"
        );
        let instance = h
            .card
            .pine_instances()
            .iter()
            .find(|instance| instance.id == id)
            .expect("an instance")
            .clone();
        assert_eq!(
            h.card
                .script_cache_entry_matches_instance_for_tests(&series4, &instance),
            Some(false),
            "the cache entry keeps its old origin, not the failed new script's"
        );
    }

    // Stopping the runs and returning from another timeframe never serves the old rows.
    h.card.stop_scripts();
    assert!(h.card.pine_style_rows(a).is_none());
    assert!(h.card.pine_style_rows(b).is_none());
    h.card.set_timeframe(Timeframe::HOUR_1);
    h.card.stop_scripts();
    h.frame();
    assert!(h.card.pine_style_rows(a).is_none());
    assert!(h.card.pine_style_rows(b).is_none());
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.card.stop_scripts();
    assert!(h.card.pine_style_rows(a).is_none());
    assert!(h.card.pine_style_rows(b).is_none());
    h.frame();
    assert!(h.card.pine_style_rows(a).is_none());
    assert!(h.card.pine_style_rows(b).is_none());

    // A fresh failed run may declare the new script's own rows, never the old output's.
    wait_for_script_error(&mut h, &[a, b]);
    assert!(h.card.pine_style_rows(a).is_none());
    if let Some(rows) = h.card.pine_style_rows(b) {
        assert_no_old_titles(&rows);
    }
}

#[test]
fn a_failed_input_change_never_borrows_the_last_valid_outputs_rows_or_cache_origin() {
    let mut h = Harness::new(ChartCanvas::default());
    h.card.set_timeframe(Timeframe::HOUR_4);
    let id = h
        .card
        .add_pine_instance(None, "CacheStyleA", CACHE_STYLE_SOURCE);
    wait_for_run(&mut h, id);
    let old_bars = h.card.pine_status(id).expect("status").output.bar_count;
    assert_eq!(h.card.pine_style_rows(id).map(|rows| rows.len()), Some(2));
    let series4 = series_of(&h, Timeframe::HOUR_4);
    assert_eq!(
        h.card
            .script_cache_entry_matches_instance_for_tests(&series4, &h.card.pine_instances()[0],),
        Some(true)
    );

    h.card.set_pine_instance_inputs(
        id,
        &HashMap::from([("len".to_owned(), InputValue::Int(20))]),
    );
    wait_for_script_error(&mut h, &[id]);
    let status = h.card.pine_status(id).expect("a status");
    assert!(status.error.is_some());
    assert_eq!(status.output.bar_count, old_bars, "the old output stays up");
    assert_eq!(status.output.plots.len(), 2);
    assert!(
        h.card.pine_style_rows(id).is_none(),
        "the old output's rows are not offered for the new inputs"
    );
    let instance = h.card.pine_instances()[0].clone();
    assert_eq!(
        h.card
            .script_cache_entry_matches_instance_for_tests(&series4, &instance),
        Some(false),
        "the cache entry keeps its old inputs, not the failed new run's"
    );

    h.card.stop_scripts();
    assert!(h.card.pine_style_rows(id).is_none());
    h.card.set_timeframe(Timeframe::HOUR_1);
    h.card.stop_scripts();
    h.frame();
    assert!(h.card.pine_style_rows(id).is_none());
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.card.stop_scripts();
    assert!(h.card.pine_style_rows(id).is_none());
    h.frame();
    assert!(h.card.pine_style_rows(id).is_none());
}

#[test]
fn a_failed_library_change_never_borrows_the_last_valid_outputs_rows_or_cache_origin() {
    let _restore = CatalogRestore::new();
    let library = |source: &str| LocalScript {
        id: "cache-style-lib".into(),
        name: "CacheStyleLib".into(),
        script_type: ScriptType::Library,
        source: source.into(),
        latest_revision_id: None,
        created_at_ms: 0,
        modified_at_ms: 0,
        is_favorite: false,
        compile_record: None,
    };
    LibraryRegistry::publish(&[library(
        "//@version=6\nlibrary(\"CacheStyleLib\")\nexport one() =>\n    1\n",
    )]);
    let script = "//@version=6\nindicator(\"CacheLibStyle\")\n\
        import me/CacheStyleLib/1 as lib\n\
        plot(lib.one(), title = \"OldLib\")\nplot(close, title = \"OldClose\")\n";
    let mut h = Harness::new(ChartCanvas::default());
    h.card.set_timeframe(Timeframe::HOUR_4);
    let id = h.card.add_pine_instance(None, "CacheLibStyle", script);
    wait_for_run(&mut h, id);
    let old_bars = h.card.pine_status(id).expect("status").output.bar_count;
    assert_eq!(h.card.pine_style_rows(id).map(|rows| rows.len()), Some(2));
    let series4 = series_of(&h, Timeframe::HOUR_4);
    assert_eq!(
        h.card
            .script_cache_entry_matches_instance_for_tests(&series4, &h.card.pine_instances()[0],),
        Some(true)
    );

    LibraryRegistry::publish(&[library(
        "//@version=6\nlibrary(\"CacheStyleLib\")\nexport one() =>\n    no_such_library_call()\n",
    )]);
    wait_for_script_error(&mut h, &[id]);
    let status = h.card.pine_status(id).expect("a status");
    assert!(status.error.is_some());
    assert_eq!(status.output.bar_count, old_bars, "the old output stays up");
    assert_eq!(status.output.plots.len(), 2);
    assert!(
        h.card.pine_style_rows(id).is_none(),
        "the old library's rows are not offered for the new library catalog"
    );
    let instance = h.card.pine_instances()[0].clone();
    assert_eq!(
        h.card
            .script_cache_entry_matches_instance_for_tests(&series4, &instance),
        Some(false),
        "the cache entry keeps its old library catalog, not the failed new one's"
    );

    h.card.stop_scripts();
    assert!(h.card.pine_style_rows(id).is_none());
    h.card.set_timeframe(Timeframe::HOUR_1);
    h.card.stop_scripts();
    h.frame();
    assert!(h.card.pine_style_rows(id).is_none());
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.card.stop_scripts();
    assert!(h.card.pine_style_rows(id).is_none());
    h.frame();
    assert!(h.card.pine_style_rows(id).is_none());
}
