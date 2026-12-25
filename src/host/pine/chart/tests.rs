use super::*;
use crate::host::pine::security_cache::SeriesCache;
use crate::model::pine::script::{LocalScript, ScriptType};
use crate::service::work_queue::wait_until;
use std::time::Duration;

fn candle(open: f64, close: f64) -> Kline {
    Kline {
        open_time: 0,
        close_time: 59_999,
        open,
        high: open.max(close),
        low: open.min(close),
        close,
        volume: 1.0,
    }
}

fn hourly(count: usize) -> Vec<Kline> {
    (0..count)
        .map(|index| {
            let close = 100.0 + index as f64;
            Kline {
                open_time: index as i64 * 3_600_000,
                close_time: (index as i64 + 1) * 3_600_000 - 1,
                open: close - 1.0,
                high: close + 1.0,
                low: close - 2.0,
                close,
                volume: 10.0,
            }
        })
        .collect()
}

const PLAIN: &str = "//@version=6\nindicator(\"Plain\", overlay = true)\nplot(close)\n";

fn symbol() -> SymbolInfo {
    SymbolInfo {
        ticker: "TEST".into(),
        ticker_id: "BINANCE:TEST".into(),
        currency: "USD".into(),
        kind: "crypto".into(),
        ..SymbolInfo::default()
    }
}

fn frame<'a>(bars: &'a [Kline], symbol: &SymbolInfo) -> ChartFrame<'a> {
    frame_revised(bars, symbol, BarsRevision::default())
}

fn frame_revised<'a>(
    bars: &'a [Kline],
    symbol: &SymbolInfo,
    bars_revision: BarsRevision,
) -> ChartFrame<'a> {
    ChartFrame {
        bars,
        bars_revision,
        series: Series {
            symbol: symbol.clone(),
            timeframe: None,
            construction: None,
            bar_seconds: None,
        },
        theme: ChartTheme::DARK,
        visible_range: None,
    }
}

fn frame_in<'a>(bars: &'a [Kline], symbol: &SymbolInfo, timeframe: Timeframe) -> ChartFrame<'a> {
    let mut chart = frame(bars, symbol);
    chart.series.timeframe = Some(timeframe);
    chart
}

/// Updates until the instance's output has drawn something, and returns it.
fn wait_for_plots(
    runs: &mut ChartRuns,
    chart: &ChartFrame<'_>,
    instances: &[PineInstance],
) -> Arc<VisualOutput> {
    let ctx = egui::Context::default();
    let mut drawn = None;
    wait_until("the script never drew", || {
        if let Some((output, ..)) = runs.update(&ctx, chart, instances).pop()
            && !output.plots.is_empty()
        {
            drawn = Some(output);
        }
        drawn.is_some()
    });
    drawn.expect("drawn")
}

/// Updates until the instance's run has a result.
fn wait(runs: &mut ChartRuns, chart: &ChartFrame<'_>, instances: &[PineInstance], id: u64) {
    let ctx = egui::Context::default();
    wait_until(&format!("instance {id} did not finish"), || {
        runs.update(&ctx, chart, instances);
        runs.status(id).is_some()
    });
}

#[test]
fn another_background_runs_again_only_a_script_that_reads_it() {
    let bars = hourly(5);
    let symbol = symbol();
    let reads = "//@version=6\nindicator(\"Reads\", overlay = true)\n\
                 plot(color.r(chart.bg_color))\n";
    let instances = [
        PineInstance::new(1, None, "Plain", PLAIN),
        PineInstance::new(2, None, "Reads", reads),
    ];
    let mut runs = ChartRuns::default();
    let mut chart = frame(&bars, &symbol);
    wait(&mut runs, &chart, &instances, 1);
    wait(&mut runs, &chart, &instances, 2);
    let epochs = |runs: &ChartRuns| [1, 2].map(|id| runs.runs[&id].epoch);
    let [plain, reading] = epochs(&runs);

    chart.theme.background = 0x2e34_40ff;
    let ctx = egui::Context::default();
    runs.update(&ctx, &chart, &instances);
    let [plain_now, reading_now] = epochs(&runs);
    assert_eq!(plain_now, plain, "a script that never asks is left alone");
    assert_ne!(reading_now, reading);
    wait_until("the new background never reached the script", || {
        runs.update(&ctx, &chart, &instances);
        runs.styled_for_tests(2)
            .and_then(|output| output.plots.first())
            .is_some_and(|plot| plot.values.contains(&Some(46.0)))
    });
}

#[test]
fn a_run_is_busy_only_once_it_is_slow() {
    let start = Instant::now();
    assert!(!is_slow(None, start + SHOWN_AFTER * 10));
    assert!(!is_slow(Some(start), start));
    assert!(!is_slow(
        Some(start),
        start + SHOWN_AFTER - Duration::from_millis(1)
    ));
    assert!(is_slow(Some(start), start + SHOWN_AFTER));
}

#[test]
fn pine_revision_changes_for_intrabar_values_viewports_and_close_transition() {
    let first = candle(10.0, 11.0);
    let mut updated = first.clone();
    updated.close = 12.0;
    let base = RunRevision::of(std::slice::from_ref(&first), Some((0, 0)), 0);
    assert_ne!(base, RunRevision::of(&[updated], Some((0, 0)), 0));
    assert_ne!(base, RunRevision::of(std::slice::from_ref(&first), None, 0));
    assert_ne!(base, RunRevision::of(&[first], Some((0, 0)), 60_000));
}

