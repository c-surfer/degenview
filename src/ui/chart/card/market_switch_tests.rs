//! A chart that keeps its card while its market changes (the Pine Studio's preview): what the
//! card draws for the new market after a price range was placed for the old one, and that what a
//! script drew for the old one is never drawn over it.

use super::canvas_tests::{Harness, SIZE, gather, series};
use super::*;
use crate::model::ChartCanvas;
use crate::service::work_queue::wait_until;

const DAY: i64 = 86_400_000;
/// 2026-01-05T05:00:00Z, a Monday midnight in New York.
const START: i64 = 1_767_589_200_000;

/// Daily stock bars as Alpaca serves them: stamped at midnight New York, closing the instant
/// they open.
fn aapl(count: usize) -> Vec<Kline> {
    (0..count)
        .map(|index| {
            let open_time = START + index as i64 * DAY;
            let close = 250.0 + (index as f64 * 0.7).sin() * 8.0 + index as f64 * 0.2;
            Kline {
                open_time,
                close_time: open_time,
                open: close - 1.0,
                high: close + 2.0,
                low: close - 3.0,
                close,
                volume: 1_000_000.0 + index as f64,
            }
        })
        .collect()
}

fn harness(source: DataSource, candles: Vec<Kline>) -> Harness {
    let mut harness = Harness::new(ChartCanvas::default());
    harness.card.set_timeframe(Timeframe::DAY_1);
    harness.source = source;
    harness.candles = candles;
    harness
}

/// The candle wicks that land inside the window.
fn wicks_in_window(harness: &mut Harness) -> usize {
    for _ in 0..6 {
        harness.frame();
    }
    let (shapes, _) = harness.frame();
    // A wick is a filled rectangle about one pixel wide.
    gather(&shapes)
        .rects
        .iter()
        .map(|(rect, _)| rect)
        .filter(|rect| rect.width() <= 2.0 && rect.height() > 0.0)
        .filter(|rect| {
            (0.0..=SIZE.y).contains(&rect.min.y)
                && (0.0..=SIZE.y).contains(&rect.max.y)
                && (0.0..=SIZE.x).contains(&rect.min.x)
                && (0.0..=SIZE.x).contains(&rect.max.x)
        })
        .count()
}

#[test]
fn stock_bars_that_close_as_they_open_are_drawn() {
    let mut h = harness(DataSource::Alpaca, aapl(120));
    assert!(wicks_in_window(&mut h) > 100);
}

#[test]
fn a_price_range_placed_for_another_market_leaves_the_new_one_off_screen_until_reset() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.place_prices_for_test(90_000.0, 100_000.0);
    wicks_in_window(&mut h);

    h.candles = aapl(120);
    h.source = DataSource::Alpaca;
    assert!(
        wicks_in_window(&mut h) < 20,
        "the old range still holds the axis"
    );

    h.card.reset_view();
    assert!(wicks_in_window(&mut h) > 100);
}

#[test]
fn a_market_change_with_auto_off_pins_the_new_markets_own_range() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.place_prices_for_test(90_000.0, 100_000.0);
    wicks_in_window(&mut h);

    h.card.reset_view_for_market();
    h.candles = aapl(120);
    h.source = DataSource::Alpaca;
    h.symbol = "AAPL";
    assert!(!h.card.prices_fit_screen(), "Auto stays off");
    assert_eq!(
        h.card.saved_viewport().price_range,
        None,
        "the old market's range is dropped before the first frame"
    );

    h.frame();
    let pinned = h
        .card
        .saved_viewport()
        .price_range
        .expect("the new market's first frame pins its range");
    assert!(!h.card.prices_fit_screen(), "Auto stays off");
    assert!(pinned.is_valid(false));
    assert!(
        pinned.minimum > 100.0 && pinned.maximum < 400.0,
        "the range is the new market's, not the old {pinned:?}"
    );
    assert!(wicks_in_window(&mut h) > 100, "the new market is on screen");
    assert_eq!(
        h.card.saved_viewport().price_range,
        Some(pinned),
        "the pinned range holds as the chart keeps drawing"
    );
}

