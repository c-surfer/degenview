//! Scrolling the chart to a bar, and the marker that says which bar it is.
//!
//! The Pine logs pane's "Scroll to bar" uses this. Like the locked cursor line, the marker is view
//! state: neither a drawing nor part of linked navigation, never saved, and gone after a few
//! seconds. The scroll itself only moves the viewport, so it never reruns a script or touches a
//! drawing; linked charts follow through the same time-range sync as any other pan.

use super::{ChartCard, Projection};
use crate::model::chart::canvas::COLLAPSED_PANE_HEIGHT;
use crate::model::chart::viewport::MIN_VISIBLE;
use crate::ui::chart::canvas::{self, CanvasStyle};
use crate::ui::chart::time_tag;
use crate::ui::theme;
use degenview_market_core::market::bucket::Grid;
use degenview_market_core::{DataSource, Kline};
use eframe::egui::{Painter, Rect, Stroke};
use std::time::{Duration, Instant};

/// How long the marker stays up.
pub const MARKER_LIFETIME: Duration = Duration::from_secs(5);

/// How a scroll to a time ended.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Scrolled {
    /// The bar holding the time is on screen, marked.
    Done,
    /// The time is before the oldest bar held: the view went to that bar, and older history may
    /// bring the time within reach.
    BeforeHistory,
    /// There are no bars.
    NoBars,
}

impl ChartCard {
    /// The bars the chart draws and scrolls over: a price-based type's constructed bars, else
    /// `candles`. Builds and caches the constructed series when its type has one.
    #[allow(dead_code)]
    pub fn scroll_bars(
        &mut self,
        candles: &[Kline],
        (symbol, source): (&str, DataSource),
    ) -> Vec<Kline> {
        if source.is_line_chart() {
            return candles.to_vec();
        }
        let chart_type = self.effective_chart_type(source);
        self.constructed_series(candles, chart_type, (symbol, source))
            .map_or_else(|| candles.to_vec(), |built| built.klines.clone())
    }

    /// Scrolls so the bar holding `time_ms` sits in the middle of the view, and marks it. A time
    /// past the newest bar means the newest. The bars are the ones the chart draws: a price-based
    /// type's constructed bars, where scripts run and write their messages, else `candles`.
    pub fn scroll_to_time(&mut self, time_ms: i64, candles: &[Kline]) -> Scrolled {
        let constructed = self.constructed.clone();
        let candles = constructed
            .as_ref()
            .map_or(candles, |built| built.klines.as_slice());
        let total = candles.len();
        let Some(first) = candles.first() else {
            return Scrolled::NoBars;
        };
        let widths = self.bar_widths(candles);
        let axis = self.bar_axis(total, widths.as_deref());
        // Linked charts follow the move: the frame that draws next measures it from here.
        self.scroll_from.get_or_insert(self.viewport.horizontal);
        let horizontal = &mut self.viewport.horizontal;
        if time_ms < first.open_time {
            horizontal.right_offset = horizontal.offset_limits(axis).1;
            return Scrolled::BeforeHistory;
        }
        let index = candles
            .partition_point(|candle| candle.open_time <= time_ms)
            .saturating_sub(1);
        // The right edge lies half the plot past the bar's middle. The free slots are part of the
        // plot: scrolled back, they show bars.
        let past = (horizontal.visible + axis.reserved) as f64 / 2.0;
        horizontal.right_offset = axis.offset_at(axis.units_at(index as f64 + 0.5) + past);
        horizontal.clamp(axis);
        self.bar_marker = Some((candles[index].open_time, Instant::now()));
        Scrolled::Done
    }

    /// Shows every bar whose open time lies in `from_ms..=to_ms` (the range's matched bars),
    /// zoomed so all of them fit, centred when the range is shorter than [`MIN_VISIBLE`].
    /// Returns [`Scrolled::NoBars`] when there are no bars or none in the range.
    #[allow(dead_code)]
    pub fn scroll_to_range(&mut self, from_ms: i64, to_ms: i64, candles: &[Kline]) -> Scrolled {
        let constructed = self.constructed.clone();
        let bars = constructed
            .as_ref()
            .map_or(candles, |built| built.klines.as_slice());
        let total = bars.len();
        if total == 0 {
            return Scrolled::NoBars;
        }
        let first = bars.partition_point(|bar| bar.open_time < from_ms);
        let end = bars.partition_point(|bar| bar.open_time <= to_ms);
        if first >= end || first >= total {
            return Scrolled::NoBars;
        }
        let last = end - 1;
        let widths = self.bar_widths(bars);
        let axis = self.bar_axis(total, widths.as_deref());
        let span_units = axis.units_at(last as f64 + 1.0) - axis.units_at(first as f64);
        let wanted = (span_units.ceil() as usize)
            .saturating_add(2)
            .max(MIN_VISIBLE);
        // Linked charts follow the move: the frame that draws next measures it from here.
        self.scroll_from.get_or_insert(self.viewport.horizontal);
        self.gesture = None;
        self.wheel_zoom = None;
        self.bar_marker = None;
        let horizontal = &mut self.viewport.horizontal;
        horizontal.set_visible(wanted, axis);
        let centre = (axis.units_at(first as f64) + axis.units_at(last as f64 + 1.0)) / 2.0;
        let span = (horizontal.visible + axis.reserved) as f64;
        horizontal.right_offset = axis.offset_at(centre + span / 2.0);
        horizontal.clamp(axis);
        Scrolled::Done
    }