#[test]
fn the_same_bars_are_what_equal_fingerprints_say() {
    let bars = hourly(50);
    assert!(same_bars(&bars, &bars.clone()));
    let mut inner = bars.clone();
    inner[10].volume = 11.0;
    assert!(!same_bars(&bars, &inner));
    assert_ne!(candles_fingerprint(&bars), candles_fingerprint(&inner));
    assert!(!same_bars(&bars, &bars[1..]));
    // Bits, not numbers: a negative zero is another bar, as it is another fingerprint.
    let mut zero = bars.clone();
    zero[0].volume = 0.0;
    let mut negative = bars.clone();
    negative[0].volume = -0.0;
    assert!(!same_bars(&zero, &negative));
    let mut nan = bars.clone();
    nan[0].close = f64::NAN;
    assert!(same_bars(&nan, &nan.clone()));
}

#[test]
fn the_bars_are_copied_and_hashed_again_only_when_they_change() {
    let mut runs = ChartRuns::default();
    let bars = hourly(20);
    let first_revision = BarsRevision {
        revision: 1,
        full: 1,
    };
    let first = Arc::clone(&runs.handed_bars(&bars, first_revision).full);
    let again = Arc::clone(&runs.handed_bars(&bars.clone(), first_revision).full);
    assert!(
        Arc::ptr_eq(&first, &again),
        "the same bars are handed again"
    );
    assert!(runs.handed.as_ref().unwrap().tail.is_none());

    // A forming-bar tick: its newest bar is kept, the full snapshot is shared unchanged.
    let mut ticked = bars.clone();
    ticked.last_mut().expect("a bar").close += 1.0;
    let tailed = runs.handed_bars(
        &ticked,
        BarsRevision {
            revision: 2,
            full: 1,
        },
    );
    assert!(Arc::ptr_eq(&first, &tailed.full), "a tail copies no bars");
    assert_eq!(tailed.tail.as_ref(), ticked.last());
    let token_after_tail = tailed.token;

    // A numbered tick whose displayed bars did not change only remembers the revision.
    let synced = runs.handed_bars(
        &ticked,
        BarsRevision {
            revision: 3,
            full: 1,
        },
    );
    assert_eq!(
        synced.token, token_after_tail,
        "same bars keep the same token"
    );
    assert_eq!(synced.input_revision, 3);
    assert_eq!(synced.tail.as_ref(), ticked.last());

    // A change anywhere else is a full change: copied and fingerprinted again.
    let mut inner = bars.clone();
    inner[3].high += 1.0;
    let handed = runs.handed_bars(
        &inner,
        BarsRevision {
            revision: 4,
            full: 4,
        },
    );
    assert!(!Arc::ptr_eq(&first, &handed.full));
    assert!(handed.tail.is_none());
    assert_eq!(handed.fingerprint, candles_fingerprint(&inner));
}

#[test]
fn a_run_restarts_when_any_bar_changes_and_never_for_the_same_bars() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let bars = hourly(30);
    wait(&mut runs, &frame(&bars, &symbol), &instances, 1);
    let requested = runs.generation_for_tests(1).unwrap();
    runs.update(&ctx, &frame(&bars.clone(), &symbol), &instances);
    assert_eq!(runs.generation_for_tests(1), Some(requested));
    // A change behind the newest bar is a change of data too, with its revision.
    let mut inner = bars.clone();
    inner[5].close += 0.5;
    let revised = frame_revised(
        &inner,
        &symbol,
        BarsRevision {
            revision: 1,
            full: 1,
        },
    );
    runs.update(&ctx, &revised, &instances);
    assert_eq!(runs.generation_for_tests(1), Some(requested + 1));
}

#[test]
fn stopping_all_runs_drops_their_outputs_and_the_handed_bars() {
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let bars = hourly(30);
    let chart = frame(&bars, &symbol);
    wait_for_plots(&mut runs, &chart, &instances);
    assert!(runs.status(1).is_some() && runs.handed.is_some());

    runs.stop_all();
    assert!(runs.status(1).is_none());
    assert!(
        runs.handed.is_none(),
        "the next run gets a fresh full snapshot"
    );
    assert!(
        runs.last_outputs(&instances, &chart.series, &bars)
            .is_empty()
    );

    wait_for_plots(&mut runs, &chart, &instances);
    assert!(runs.status(1).is_some());
}

#[test]
fn a_chart_with_no_visible_script_keeps_no_runs_and_no_bars() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let mut instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let bars = hourly(10);
    runs.update(&ctx, &frame(&bars, &symbol), &instances);
    assert!(runs.handed.is_some() && runs.generation_for_tests(1).is_some());
    instances[0].visible = false;
    assert!(
        runs.update(&ctx, &frame(&bars, &symbol), &instances)
            .is_empty()
    );
    assert!(runs.handed.is_none() && runs.generation_for_tests(1).is_none());
    assert!(!runs.busy(1, Instant::now()));
}

#[test]
fn a_restart_is_a_new_epoch_and_keeps_the_last_valid_output_up() {
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let bars = hourly(30);
    let mut instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    wait(&mut runs, &frame(&bars, &symbol), &instances, 1);
    let epoch = runs.logs(1).unwrap().epoch;
    assert!(runs.has_valid_output(1));
    instances[0].source =
        "//@version=6\nindicator(\"Broken\", overlay = true)\nplot(close / na_function())\n".into();
    let ctx = egui::Context::default();
    let shown = runs.update(&ctx, &frame(&bars, &symbol), &instances);
    assert_eq!(
        shown.len(),
        1,
        "the old output stays while the new run goes"
    );
    assert!(runs.logs(1).unwrap().epoch > epoch);
}