#[test]
fn a_market_change_with_auto_off_waits_for_the_new_markets_data_to_pin() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.place_prices_for_test(90_000.0, 100_000.0);
    wicks_in_window(&mut h);

    h.card.reset_view_for_market();
    h.candles = Vec::new();
    h.source = DataSource::Alpaca;
    h.symbol = "AAPL";
    h.frame();
    h.frame();
    assert!(!h.card.prices_fit_screen(), "Auto stays off while waiting");
    assert_eq!(
        h.card.saved_viewport().price_range,
        None,
        "no range is pinned before the new market draws"
    );

    h.candles = aapl(120);
    h.frame();
    let pinned = h
        .card
        .saved_viewport()
        .price_range
        .expect("a frame with the new market pins its range");
    assert!(!h.card.prices_fit_screen());
    assert!(
        pinned.minimum > 100.0 && pinned.maximum < 400.0,
        "the pinned range is the new market's, not the old {pinned:?}"
    );
}

#[test]
fn a_market_change_with_auto_on_still_fits_the_new_market() {
    let mut h = harness(DataSource::Binance, series(120));
    wicks_in_window(&mut h);
    assert!(h.card.prices_fit_screen());

    h.card.reset_view_for_market();
    h.candles = aapl(120);
    h.source = DataSource::Alpaca;
    h.symbol = "AAPL";
    assert!(h.card.prices_fit_screen(), "Auto stays on");
    assert!(wicks_in_window(&mut h) > 100, "the new market is fitted");
    assert!(h.card.prices_fit_screen());
    assert_eq!(h.card.saved_viewport().price_range, None);
}

#[test]
fn a_market_change_with_a_stretched_axis_keeps_the_stretch_off() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.set_y_zoom(0.5);
    wicks_in_window(&mut h);

    h.card.reset_view_for_market();
    h.candles = aapl(120);
    h.source = DataSource::Alpaca;
    h.symbol = "AAPL";
    assert!(!h.card.prices_fit_screen(), "a stretch keeps Auto off");
    assert!(wicks_in_window(&mut h) > 100, "the new market is fitted");
    assert!(!h.card.prices_fit_screen());
    assert_eq!(h.card.y_zoom(), 0.5);
    assert_eq!(
        h.card.saved_viewport().price_range,
        None,
        "the stretch follows the new data without a manual range"
    );
}

#[test]
fn a_pending_market_pin_does_not_take_a_follow_ease_from_the_old_market() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.place_prices_for_test(90_000.0, 100_000.0);
    wicks_in_window(&mut h);
    h.card.reset_view_for_market();

    // A linked chart's zoom arrives before the new market's first frame.
    let before = h.card.horizontal();
    h.card.start_follow_ease(before, &h.candles);
    assert!(
        h.card.wheel_zoom.is_none(),
        "no ease may start from the old market's drawn prices"
    );

    h.candles = aapl(120);
    h.source = DataSource::Alpaca;
    h.symbol = "AAPL";
    h.frame();
    let pinned = h
        .card
        .saved_viewport()
        .price_range
        .expect("the new market's first frame pins its range");
    assert!(!h.card.prices_fit_screen(), "Auto stays off");
    assert!(
        pinned.minimum > 100.0 && pinned.maximum < 400.0,
        "the pinned range is the new market's, not the old {pinned:?}"
    );
}

#[test]
fn a_pending_market_pin_survives_saving_and_restoring_the_viewport() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.place_prices_for_test(90_000.0, 100_000.0);
    wicks_in_window(&mut h);
    h.card.reset_view_for_market();
    let saved = h.card.saved_viewport();
    assert!(saved.pin_prices_on_draw);
    assert_eq!(saved.price_range, None);
    let encoded = serde_json::to_string(&saved).expect("serialize");
    let decoded: crate::model::chart::viewport::SavedViewport =
        serde_json::from_str(&encoded).expect("decode");
    assert!(decoded.pin_prices_on_draw);
    assert_eq!(decoded, saved);

    let mut reopened = harness(DataSource::Binance, series(120));
    reopened.card.restore_viewport(decoded);
    assert!(
        !reopened.card.prices_fit_screen(),
        "Auto stays off after the restore"
    );
    assert_eq!(reopened.card.saved_viewport().price_range, None);
    reopened.candles = aapl(120);
    reopened.source = DataSource::Alpaca;
    reopened.symbol = "AAPL";
    reopened.frame();
    let pinned = reopened
        .card
        .saved_viewport()
        .price_range
        .expect("the first valid frame after restoring pins the range");
    assert!(!reopened.card.prices_fit_screen(), "Auto stays off");
    assert!(
        pinned.minimum > 100.0 && pinned.maximum < 400.0,
        "the pinned range is the new market's, not the old {pinned:?}"
    );
}