    /// How many bars the view is scrolled back from the newest.
    #[cfg(test)]
    pub fn scrolled_back(&self) -> f64 {
        self.viewport.horizontal.right_offset
    }

    /// The open time of the bar the marker stands on, while it is up.
    #[cfg(test)]
    pub fn bar_marker(&self) -> Option<i64> {
        self.bar_marker
            .filter(|(_, since)| since.elapsed() < MARKER_LIFETIME)
            .map(|(time_ms, _)| time_ms)
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_bar_marker(
        &self,
        painter: &Painter,
        projection: &Projection,
        plot: Rect,
        rect: Rect,
        pane_rects: &[Rect],
        style: &CanvasStyle,
        main_visible: bool,
        grid: Grid,
    ) {
        let Some((time_ms, since)) = self.bar_marker else {
            return;
        };
        let age = since.elapsed();
        if age >= MARKER_LIFETIME {
            return;
        }
        painter
            .ctx()
            .request_repaint_after(MARKER_LIFETIME - age + Duration::from_millis(20));
        let x = projection.x(time_ms);
        if !x.is_finite() || x < plot.left() || x > plot.right() {
            return;
        }
        let accent = theme::SYSTEM_ACCENT;
        let line = canvas::LineStyle {
            stroke: Stroke::new(1.5, accent),
            dash: crate::model::chart::kind::LineDash::Solid,
        };
        if main_visible {
            canvas::vertical(painter, x, (plot.top(), plot.bottom()), line);
        }
        for pane in pane_rects {
            if pane.height() > COLLAPSED_PANE_HEIGHT {
                canvas::vertical(painter, x, (pane.top(), pane.bottom()), line);
            }
        }
        let label = self.time_text(time_ms, grid);
        time_tag::paint(painter, plot, rect, x, label, accent, style);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use degenview_market_core::Timeframe;

    fn candles(count: i64) -> Vec<Kline> {
        (0..count)
            .map(|index| Kline {
                open_time: index * 3_600_000,
                close_time: (index + 1) * 3_600_000 - 1,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.5,
                volume: 1.0,
            })
            .collect()
    }

    #[test]
    fn a_time_inside_the_bars_centres_its_bar_and_marks_it() {
        let bars = candles(500);
        let mut card = ChartCard::default();
        // 250.5 hours in: the bar that opened at hour 250.
        let outcome = card.scroll_to_time(250 * 3_600_000 + 1_800_000, &bars);
        assert_eq!(outcome, Scrolled::Done);
        let horizontal = card.viewport.horizontal;
        // The middle of the whole plot, the free slots included.
        let reserved = card.reserved_slots() as f64;
        let centre = 500.0 + reserved
            - horizontal.right_offset
            - (horizontal.visible as f64 + reserved) / 2.0;
        assert!((centre - 250.5).abs() < 1e-9, "centred on {centre}");
        assert_eq!(card.bar_marker(), Some(250 * 3_600_000));
    }

    #[test]
    fn a_time_past_the_newest_bar_means_the_newest() {
        let bars = candles(100);
        let mut card = ChartCard::default();
        assert_eq!(
            card.scroll_to_time(10_000 * 3_600_000, &bars),
            Scrolled::Done
        );
        assert_eq!(card.bar_marker(), Some(99 * 3_600_000));
        assert!(card.viewport.horizontal.right_offset <= 0.0);
    }

    #[test]
    fn a_time_before_the_oldest_bar_goes_to_the_oldest_and_says_so() {
        let bars = candles(500);
        let mut card = ChartCard::default();
        assert_eq!(card.scroll_to_time(-5, &bars), Scrolled::BeforeHistory);
        let (_, oldest) = card.viewport.horizontal.offset_limits(500);
        assert_eq!(card.viewport.horizontal.right_offset, oldest);
        assert_eq!(card.bar_marker(), None, "nothing to mark yet");
    }

    #[test]
    fn a_scroll_over_volume_sized_slots_centres_the_bar_asked_for() {
        use crate::model::chart::canvas::visible_window_of;
        use crate::model::chart::kind::ChartType;
        // The oldest 200 trade a hundred times what the newest 300 do: far wider slots.
        let mut bars = candles(500);
        for bar in &mut bars[..200] {
            bar.volume = 100.0;
        }
        let mut card = ChartCard::default();
        card.set_chart_type(ChartType::VolumeCandles);
        card.set_market_volume(true);
        assert_eq!(card.scroll_to_time(100 * 3_600_000, &bars), Scrolled::Done);
        let widths = card.bar_widths(&bars).expect("volume");
        let horizontal = card.viewport.horizontal;
        let reserved = card.reserved_slots();
        let window = visible_window_of(
            500,
            horizontal.visible,
            horizontal.right_offset,
            reserved,
            Some(&widths),
        );
        assert!((window.start..window.end).contains(&100), "{window:?}");
        let axis = card.bar_axis(500, Some(&widths));
        let left =
            axis.right_edge(horizontal.right_offset) - (horizontal.visible + reserved) as f64;
        let middle = left + (horizontal.visible + reserved) as f64 / 2.0;
        assert!((middle - widths.units_at(100.5)).abs() < 1e-9, "{middle}");
    }

    #[test]
    fn linked_charts_are_told_about_the_scroll() {
        use degenview_market_core::DataSource;
        let bars = candles(500);
        let mut card = ChartCard::default();
        card.scroll_to_time(100 * 3_600_000, &bars);
        // The next frame starts from where the view was before the scroll, so it sees the move.
        card.begin_sync_frame();
        card.end_sync_frame(("X", DataSource::Binance), &bars);
        assert!(card.sync_change.is_some());
        // And a frame after that has nothing new to report.
        card.begin_sync_frame();
        card.end_sync_frame(("X", DataSource::Binance), &bars);
        assert!(card.sync_change.is_none());
    }

    #[test]
    fn a_price_based_chart_scrolls_over_the_bars_it_draws() {
        use crate::model::chart::kind::{ChartType, SizeMethod, SizeRule};
        let mut bars = candles(300);
        for (index, bar) in bars.iter_mut().enumerate() {
            let close = 100.0 + ((index * 7) % 23) as f64 * 3.0;
            bar.open = close;
            bar.close = close;
            bar.high = close + 1.0;
            bar.low = close - 1.0;
        }
        let mut card = ChartCard::default();
        let style = card.chart_style_mut();
        style.chart_type = ChartType::Renko;
        style.renko.size = SizeRule {
            method: SizeMethod::Traditional,
            amount: 1.0,
            ..Default::default()
        };
        let built = card
            .constructed_series(
                &bars,
                ChartType::Renko,
                ("BTCUSDT", degenview_market_core::DataSource::Binance),
            )
            .expect("renko builds bars");
        assert_ne!(built.klines.len(), bars.len(), "the series differ");
        let middle = built.klines[built.klines.len() / 2].open_time;
        assert_eq!(card.scroll_to_time(middle, &bars), Scrolled::Done);
        assert_eq!(card.bar_marker(), Some(middle));
        let index = built.klines.partition_point(|bar| bar.open_time <= middle) - 1;
        let plot = (card.viewport.horizontal.visible + card.reserved_slots()) as f64;
        let right = index as f64 + 0.5 + plot / 2.0;
        let expected = (built.klines.len() + card.reserved_slots()) as f64 - right;
        let (low, high) = card.viewport.horizontal.offset_limits(built.klines.len());
        assert!((card.viewport.horizontal.right_offset - expected.clamp(low, high)).abs() < 1e-9);
    }

    #[test]
    fn a_range_frames_every_bar_in_it_and_centres_a_short_one() {
        use crate::model::chart::canvas::visible_window_of;
        let bars = candles(500);
        let mut card = ChartCard::default();
        assert_eq!(
            card.scroll_to_range(100 * 3_600_000, 150 * 3_600_000, &bars),
            Scrolled::Done
        );
        let horizontal = card.viewport.horizontal;
        assert!(horizontal.visible >= 51, "visible {}", horizontal.visible);
        let widths = card.bar_widths(&bars);
        let window = visible_window_of(
            500,
            horizontal.visible,
            horizontal.right_offset,
            card.reserved_slots(),
            widths.as_deref(),
        );
        assert!(
            (window.start..window.end).contains(&100) && (window.start..window.end).contains(&150),
            "{window:?}"
        );

        // A range shorter than MIN_VISIBLE stays centred at MIN_VISIBLE.
        let mut card = ChartCard::default();
        assert_eq!(
            card.scroll_to_range(100 * 3_600_000, 102 * 3_600_000, &bars),
            Scrolled::Done
        );
        let horizontal = card.viewport.horizontal;
        assert_eq!(
            horizontal.visible,
            crate::model::chart::viewport::MIN_VISIBLE
        );
        let widths = card.bar_widths(&bars);
        let window = visible_window_of(
            500,
            horizontal.visible,
            horizontal.right_offset,
            card.reserved_slots(),
            widths.as_deref(),
        );
        assert!(
            (window.start..window.end).contains(&100) && (window.start..window.end).contains(&102),
            "{window:?}"
        );
        let centre = (window.start + window.end) as f64 / 2.0;
        assert!((centre - 101.5).abs() <= 1.5, "centred on {centre}");
    }

    #[test]
    fn a_range_over_volume_sized_slots_frames_every_bar() {
        use crate::model::chart::canvas::visible_window_of;
        use crate::model::chart::kind::ChartType;
        let mut bars = candles(500);
        for bar in &mut bars[..200] {
            bar.volume = 100.0;
        }
        let mut card = ChartCard::default();
        card.set_chart_type(ChartType::VolumeCandles);
        card.set_market_volume(true);
        assert_eq!(
            card.scroll_to_range(50 * 3_600_000, 100 * 3_600_000, &bars),
            Scrolled::Done
        );
        let widths = card.bar_widths(&bars).expect("volume");
        let horizontal = card.viewport.horizontal;
        let window = visible_window_of(
            500,
            horizontal.visible,
            horizontal.right_offset,
            card.reserved_slots(),
            Some(&widths),
        );
        assert!(
            (window.start..window.end).contains(&50) && (window.start..window.end).contains(&100),
            "{window:?}"
        );
    }

    #[test]
    fn a_range_clears_the_single_bar_marker() {
        let bars = candles(500);
        let mut card = ChartCard::default();
        card.scroll_to_time(100 * 3_600_000, &bars);
        assert_eq!(card.bar_marker(), Some(100 * 3_600_000));
        assert_eq!(
            card.scroll_to_range(120 * 3_600_000, 130 * 3_600_000, &bars),
            Scrolled::Done
        );
        assert_eq!(card.bar_marker(), None);
    }

    #[test]
    fn an_empty_range_or_missing_bars_is_no_scroll() {
        let bars = candles(100);
        let mut card = ChartCard::default();
        let before = card.viewport.horizontal;
        assert_eq!(
            card.scroll_to_range(150 * 3_600_000, 160 * 3_600_000, &bars),
            Scrolled::NoBars
        );
        assert_eq!(card.scroll_to_range(10, 20, &[]), Scrolled::NoBars);
        assert_eq!(card.viewport.horizontal, before);
    }

    #[test]
    fn a_range_scroll_is_shared_with_linked_charts() {
        use degenview_market_core::DataSource;
        let bars = candles(500);
        let mut card = ChartCard::default();
        card.scroll_to_range(100 * 3_600_000, 120 * 3_600_000, &bars);
        card.begin_sync_frame();
        card.end_sync_frame(("X", DataSource::Binance), &bars);
        assert!(card.sync_change.is_some());
    }

    #[test]
    fn no_bars_is_no_scroll() {
        let mut card = ChartCard::default();
        let before = card.viewport.horizontal;
        assert_eq!(card.scroll_to_time(5, &[]), Scrolled::NoBars);
        assert_eq!(card.viewport.horizontal, before);
    }

    #[test]
    fn scrolling_never_touches_scripts_or_the_time_lock() {
        let bars = candles(300);
        let mut card = ChartCard::default();
        card.set_time_lock(Some(5));
        card.add_pine_instance(None, "S", "//@version=6\nindicator(\"S\")\n");
        card.scroll_to_time(100 * 3_600_000, &bars);
        assert_eq!(card.time_lock(), Some(5));
        assert_eq!(card.pine_instances().len(), 1);
    }

    #[test]
    fn a_marker_that_ran_out_is_gone() {
        let card = ChartCard {
            bar_marker: Some((7, Instant::now() - MARKER_LIFETIME - Duration::from_secs(1))),
            ..ChartCard::default()
        };
        assert_eq!(card.bar_marker(), None);
    }

    #[test]
    fn a_bar_time_is_written_as_the_tags_write_it() {
        use crate::model::chart::moment_format;
        use crate::model::{DateFormat, MomentFormat, TimeFormat};
        let time = 1_700_000_022_000;
        let mut card = ChartCard::default();
        card.set_timeframe(Timeframe::MINUTE_1);
        assert_eq!(card.time_text(time, Grid::Utc), "Tue 14 Nov '23   22:13");
        card.set_timeframe(Timeframe::SECOND_30);
        assert_eq!(card.time_text(time, Grid::Utc), "Tue 14 Nov '23   22:13:42");
        let chosen = MomentFormat {
            date: Some(DateFormat::YearMonthDayDash),
            weekday: false,
            time: TimeFormat::Hour12,
        };
        moment_format::with_format(chosen, || {
            assert_eq!(card.time_text(time, Grid::Utc), "2023-11-14   10:13:42 PM");
        });
    }
}