#[test]
fn output_of_another_timeframe_is_never_shown_over_the_new_bars() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let hours = hourly(30);
    let drawn = wait_for_plots(
        &mut runs,
        &frame_in(&hours, &symbol, Timeframe::HOUR_1),
        &instances,
    );
    assert_eq!(drawn.bar_count, 30);
    assert!(runs.has_valid_output(1));

    // The next frame is the new timeframe's first: what the hourly run drew is not of these bars.
    let days = hourly(8);
    let in_days = frame_in(&days, &symbol, Timeframe::DAY_1);
    let shown = runs.update(&ctx, &in_days, &instances);
    assert_eq!(shown.len(), 1, "the script keeps its place on the chart");
    assert!(shown[0].0.plots.is_empty() && shown[0].0.bar_count == 0);
    assert!(shown[0].0.overlay, "and where it draws");
    assert!(!runs.has_valid_output(1));
    assert!(
        runs.status(1).is_none() && runs.output(1).is_none(),
        "what stands in for the output is not a result"
    );
    assert_eq!(
        runs.style_rows(&instances[0]).map(|rows| rows.len()),
        Some(1),
        "what the script lets one restyle does not depend on the bars"
    );

    let redrawn = wait_for_plots(&mut runs, &in_days, &instances);
    assert_eq!(redrawn.bar_count, 8);
    assert_eq!(
        runs.status(1).map(|status| status.output.bar_count),
        Some(8)
    );
}

#[test]
fn a_status_is_only_given_for_the_script_inputs_and_bars_it_was_computed_from() {
    let symbol = symbol();
    let bars = hourly(30);
    let mut runs = ChartRuns::default();
    let instance = PineInstance::new(1, None, "Plain", PLAIN);
    let hours = frame_in(&bars, &symbol, Timeframe::HOUR_1);
    wait_for_plots(&mut runs, &hours, std::slice::from_ref(&instance));
    assert!(runs.status_of(&instance, &hours.series).is_some());

    // The chart or the instance changed and no frame has drawn it since.
    let days = frame_in(&bars, &symbol, Timeframe::DAY_1);
    assert!(runs.status_of(&instance, &days.series).is_none());
    let edited = PineInstance::new(1, None, "Plain", &format!("{PLAIN}\n"));
    assert!(runs.status_of(&edited, &hours.series).is_none());
    let mut reconfigured = instance.clone();
    reconfigured
        .inputs
        .insert("len".into(), StoredInput::Int(2));
    assert!(runs.status_of(&reconfigured, &hours.series).is_none());
}

#[test]
fn output_of_another_market_or_chart_type_is_never_shown_either() {
    let ctx = egui::Context::default();
    let bars = hourly(30);
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let first = symbol();
    wait_for_plots(
        &mut runs,
        &frame_in(&bars, &first, Timeframe::HOUR_1),
        &instances,
    );
    let other_market = SymbolInfo {
        ticker_id: "OKX:TEST".into(),
        ..symbol()
    };
    let shown = runs.update(
        &ctx,
        &frame_in(&bars, &other_market, Timeframe::HOUR_1),
        &instances,
    );
    assert!(shown[0].0.plots.is_empty());

    wait_for_plots(
        &mut runs,
        &frame_in(&bars, &other_market, Timeframe::HOUR_1),
        &instances,
    );
    let heikin_ashi = SymbolInfo {
        chart: crate::model::ChartKind::HeikinAshi,
        ..other_market
    };
    let shown = runs.update(
        &ctx,
        &frame_in(&bars, &heikin_ashi, Timeframe::HOUR_1),
        &instances,
    );
    assert!(shown[0].0.plots.is_empty());
}

#[test]
fn the_same_series_keeps_its_output_through_new_bars() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let bars = hourly(30);
    wait_for_plots(
        &mut runs,
        &frame_in(&bars, &symbol, Timeframe::HOUR_1),
        &instances,
    );
    // A live tick or an older page changes the bars, not what they are: no flash.
    let more = hourly(31);
    let shown = runs.update(
        &ctx,
        &frame_in(&more, &symbol, Timeframe::HOUR_1),
        &instances,
    );
    assert_eq!(shown[0].0.bar_count, 31);
    assert_eq!(
        plotted(&shown[0].0),
        (0..30).collect::<Vec<_>>(),
        "the new bar has nothing on it until the script runs"
    );
    assert!(runs.has_valid_output(1));
}

#[test]
fn the_pane_stays_through_switches_no_run_has_answered_yet() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let bars = hourly(30);
    wait_for_plots(
        &mut runs,
        &frame_in(&bars, &symbol, Timeframe::HOUR_1),
        &instances,
    );
    // Both switches land before the worker of the first could have been polled again.
    for timeframe in [Timeframe::HOUR_4, Timeframe::DAY_1] {
        let shown = runs.update(&ctx, &frame_in(&bars, &symbol, timeframe), &instances);
        assert_eq!(shown.len(), 1, "the script keeps its place on the chart");
        assert!(shown[0].0.plots.is_empty() && shown[0].0.overlay);
    }
}

#[test]
fn output_of_another_construction_is_never_shown_either() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let bars = hourly(30);
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let broken_into = |lines| {
        let mut chart = frame_in(&bars, &symbol, Timeframe::HOUR_1);
        chart.series.construction = Some(Construction::LineBreak { lines });
        chart
    };
    wait_for_plots(&mut runs, &broken_into(3), &instances);
    let shown = runs.update(&ctx, &broken_into(5), &instances);
    assert!(shown[0].0.plots.is_empty());
}

#[test]
fn stored_output_is_only_handed_out_for_the_series_it_was_drawn_on() {
    let symbol = symbol();
    let bars = hourly(30);
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let hours = frame_in(&bars, &symbol, Timeframe::HOUR_1);
    wait_for_plots(&mut runs, &hours, &instances);
    assert!(
        !runs.last_outputs(&instances, &hours.series, &bars)[0]
            .0
            .plots
            .is_empty()
    );

    // A snapshot of a chart that changed timeframe and was not drawn since.
    let days = frame_in(&bars, &symbol, Timeframe::DAY_1);
    let stored = runs.last_outputs(&instances, &days.series, &bars);
    assert_eq!(stored.len(), 1);
    assert!(stored[0].0.plots.is_empty() && stored[0].0.overlay);
}