#[test]
fn restoring_a_viewport_without_a_pending_pin_turns_auto_back_on() {
    let old: crate::model::chart::viewport::SavedViewport =
        serde_json::from_str(r#"{"right_offset":12.0}"#).expect("old row");
    assert!(!old.pin_prices_on_draw);
    let mut h = harness(DataSource::Binance, series(120));
    h.card.place_prices_for_test(90_000.0, 100_000.0);
    wicks_in_window(&mut h);
    h.card.reset_view_for_market();
    assert!(!h.card.prices_fit_screen());

    h.card.restore_viewport(old);
    assert!(
        h.card.prices_fit_screen(),
        "a saved viewport with no pending pin clears the old wait"
    );
    assert_eq!(h.card.saved_viewport().right_offset, 12.0);
}

#[test]
fn an_explicit_price_reset_cancels_a_pending_market_pin() {
    for reset in [
        ChartCard::reset_price_scale,
        ChartCard::reset_view_for_user,
        ChartCard::toggle_price_autoscale,
    ] {
        let mut h = harness(DataSource::Binance, series(120));
        h.card.place_prices_for_test(90_000.0, 100_000.0);
        wicks_in_window(&mut h);
        h.card.reset_view_for_market();
        assert!(!h.card.prices_fit_screen());
        reset(&mut h.card);
        assert!(
            h.card.prices_fit_screen(),
            "the explicit reset turns Auto on"
        );
        h.candles = aapl(120);
        h.source = DataSource::Alpaca;
        h.symbol = "AAPL";
        h.frame();
        assert!(
            h.card.prices_fit_screen(),
            "the pending pin does not undo the explicit reset"
        );
        assert_eq!(h.card.saved_viewport().price_range, None);
    }
}

/// A script that repaints every candle in fuchsia (`#E040FB`), a colour nothing else on the chart
/// uses.
const REPAINT: &str = "//@version=6\nindicator(\"Repaint\", overlay = true)\n\
    plotcandle(open, high, low, close, color = color.fuchsia, wickcolor = color.fuchsia, \
    bordercolor = color.fuchsia)\n";

fn repainted_candles(harness: &mut Harness) -> usize {
    let (shapes, _) = harness.frame();
    gather(&shapes)
        .rects
        .iter()
        .filter(|(_, fill)| *fill == Color32::from_rgb(0xe0, 0x40, 0xfb))
        .count()
}

/// Frames until the script has repainted the candles on screen.
fn wait_for_repaint(harness: &mut Harness) {
    wait_until("the script never repainted the candles", || {
        repainted_candles(harness) > 0
    });
}

#[test]
fn a_script_that_repaints_candles_does_not_draw_them_over_another_timeframe() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.set_pine_source(Some(REPAINT.to_owned()));
    wait_for_repaint(&mut h);

    // The workspace's timeframe changed and the new market candles arrived: the first frame over
    // them must not carry what the run over the old timeframe drew.
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.candles = aapl(40);
    assert_eq!(repainted_candles(&mut h), 0);
    wait_for_repaint(&mut h);
}

#[test]
fn a_script_that_repaints_candles_does_not_draw_them_over_another_market() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.set_pine_source(Some(REPAINT.to_owned()));
    wait_for_repaint(&mut h);

    h.candles = aapl(40);
    h.source = DataSource::Alpaca;
    assert_eq!(repainted_candles(&mut h), 0);
    wait_for_repaint(&mut h);
}