/// Fails on the sixth bar, after drawing a label on the third.
const HALTS: &str = "//@version=6\nindicator(\"Halts\", overlay = true)\n\
    if bar_index == 2\n    label.new(bar_index, high, \"here\")\n\
    if bar_index == 5\n    runtime.error(\"stop\")\n\
    plot(close)\n";

/// What the chart draws of the instance, once its run has answered.
fn drawn_after_run(
    runs: &mut ChartRuns,
    chart: &ChartFrame<'_>,
    instances: &[PineInstance],
) -> Arc<VisualOutput> {
    wait(runs, chart, instances, 1);
    runs.update(&egui::Context::default(), chart, instances)
        .pop()
        .expect("the script keeps its place on the chart")
        .0
}

/// The chart bars a plot has a value on.
fn plotted(output: &VisualOutput) -> Vec<usize> {
    output.plots[0]
        .values
        .iter()
        .enumerate()
        .filter_map(|(bar, value)| value.map(|_| bar))
        .collect()
}

#[test]
fn what_a_stopped_run_drew_stays_on_the_bars_it_ran_over() {
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Halts", HALTS)];
    let bars = hourly(30);
    let chart = frame_in(&bars, &symbol, Timeframe::HOUR_1);
    let drawn = drawn_after_run(&mut runs, &chart, &instances);

    assert_eq!(runs.status(1).unwrap().output.bar_count, 5, "five bars ran");
    assert_eq!(drawn.bar_count, 30, "laid on all the chart's bars");
    assert_eq!(plotted(&drawn), [0, 1, 2, 3, 4]);
    assert_eq!(drawn.labels[0].x, 2);
    assert_eq!(
        runs.last_outputs(&instances, &chart.series, &bars)[0].0,
        drawn,
        "and so in a snapshot"
    );
}

#[test]
fn output_follows_its_bars_while_the_next_run_is_pending() {
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let bars = hourly(40);
    let recent = &bars[10..39];
    wait_for_plots(
        &mut runs,
        &frame_in(recent, &symbol, Timeframe::HOUR_1),
        &instances,
    );
    // Older history is paged in and a new bar opens before the script has run again. The run's
    // output is still the 29 bars it saw, now in the middle of the chart's.
    let stored = runs.last_outputs(
        &instances,
        &frame_in(&bars, &symbol, Timeframe::HOUR_1).series,
        &bars,
    );
    assert_eq!(stored[0].0.bar_count, 40);
    assert_eq!(plotted(&stored[0].0), (10..39).collect::<Vec<_>>());

    // The oldest bars leave the chart: what was drawn on them goes with them.
    let trimmed = runs.last_outputs(
        &instances,
        &frame_in(&bars[20..], &symbol, Timeframe::HOUR_1).series,
        &bars[20..],
    );
    assert_eq!(plotted(&trimmed[0].0), (0..19).collect::<Vec<_>>());
}

#[test]
fn output_stays_on_its_candles_when_others_appear_among_them() {
    let symbol = symbol();
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let bars = hourly(20);
    let gapped: Vec<Kline> = bars[..8].iter().chain(&bars[12..]).cloned().collect();
    let chart = frame_in(&gapped, &symbol, Timeframe::HOUR_1);
    wait_for_plots(&mut runs, &chart, &instances);

    // The gap is filled before the script has run again.
    let filled = runs.last_outputs(&instances, &chart.series, &bars);
    let expected: Vec<usize> = (0..8).chain(12..20).collect();
    assert_eq!(plotted(&filled[0].0), expected);

    // Every candle replaced by others: nothing of the output is of these.
    let other: Vec<Kline> = bars
        .iter()
        .map(|bar| Kline {
            open_time: bar.open_time + 1,
            ..bar.clone()
        })
        .collect();
    let replaced = runs.last_outputs(&instances, &chart.series, &other);
    assert!(replaced[0].0.plots.is_empty());
}

#[test]
fn a_run_releases_its_series_when_its_script_or_chart_goes() {
    let cache = SeriesCache::default();
    let ctx = egui::Context::default();
    let bars = hourly(20);
    let chart = frame(&bars, &symbol());
    let instances = [PineInstance::new(1, None, "Plain", PLAIN)];
    let mut runs = ChartRuns::default();
    let seed = |runs: &ChartRuns| {
        let held = runs.held_series_for_tests(1).expect("a run");
        cache.seed(&held, "OKX:ETH-USDT");
    };

    runs.update(&ctx, &chart, &instances);
    seed(&runs);
    assert_eq!(cache.live(), 1);
    runs.remove(1);
    // A worker still busy keeps the series until it is done.
    wait_until("the removed script kept its series", || cache.live() == 0);

    runs.update(&ctx, &chart, &instances);
    seed(&runs);
    drop(runs);
    wait_until("the removed chart kept its series", || cache.live() == 0);
}

#[test]
fn a_restarted_run_keeps_the_series_until_it_has_run() {
    let cache = SeriesCache::default();
    let ctx = egui::Context::default();
    let bars = hourly(20);
    let instances = [PineInstance::new(1, None, "Plain", PLAIN)];
    let mut runs = ChartRuns::default();
    runs.update(&ctx, &frame(&bars, &symbol()), &instances);
    cache.seed(
        &runs.held_series_for_tests(1).expect("a run"),
        "OKX:ETH-USDT",
    );

    // Another timeframe: a new run, which this script asks nothing for. Started without bars
    // to run over, since its worker releases the series as soon as it has run.
    let chart = frame_in(&bars, &symbol(), Timeframe::HOUR_1);
    runs.start(&ctx, &chart, &instances[0]);
    assert_eq!(cache.live(), 1, "not released before the new run has run");
    wait_until("the replaced run's series was never released", || {
        runs.update(&ctx, &chart, &instances);
        cache.live() == 0
    });
}

fn perf_value(snapshot: &[(&'static str, u64)], name: &str) -> u64 {
    snapshot
        .iter()
        .find(|(key, _)| *key == name)
        .map_or(0, |(_, value)| *value)
}

fn median_ns(samples: &mut [u64]) -> u64 {
    samples.sort_unstable();
    samples[samples.len() / 2]
}

fn append_app_counters(
    line: &mut String,
    prefix: &str,
    snapshot: &[(&'static str, u64)],
    keys: &[&str],
) {
    for key in keys {
        line.push_str(&format!(" {prefix}{key}={}", perf_value(snapshot, key)));
    }
}

const PERF_TICK_KEYS: &[&str] = &[
    "handed_revision_hits",
    "handed_tail_calls",
    "handed_tail_bars",
    "handed_copy_calls",
    "handed_copy_bars",
    "run_worker_requests",
    "run_tail_requests",
    "run_visible_range_requests",
    "run_stale_results",
    "run_restyles",
    "constructed_check",
    "ind_revision_hits",
    "ind_tail_updates",
    "ind_tail_values",
    "publish_same_revision",
    "worker_requests",
    "worker_pending_replaced",
    "worker_compile.ns",
    "worker_update.ns",
    "worker_results",
    "worker_rebuilds",
];

/// Baseline of the per-frame script pipeline over three series lengths: 100 idle frames with the
/// same bars, then 100 realtime ticks changing the forming bar's close. Prints `PERF tick ...`.
/// Counters are process-global: run with
/// `cargo test --release --lib perf_tick_pipeline -- --ignored --nocapture --test-threads=1`.
#[test]
#[ignore]
fn perf_tick_pipeline() {
    crate::perf::enable_for_tests();
    degenview_pine::perf::enable_for_tests();
    let ctx = egui::Context::default();
    let symbol = symbol();
    let instances = vec![PineInstance::new(1, None, "Plain", PLAIN)];
    let step = 3_600_000i64;
    for n in [500usize, 1_500, 5_000] {
        let mut bars = hourly(n);
        // Put the newest bar around now so it is forming: changing its close is a realtime tick,
        // not a rewrite of history.
        let last_open = crate::clock::now_ms() - step / 2;
        let shift = last_open - (n as i64 - 1) * step;
        for bar in &mut bars {
            bar.open_time += shift;
            bar.close_time += shift;
        }
        let mut runs = ChartRuns::default();
        wait_for_plots(&mut runs, &frame(&bars, &symbol), &instances);

        crate::perf::reset();
        degenview_pine::perf::reset();
        let mut idle_samples = Vec::with_capacity(100);
        for _ in 0..100 {
            let start = Instant::now();
            let shown = runs.update(&ctx, &frame(&bars, &symbol), &instances);
            idle_samples.push(start.elapsed().as_nanos() as u64);
            let _ = std::hint::black_box(shown);
        }
        let idle_app = crate::perf::snapshot();
        let idle_pine = degenview_pine::perf::snapshot();

        crate::perf::reset();
        degenview_pine::perf::reset();
        let mut tick_samples = Vec::with_capacity(100);
        let mut revision = 0u64;
        let tick_revision = |revision: u64| BarsRevision { revision, full: 0 };
        for _ in 0..100 {
            let last = bars.last_mut().expect("bar");
            last.close += 0.01;
            last.high = last.high.max(last.open.max(last.close));
            last.low = last.low.min(last.open.min(last.close));
            revision += 1;
            let chart = frame_revised(&bars, &symbol, tick_revision(revision));
            let start = Instant::now();
            let shown = runs.update(&ctx, &chart, &instances);
            tick_samples.push(start.elapsed().as_nanos() as u64);
            let _ = std::hint::black_box(shown);
        }
        let tick_app = crate::perf::snapshot();
        let final_close = bars.last().expect("bar").close;
        let latest = frame_revised(&bars, &symbol, tick_revision(revision));
        wait_until("the tick pipeline never caught up", || {
            runs.update(&ctx, &latest, &instances);
            runs.status(1)
                .and_then(|status| status.output.plots.first())
                .and_then(|plot| plot.values.last().copied().flatten())
                .is_some_and(|value| value == final_close)
        });
        let tick_pine = degenview_pine::perf::snapshot();

        let mut line = format!(
            "PERF tick n={n} idle_us_med={:.2} tick_us_med={:.2}",
            median_ns(&mut idle_samples) as f64 / 1_000.0,
            median_ns(&mut tick_samples) as f64 / 1_000.0
        );
        append_app_counters(&mut line, "idle_", &idle_app, PERF_TICK_KEYS);
        append_app_counters(&mut line, "", &tick_app, PERF_TICK_KEYS);
        for (key, value) in &idle_pine {
            line.push_str(&format!(" idle_{key}={value}"));
        }
        for (key, value) in &tick_pine {
            line.push_str(&format!(" {key}={value}"));
        }
        println!("{line}");
    }
}

/// Baseline of a script reading `chart.left_visible_bar_time` while the viewport pans one bar at a
/// time: the pan is debounced, so 60 frames send no request until the hand pauses, then one
/// request and one rebuild carry the latest range. Prints `PERF pan ...`. Counters are
/// process-global: run with
/// `cargo test --release --lib perf_visible_range_pan -- --ignored --nocapture --test-threads=1`.
#[test]
#[ignore]
fn perf_visible_range_pan() {
    let _guard = crate::store::scripts::registry::test_lock();
    crate::perf::enable_for_tests();
    degenview_pine::perf::enable_for_tests();
    let ctx = egui::Context::default();
    let symbol = symbol();
    let bars = hourly(200);
    let mut runs = ChartRuns::default();
    let script =
        "//@version=6\nindicator(\"Range\", overlay = true)\nplot(chart.left_visible_bar_time)\n";
    let instances = vec![PineInstance::new(1, None, "Range", script)];
    let start = Instant::now();
    runs.set_test_now(Some(start));

    // Warm up the first run (it compiles and replays the history once), so the measurement below
    // is only the pan.
    let mut chart = frame(&bars, &symbol);
    chart.visible_range = Some((0, 50 * 3_600_000));
    wait_until("the range script never answered its warm-up", || {
        runs.update(&ctx, &chart, &instances);
        runs.status(1)
            .and_then(|status| status.output.plots.first())
            .and_then(|plot| plot.values.last().copied().flatten())
            .is_some_and(|value| value == 0.0)
    });

    crate::perf::reset();
    degenview_pine::perf::reset();
    let frames = 60i64;
    let mut latest_from = 0i64;
    for index in 0..frames {
        let from = index * 3_600_000;
        let to = from + 50 * 3_600_000;
        latest_from = from;
        let mut chart = frame(&bars, &symbol);
        chart.visible_range = Some((from, to));
        runs.update(&ctx, &chart, &instances);
    }
    let during_app = crate::perf::snapshot();
    let during_pine = degenview_pine::perf::snapshot();
    let requests_during = perf_value(&during_app, "run_worker_requests");
    let rebuilds_during = perf_value(&during_pine, "exec_rebuild_calls");

    // The hand stops: once the debounce has passed, the newest range is requested once.
    let paused_at = start + VISIBLE_RANGE_DEBOUNCE + Duration::from_millis(1);
    runs.set_test_now(Some(paused_at));
    let from = latest_from;
    let to = from + 50 * 3_600_000;
    let mut chart = frame(&bars, &symbol);
    chart.visible_range = Some((from, to));
    runs.update(&ctx, &chart, &instances);
    let mut latest_matches = false;
    wait_until("the debounced range script never answered", || {
        runs.update(&ctx, &chart, &instances);
        if runs
            .status(1)
            .and_then(|status| status.output.plots.first())
            .and_then(|plot| plot.values.last().copied().flatten())
            .is_some_and(|value| value == from as f64)
        {
            latest_matches = true;
        }
        latest_matches
    });
    let app = crate::perf::snapshot();
    let pine = degenview_pine::perf::snapshot();
    let requests_after = perf_value(&app, "run_worker_requests").saturating_sub(requests_during);
    let rebuilds_after = perf_value(&pine, "exec_rebuild_calls").saturating_sub(rebuilds_during);
    assert_eq!(requests_during, 0, "a pan alone waits for the debounce");
    assert_eq!(rebuilds_during, 0, "no rebuild during a pan alone");
    assert_eq!(requests_after, 1, "a pause sends one request");
    assert_eq!(rebuilds_after, 1, "and rebuilds once");
    assert!(latest_matches, "the answer carries the latest range");
    let mut line = format!(
        "PERF pan frames={frames} requests_during_pan={requests_during} rebuilds_during_pan={rebuilds_during} requests_after_debounce={requests_after} rebuilds_after_debounce={rebuilds_after} requests={} rebuilds={} stale={} latest_matches={latest_matches}",
        perf_value(&app, "run_worker_requests"),
        perf_value(&pine, "exec_rebuild_calls"),
        perf_value(&app, "run_stale_results"),
    );
    for (key, value) in &app {
        line.push_str(&format!(" app_{key}={value}"));
    }
    for (key, value) in &pine {
        line.push_str(&format!(" {key}={value}"));
    }
    println!("{line}");
}

fn range_frame<'a>(bars: &'a [Kline], symbol: &SymbolInfo, from: i64, to: i64) -> ChartFrame<'a> {
    let mut chart = frame(bars, symbol);
    chart.visible_range = Some((from, to));
    chart
}

fn range_value(runs: &ChartRuns, id: u64) -> Option<f64> {
    runs.status(id)
        .and_then(|status| status.output.plots.first())
        .and_then(|plot| plot.values.last().copied().flatten())
}

const RANGE_SCRIPT: &str =
    "//@version=6\nindicator(\"Range\", overlay = true)\nplot(chart.left_visible_bar_time)\n";

#[test]
fn a_visible_range_pan_is_debounced_and_coalesced() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let bars = hourly(200);
    let instances = vec![PineInstance::new(1, None, "Range", RANGE_SCRIPT)];
    let mut runs = ChartRuns::default();
    let start = Instant::now();
    runs.set_test_now(Some(start));
    let first = range_frame(&bars, &symbol, 0, 50 * 3_600_000);
    wait_until("the range script never answered", || {
        runs.update(&ctx, &first, &instances);
        range_value(&runs, 1) == Some(0.0)
    });
    let requested = runs.generation_for_tests(1).unwrap();

    // Continuous panning: many range changes, no request yet.
    for step in 1..=10i64 {
        let chart = range_frame(&bars, &symbol, step * 3_600_000, (step + 50) * 3_600_000);
        runs.update(&ctx, &chart, &instances);
        assert_eq!(runs.generation_for_tests(1), Some(requested));
    }
    // Half a debounce after the last change is still too early.
    runs.set_test_now(Some(start + VISIBLE_RANGE_DEBOUNCE / 2));
    let latest = range_frame(&bars, &symbol, 10 * 3_600_000, 60 * 3_600_000);
    runs.update(&ctx, &latest, &instances);
    assert_eq!(runs.generation_for_tests(1), Some(requested));
    // Once the pause reaches the debounce, one request carries the latest range.
    runs.set_test_now(Some(start + VISIBLE_RANGE_DEBOUNCE));
    runs.update(&ctx, &latest, &instances);
    assert_eq!(runs.generation_for_tests(1), Some(requested + 1));
    wait_until("the debounced range never ran", || {
        runs.update(&ctx, &latest, &instances);
        range_value(&runs, 1) == Some((10 * 3_600_000) as f64)
    });
}

#[test]
fn a_data_change_is_not_delayed_by_a_pending_pan() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let bars = hourly(200);
    let instances = vec![PineInstance::new(1, None, "Range", RANGE_SCRIPT)];
    let mut runs = ChartRuns::default();
    let start = Instant::now();
    runs.set_test_now(Some(start));
    let first = range_frame(&bars, &symbol, 0, 50 * 3_600_000);
    wait_until("the range script never answered", || {
        runs.update(&ctx, &first, &instances);
        range_value(&runs, 1) == Some(0.0)
    });
    let requested = runs.generation_for_tests(1).unwrap();
    // A pan starts the wait...
    runs.update(
        &ctx,
        &range_frame(&bars, &symbol, 3_600_000, 51 * 3_600_000),
        &instances,
    );
    assert_eq!(runs.generation_for_tests(1), Some(requested));
    // ...but a new bar/tick runs at once, with no debounce wait.
    let mut ticked = bars.clone();
    ticked.last_mut().expect("a bar").close += 1.0;
    let revised = BarsRevision {
        revision: 1,
        full: 1,
    };
    let mut chart = frame_revised(&ticked, &symbol, revised);
    chart.visible_range = Some((3_600_000, 51 * 3_600_000));
    runs.update(&ctx, &chart, &instances);
    assert_eq!(runs.generation_for_tests(1), Some(requested + 1));
}