#[test]
fn a_timeframe_switch_waits_for_the_new_history_without_showing_the_old_script_output() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.set_pine_source(Some(REPAINT.to_owned()));
    wait_for_repaint(&mut h);
    assert!(h.card.pine_status(0).is_some());

    // The workspace switches timeframe and shows the incomplete first fetch (2000 bars): the old
    // timeframe's output is gone and nothing runs until the full 5000-bar window is ready.
    h.card.set_timeframe(Timeframe::HOUR_4);
    h.candles = series(2_000);
    h.card.set_scripts_waiting(true);
    assert!(h.card.scripts_waiting());
    assert!(h.card.pine_status(0).is_none());
    assert_eq!(h.card.pine_generation_for_tests(0), None);
    for _ in 0..4 {
        assert_eq!(
            repainted_candles(&mut h),
            0,
            "the old repaint must not draw over the waiting chart"
        );
    }
    assert!(h.card.pine_status(0).is_none());

    h.candles = series(5_000);
    h.card.set_scripts_waiting(false);
    wait_for_repaint(&mut h);
    assert_eq!(
        h.card.pine_status(0).map(|status| status.output.bar_count),
        Some(5_000),
        "the new timeframe's script output appears once the history is ready"
    );
}

const WAITING_PANE: &str = "//@version=6\nindicator(\"Waiting pane\")\nplot(close)";

#[test]
fn waiting_for_history_clears_the_old_output_and_pane_until_the_full_window_is_ready() {
    let mut h = Harness::new(ChartCanvas::default());
    let id = h.card.add_pine_instance(None, "Waiting", WAITING_PANE);
    super::canvas_tests::wait_for_run(&mut h, id);
    assert!(h.card.pine_status(id).is_some());
    assert_eq!(h.card.pane_count(), 1);
    let bars = h.candles.len();

    // Entering the wait stops the run and drops the pane geometry; the cached output of the same
    // series is laid out again on the very next frame, with no worker started.
    h.card.set_scripts_waiting(true);
    assert!(h.card.scripts_waiting());
    assert!(h.card.pine_status(id).is_none());
    assert_eq!(h.card.pane_count(), 0, "the old pane geometry is dropped");
    assert!(h.card.pane_auto_ranges.is_empty());
    assert_eq!(h.card.pine_generation_for_tests(id), None);
    for _ in 0..4 {
        h.frame();
        assert!(
            h.card.pine_status(id).is_some(),
            "the cached output of the same series stays visible while waiting"
        );
        assert_eq!(
            h.card.pine_status(id).map(|status| status.output.bar_count),
            Some(bars)
        );
        assert_eq!(
            h.card.pane_count(),
            1,
            "its pane is laid out from the cache"
        );
    }
    assert_eq!(
        h.card.pine_generation_for_tests(id),
        None,
        "no worker was started while waiting"
    );
    assert_eq!(h.card.pine_worker_counts_for_tests(id), None);

    // The full window is ready and the bars are the same: the cached output is fresh, so the
    // worker is never started at all.
    h.card.set_scripts_waiting(false);
    for _ in 0..4 {
        h.frame();
        assert_eq!(h.card.pine_generation_for_tests(id), None);
        assert_eq!(h.card.pine_worker_counts_for_tests(id), None);
        assert_eq!(h.card.pane_count(), 1);
        assert_eq!(
            h.card.pine_status(id).map(|status| status.output.bar_count),
            Some(h.candles.len())
        );
    }
}

#[test]
fn an_undrawn_chart_answers_a_script_status_only_for_what_it_still_shows() {
    let mut h = harness(DataSource::Binance, series(120));
    h.card.set_pine_source(Some(REPAINT.to_owned()));
    wait_for_repaint(&mut h);
    let instance = h.card.pine_instances()[0].clone();
    let answers = |h: &Harness, symbol: &str, timeframe| {
        h.card
            .current_pine_status(&instance, symbol, h.source, timeframe, &h.candles)
            .is_some()
    };

    assert!(answers(&h, "BTCUSDT", Timeframe::DAY_1));
    // The workspace moved on and no frame has drawn the chart since.
    assert!(!answers(&h, "BTCUSDT", Timeframe::HOUR_4));
    assert!(!answers(&h, "ETHUSDT", Timeframe::DAY_1));
    h.card.set_chart_type(ChartType::HeikinAshi);
    assert!(!answers(&h, "BTCUSDT", Timeframe::DAY_1));
}