const CHART_LIBRARY_SCRIPT: &str = "//@version=6\nindicator(\"LibUse\", overlay = true)\nimport user/ChartCacheLib/1 as lib\nplot(lib.value())\n";

fn chart_library(value: &str) -> crate::model::pine::script::LocalScript {
    use crate::model::pine::script::ScriptType;
    crate::model::pine::script::LocalScript {
        id: "chart-cache-lib".into(),
        name: "ChartCacheLib".into(),
        script_type: ScriptType::Library,
        source: format!(
            "//@version=6\nlibrary(\"ChartCacheLib\")\nexport value() =>\n    {value}\n"
        ),
        latest_revision_id: None,
        created_at_ms: 0,
        modified_at_ms: 0,
        is_favorite: false,
        compile_record: None,
    }
}

#[test]
fn a_library_change_restarts_a_running_chart_script() {
    let _restore = crate::store::scripts::registry::CatalogRestore::new();
    crate::store::scripts::registry::LibraryRegistry::publish(&[chart_library("1")]);
    let ctx = egui::Context::default();
    let symbol = symbol();
    let bars = hourly(30);
    let instances = vec![PineInstance::new(1, None, "LibUse", CHART_LIBRARY_SCRIPT)];
    let mut runs = ChartRuns::default();
    let chart = frame(&bars, &symbol);
    wait_until("the library script never answered", || {
        runs.update(&ctx, &chart, &instances);
        range_value(&runs, 1) == Some(1.0)
    });
    let epoch = runs.logs(1).unwrap().epoch;

    crate::store::scripts::registry::LibraryRegistry::publish(&[chart_library("2")]);
    wait_until("the script did not rerun for the new library", || {
        runs.update(&ctx, &chart, &instances);
        range_value(&runs, 1) == Some(2.0)
    });
    assert!(runs.logs(1).unwrap().epoch > epoch, "a new run epoch");
}

#[test]
fn a_saved_library_runs_its_importers_again() {
    let _restore = crate::store::scripts::registry::CatalogRestore::new();
    let bars = hourly(5);
    let symbol = symbol();
    let publish = |value: u32| {
        LibraryRegistry::publish(&[LocalScript {
            id: "chart-run-lib".into(),
            name: "ChartRunLib".into(),
            script_type: ScriptType::Library,
            source: format!(
                "//@version=6\nlibrary(\"ChartRunLib\")\nexport value() =>\n    {value}\n"
            ),
            latest_revision_id: None,
            created_at_ms: 0,
            modified_at_ms: 0,
            is_favorite: false,
            compile_record: None,
        }]);
    };
    publish(1);
    let importer = "//@version=6\nindicator(\"Imports\")\n\
                    import me/ChartRunLib/1 as lib\nplot(lib.value())\n";
    let instances = [PineInstance::new(1, None, "Imports", importer)];
    let mut runs = ChartRuns::default();
    let chart = frame(&bars, &symbol);
    wait(&mut runs, &chart, &instances, 1);
    let epoch = runs.runs[&1].epoch;

    publish(2);
    runs.update(&egui::Context::default(), &chart, &instances);
    assert!(runs.runs[&1].epoch > epoch);
}

const STYLE_SOURCE: &str = "//@version=6\nindicator(\"Styled\", overlay = true)\n\
    len = input.int(1, \"Len\")\n\
    if len == 20\n    runtime.error(\"stop\")\n\
    plot(close, title = \"OldClose\")\nplot(open, title = \"OldOpen\")\n";
const STYLE_RUNTIME_FAILURE: &str = "//@version=6\nindicator(\"RuntimeFailure\", overlay = true)\n\
    if bar_index == 2\n    runtime.error(\"stop\")\nplot(low, title = \"NewLow\")\n";
const STYLE_COMPILE_FAILURE: &str = "//@version=6\nindicator(\"CompileFailure\", overlay = true)\n\
    plot(no_such_function(), title = \"Broken\")\n";

#[test]
fn a_failed_restart_keeps_the_last_valid_output_without_its_style_rows_or_a_cache_capture() {
    let ctx = egui::Context::default();
    let symbol = symbol();
    let bars = hourly(30);
    let chart = frame(&bars, &symbol);
    let mut runs = ChartRuns::default();
    let mut instances = vec![PineInstance::new(1, None, "Styled", STYLE_SOURCE)];
    wait_for_plots(&mut runs, &chart, &instances);
    let captured = runs.take_cache_captures(&chart.series);
    assert_eq!(captured.len(), 1);
    assert_eq!(captured[0].source.as_ref(), STYLE_SOURCE);
    assert_eq!(
        runs.style_rows(&instances[0]).map(|rows| rows.len()),
        Some(2)
    );

    // New inputs whose run stops at runtime keep the old valid output up, but neither its rows
    // nor a cache capture belong to the new inputs.
    let epoch = runs.logs(1).unwrap().epoch;
    instances[0]
        .inputs
        .insert("len".into(), StoredInput::Int(20));
    wait_until("the changed inputs never failed", || {
        runs.update(&ctx, &chart, &instances);
        runs.logs(1).is_some_and(|logs| logs.epoch > epoch) && runs.error(1).is_some()
    });
    let status = runs.status(1).expect("a status");
    assert!(status.error.is_some());
    assert_eq!(
        status.output.bar_count, 30,
        "the last valid output stays up"
    );
    assert_eq!(status.output.plots.len(), 2);
    assert!(
        runs.style_rows(&instances[0]).is_none(),
        "the old output's rows are not offered for the new inputs"
    );
    assert!(
        runs.take_cache_captures(&chart.series).is_empty(),
        "the old valid output is not captured under the new inputs"
    );

    // Another source that fails at runtime leaves the old output up too, without its rows.
    let epoch = runs.logs(1).unwrap().epoch;
    instances[0].source = STYLE_RUNTIME_FAILURE.into();
    wait_until("the runtime-failing source never failed", || {
        runs.update(&ctx, &chart, &instances);
        runs.logs(1).is_some_and(|logs| logs.epoch > epoch) && runs.error(1).is_some()
    });
    let status = runs.status(1).expect("a status");
    assert!(status.error.is_some());
    assert_eq!(status.output.bar_count, 30);
    assert_eq!(status.output.plots.len(), 2);
    assert!(runs.style_rows(&instances[0]).is_none());
    assert!(runs.take_cache_captures(&chart.series).is_empty());

    // A source that does not compile keeps the last valid output up, yet declares none of the
    // broken script's own and captures nothing under its source.
    let epoch = runs.logs(1).unwrap().epoch;
    instances[0].source = STYLE_COMPILE_FAILURE.into();
    wait_until("the broken source never failed", || {
        runs.update(&ctx, &chart, &instances);
        runs.logs(1).is_some_and(|logs| logs.epoch > epoch) && runs.error(1).is_some()
    });
    let status = runs.status(1).expect("a status");
    assert!(status.error.is_some());
    assert_eq!(status.output.bar_count, 30);
    assert_eq!(status.output.plots.len(), 2);
    assert!(runs.style_rows(&instances[0]).is_none());
    assert!(runs.take_cache_captures(&chart.series).is_empty());
}

const CHART_LIBRARY_STYLED_SCRIPT: &str = "//@version=6\nindicator(\"LibStyled\", overlay = true)\n\
    import user/ChartCacheLib/1 as lib\n\
    plot(lib.value(), title = \"LibValue\")\nplot(close, title = \"LibClose\")\n";

fn chart_broken_library() -> crate::model::pine::script::LocalScript {
    use crate::model::pine::script::ScriptType;
    crate::model::pine::script::LocalScript {
        id: "chart-cache-lib".into(),
        name: "ChartCacheLib".into(),
        script_type: ScriptType::Library,
        source: "//@version=6\nlibrary(\"ChartCacheLib\")\nexport value() =>\n    no_such_library_call()\n"
            .into(),
        latest_revision_id: None,
        created_at_ms: 0,
        modified_at_ms: 0,
        is_favorite: false,
        compile_record: None,
    }
}

#[test]
fn a_failed_library_restart_keeps_the_last_valid_output_without_its_style_rows_or_a_capture() {
    let _restore = crate::store::scripts::registry::CatalogRestore::new();
    crate::store::scripts::registry::LibraryRegistry::publish(&[chart_library("1")]);
    let ctx = egui::Context::default();
    let symbol = symbol();
    let bars = hourly(30);
    let chart = frame(&bars, &symbol);
    let mut runs = ChartRuns::default();
    let instances = vec![PineInstance::new(
        1,
        None,
        "LibStyled",
        CHART_LIBRARY_STYLED_SCRIPT,
    )];
    wait_for_plots(&mut runs, &chart, &instances);
    let captured = runs.take_cache_captures(&chart.series);
    assert_eq!(captured.len(), 1);
    assert_eq!(
        runs.style_rows(&instances[0]).map(|rows| rows.len()),
        Some(2)
    );

    let epoch = runs.logs(1).unwrap().epoch;
    crate::store::scripts::registry::LibraryRegistry::publish(&[chart_broken_library()]);
    wait_until("the broken library never failed", || {
        runs.update(&ctx, &chart, &instances);
        runs.logs(1).is_some_and(|logs| logs.epoch > epoch) && runs.error(1).is_some()
    });
    let status = runs.status(1).expect("a status");
    assert!(status.error.is_some());
    assert_eq!(status.output.bar_count, 30);
    assert_eq!(status.output.plots.len(), 2);
    assert!(
        runs.style_rows(&instances[0]).is_none(),
        "the old library's rows are not offered for the new library catalog"
    );
    assert!(
        runs.take_cache_captures(&chart.series).is_empty(),
        "the old valid output is not captured under the new library catalog"
    );
}
