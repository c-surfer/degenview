//! The Bars pattern drawing: a run of the chart's own bars, copied and set down somewhere else.
//!
//! The copy is **kept in the drawing**, as price offsets from the first bar's close, not read from
//! the chart again: a drawing that follows the data would change when history is paged in, when the
//! chart type changes, or when another Mac that does not hold those bars opens the layout. It is
//! bounded ([`MAX_BARS`]) so it stays a small record. It is a presentation-layer picture: never fed
//! back into the series, a script, an alert or a backtest.
//!
//! Pure: no egui types.

use crate::i18n::tr;
use crate::model::drawings::Anchor;
use degenview_market_core::Kline;
use degenview_market_core::market::bucket::Grid;
use serde::{Deserialize, Serialize};

/// The most bars one pattern keeps: a longer selection keeps its first `MAX_BARS`.
pub const MAX_BARS: usize = 500;
/// The narrowest and widest a pattern may be squeezed in time, in chart bar slots per copied bar.
pub const MIN_TIME_SCALE: f64 = 0.05;
pub const MAX_TIME_SCALE: f64 = 20.0;
/// The smallest and largest a pattern's price offsets may be scaled.
pub const MIN_PRICE_SCALE: f64 = 0.01;
pub const MAX_PRICE_SCALE: f64 = 20.0;

fn unit_scale() -> f64 {
    1.0
}

fn is_unit_scale(value: &f64) -> bool {
    *value == 1.0
}

/// How the bars are shown.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, Hash, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum BarsMode {
    /// Open-high-low-close bars.
    #[default]
    Bars,
    Candles,
    /// A line through one price of each bar.
    LineClose,
    LineOpen,
    LineHigh,
    LineLow,
    LineHl2,
}

impl BarsMode {
    pub const ALL: [Self; 7] = [
        Self::Bars,
        Self::Candles,
        Self::LineClose,
        Self::LineOpen,
        Self::LineHigh,
        Self::LineLow,
        Self::LineHl2,
    ];

    pub fn label(self) -> &'static str {
        match self {
            Self::Bars => tr!("Bars"),
            Self::Candles => tr!("Candles"),
            Self::LineClose => tr!("Line - Close"),
            Self::LineOpen => tr!("Line - Open"),
            Self::LineHigh => tr!("Line - High"),
            Self::LineLow => tr!("Line - Low"),
            Self::LineHl2 => tr!("Line - HL/2"),
        }
    }

    /// The price of a bar a line mode follows, or `None` for the two that draw whole bars.
    pub fn line_price(self, bar: &[f64; 4]) -> Option<f64> {
        let [open, high, low, close] = *bar;
        match self {
            Self::Bars | Self::Candles => None,
            Self::LineClose => Some(close),
            Self::LineOpen => Some(open),
            Self::LineHigh => Some(high),
            Self::LineLow => Some(low),
            Self::LineHl2 => Some((high + low) / 2.0),
        }
    }
}

/// A copied run of bars and where it is set down.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct BarsPattern {
    /// Where the first bar's close sits: its time is the first bar's, its price the close's.
    pub at: Anchor,
    /// When the copied bars began and ended on the chart they were copied from, for the
    /// dialog; nothing is read from them.
    pub from_ms: i64,
    pub to_ms: i64,
    /// The first and last bar's trading days (days since the epoch), where the copied bars were
    /// days or longer. A day can open the evening before its date, so `from_ms` cannot tell.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub days: Option<[i64; 2]>,
    /// The copied bars were shorter than a day. A pattern that says neither this nor `days` was
    /// saved before either was noted.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub intraday: bool,
    /// Each bar as `[open, high, low, close]` relative to the first bar's close.
    pub bars: Vec<[f64; 4]>,
    #[serde(default)]
    pub mode: BarsMode,
    /// Reflected vertically: higher becomes lower.
    #[serde(default)]
    pub mirrored: bool,
    /// Reflected horizontally: run backwards in time.
    #[serde(default)]
    pub flipped: bool,
    /// Chart bar slots per copied bar: 1.0 sets one copied bar in each chart slot.
    #[serde(default = "unit_scale", skip_serializing_if = "is_unit_scale")]
    pub time_scale: f64,
    /// Multiplier on the price offsets from `at.price`.
    #[serde(default = "unit_scale", skip_serializing_if = "is_unit_scale")]
    pub price_scale: f64,
}

impl BarsPattern {
    /// Copies the bars `first..=last` (indexes into `source`, either order, clamped to the data) to
    /// be set down at `at`. The first [`MAX_BARS`] are kept. `None` when there is nothing there to
    /// copy or it is not a number.
    pub fn capture(source: &[Kline], first: usize, last: usize, at: Anchor) -> Option<Self> {
        if source.is_empty() || !at.is_finite() {
            return None;
        }
        let end = source.len() - 1;
        let (low, high) = (first.min(last).min(end), first.max(last).min(end));
        let kept = &source[low..=high.min(low + MAX_BARS - 1)];
        let base = kept[0].close;
        let bars: Vec<[f64; 4]> = kept
            .iter()
            .map(|bar| {
                [
                    bar.open - base,
                    bar.high - base,
                    bar.low - base,
                    bar.close - base,
                ]
            })
            .collect();
        let pattern = Self {
            at,
            from_ms: kept[0].open_time,
            to_ms: kept[kept.len() - 1].open_time,
            days: None,
            intraday: false,
            bars,
            mode: BarsMode::Candles,
            mirrored: false,
            flipped: false,
            time_scale: 1.0,
            price_scale: 1.0,
        };
        pattern.is_valid().then_some(pattern)
    }

    /// Notes what was copied: the trading days of bars that are days or longer, `daily` their
    /// chart's grid, or that the bars are shorter.
    pub fn dated(mut self, daily: Option<Grid>) -> Self {
        self.days =
            daily.map(|grid| [grid.trading_day(self.from_ms), grid.trading_day(self.to_ms)]);
        self.intraday = daily.is_none();
        self
    }

    /// Whether the pattern could have been captured: at least one bar, at most [`MAX_BARS`], every
    /// number a number, scales in their bounds and the scaled prices finite.
    pub fn is_valid(&self) -> bool {
        let scales_in_bounds = self.time_scale.is_finite()
            && self.price_scale.is_finite()
            && (MIN_TIME_SCALE..=MAX_TIME_SCALE).contains(&self.time_scale)
            && (MIN_PRICE_SCALE..=MAX_PRICE_SCALE).contains(&self.price_scale);
        if !scales_in_bounds
            || !(1..=MAX_BARS).contains(&self.bars.len())
            || !self.at.is_finite()
            || !self
                .bars
                .iter()
                .all(|bar| bar.iter().all(|value| value.is_finite()))
        {
            return false;
        }
        self.shown().iter().all(|bar| {
            bar.iter()
                .all(|offset| offset.is_finite() && (self.at.price + offset).is_finite())
        })
    }

    /// Whether the pattern has been stretched or squeezed away from its copied size.
    pub fn is_scaled(&self) -> bool {
        self.time_scale != 1.0 || self.price_scale != 1.0
    }

    /// The bars as they are shown, with the reflections applied and the first shown close on the
    /// anchor, before any scaling.
    fn shown_base(&self) -> Vec<[f64; 4]> {
        let mut bars = self.bars.clone();
        if self.mirrored {
            for bar in &mut bars {
                let [open, high, low, close] = *bar;
                *bar = [-open, -low, -high, -close];
            }
        }
        if self.flipped {
            bars.reverse();
            for bar in &mut bars {
                bar.swap(0, 3);
            }
        }
        if let Some(first) = bars.first() {
            let shift = first[3];
            if shift != 0.0 {
                for bar in &mut bars {
                    for value in bar {
                        *value -= shift;
                    }
                }
            }
        }
        bars
    }

    /// The bars as they are shown: each `[open, high, low, close]` as an offset from the price the
    /// pattern is set down at, with the reflections and the price scale applied.
    ///
    /// Reflected vertically, every price is negated (and a bar's high and low swap). Reflected
    /// horizontally, the bars run in the opposite order and each bar's open and close swap, as
    /// time running backwards would make them. Either way the first bar shown closes on the anchor.
    pub fn shown(&self) -> Vec<[f64; 4]> {
        let scale = self.price_scale;
        self.shown_base()
            .into_iter()
            .map(|bar| bar.map(|value| value * scale))
            .collect()
    }

    /// The smallest and largest visible offset from `at.price` before [`Self::price_scale`], for
    /// the current mode: the lowest low and highest high of whole bars, or the range of the line
    /// in a line mode. `None` when there are no bars or a value is not a number.
    pub fn offset_extent(&self) -> Option<(f64, f64)> {
        let bars = self.shown_base();
        if bars.is_empty() {
            return None;
        }
        let mut low = f64::INFINITY;
        let mut high = f64::NEG_INFINITY;
        for bar in &bars {
            let (bar_low, bar_high) = match self.mode.line_price(bar) {
                Some(price) => (price, price),
                None => (bar[2], bar[1]),
            };
            if !bar_low.is_finite() || !bar_high.is_finite() {
                return None;
            }
            low = low.min(bar_low);
            high = high.max(bar_high);
        }
        (low.is_finite() && high.is_finite()).then_some((low, high))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bar(open: f64, high: f64, low: f64, close: f64, time: i64) -> Kline {
        Kline {
            open_time: time,
            close_time: time + 59,
            open,
            high,
            low,
            close,
            volume: 1.0,
        }
    }

    fn source() -> Vec<Kline> {
        vec![
            bar(99.0, 102.0, 98.0, 100.0, 0),
            bar(100.0, 106.0, 99.0, 105.0, 60),
            bar(105.0, 107.0, 101.0, 102.0, 120),
            bar(102.0, 103.0, 96.0, 97.0, 180),
        ]
    }

    fn at() -> Anchor {
        Anchor {
            time_ms: 1_000,
            price: 50.0,
        }
    }

    #[test]
    fn a_capture_is_the_bars_as_offsets_from_the_first_close() {
        let pattern = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        assert_eq!(pattern.bars.len(), 3);
        // The first close (100) is zero.
        assert_eq!(pattern.bars[0], [-1.0, 2.0, -2.0, 0.0]);
        assert_eq!(pattern.bars[1], [0.0, 6.0, -1.0, 5.0]);
        assert_eq!(pattern.bars[2], [5.0, 7.0, 1.0, 2.0]);
        assert_eq!((pattern.from_ms, pattern.to_ms), (0, 120));
        assert_eq!(pattern.at, at());
        assert_eq!(pattern.mode, BarsMode::Candles);
        assert_eq!((pattern.time_scale, pattern.price_scale), (1.0, 1.0));
        assert!(!pattern.is_scaled());
        assert!(pattern.is_valid());
    }

    #[test]
    fn a_daily_copy_keeps_its_trading_days() {
        // 2024-03-03 22:00 UTC, 17:00 in New York: Monday the 4th's forex day.
        let monday = 1_709_503_200_000;
        let bars = vec![
            bar(1.0, 2.0, 0.5, 1.5, monday),
            bar(1.5, 2.0, 1.0, 1.8, monday + 86_400_000),
        ];
        let pattern = BarsPattern::capture(&bars, 0, 1, at()).unwrap();
        let shorter = pattern.clone().dated(None);
        assert_eq!((shorter.days, shorter.intraday), (None, true));
        // 2024-03-04 is day 19786.
        assert_eq!(
            pattern.dated(Some(Grid::Forex)).days,
            Some([19_786, 19_787])
        );
    }

    #[test]
    fn the_range_may_be_selected_either_way_round_and_is_kept_in_the_data() {
        let forward = BarsPattern::capture(&source(), 1, 3, at()).unwrap();
        let backward = BarsPattern::capture(&source(), 3, 1, at()).unwrap();
        assert_eq!(forward, backward);
        assert_eq!(forward.bars.len(), 3);
        // Past the data is the data there is.
        let clamped = BarsPattern::capture(&source(), 2, 99, at()).unwrap();
        assert_eq!(clamped.bars.len(), 2);
        let beyond = BarsPattern::capture(&source(), 50, 99, at()).unwrap();
        assert_eq!(beyond.bars.len(), 1, "the last bar");
    }

    #[test]
    fn a_long_selection_keeps_its_first_bars_only() {
        let long: Vec<Kline> = (0..MAX_BARS as i64 + 100)
            .map(|i| bar(1.0, 2.0, 0.5, 1.5, i * 60))
            .collect();
        let pattern = BarsPattern::capture(&long, 0, long.len() - 1, at()).unwrap();
        assert_eq!(pattern.bars.len(), MAX_BARS);
        assert_eq!(pattern.to_ms, (MAX_BARS as i64 - 1) * 60);
    }

    #[test]
    fn nothing_to_copy_is_none() {
        assert!(BarsPattern::capture(&[], 0, 3, at()).is_none());
        let bad_anchor = Anchor {
            time_ms: 0,
            price: f64::NAN,
        };
        assert!(BarsPattern::capture(&source(), 0, 2, bad_anchor).is_none());
        let mut broken = source();
        broken[1].high = f64::NAN;
        assert!(BarsPattern::capture(&broken, 0, 2, at()).is_none());
    }

    #[test]
    fn shown_as_copied_it_is_what_was_captured() {
        let pattern = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        assert_eq!(pattern.shown(), pattern.bars);
    }

    #[test]
    fn mirrored_turns_every_price_over_the_anchor() {
        let mut pattern = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        pattern.mirrored = true;
        let shown = pattern.shown();
        // [open, high, low, close] = [-1, 2, -2, 0] becomes [1, 2, -2, 0]: high and low swap.
        assert_eq!(shown[0], [1.0, 2.0, -2.0, 0.0]);
        assert_eq!(shown[1], [0.0, 1.0, -6.0, -5.0]);
        // Every bar is still a bar: high above low, and both enclose open and close.
        for bar in &shown {
            assert!(bar[1] >= bar[2]);
            assert!(bar[1] >= bar[0].max(bar[3]) && bar[2] <= bar[0].min(bar[3]));
        }
    }

    #[test]
    fn flipped_runs_the_bars_backwards_and_swaps_each_open_and_close() {
        let mut pattern = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        pattern.flipped = true;
        let shown = pattern.shown();
        // The last bar [5, 7, 1, 2] comes first, with open and close swapped: [2, 7, 1, 5]; the
        // first bar shown closes on the anchor, so everything moves down by 5.
        assert_eq!(shown[0], [-3.0, 2.0, -4.0, 0.0]);
        assert_eq!(shown.len(), 3);
        assert_eq!(shown[0][3], 0.0);
        // The shape is the same walked the other way: the last bar shown is the first one,
        // opened and closed the other way round, and shifted the same 5.
        // First bar [-1, 2, -2, 0] swapped is [0, 2, -2, -1], shifted by -5: [-5, -3, -7, -6].
        assert_eq!(shown[2], [-5.0, -3.0, -7.0, -6.0]);
    }

    #[test]
    fn flipping_twice_is_the_pattern_again_and_both_reflections_commute() {
        let mut pattern = BarsPattern::capture(&source(), 0, 3, at()).unwrap();
        pattern.flipped = true;
        let once = pattern.shown();
        // Flip what was shown by hand: running it back restores the bars it started from.
        let mut again = BarsPattern {
            bars: once.clone(),
            flipped: true,
            ..pattern.clone()
        };
        again.mirrored = false;
        let twice = again.shown();
        let original = BarsPattern::capture(&source(), 0, 3, at()).unwrap().bars;
        for (a, b) in twice.iter().zip(&original) {
            for (x, y) in a.iter().zip(b) {
                assert!((x - y).abs() < 1e-9, "{a:?} vs {b:?}");
            }
        }
        // Mirrored then flipped is the same picture as flipped then mirrored, and as both at once.
        let capture = || BarsPattern::capture(&source(), 0, 3, at()).unwrap();
        let (mut only_flipped, mut only_mirrored, mut both) = (capture(), capture(), capture());
        only_flipped.flipped = true;
        only_mirrored.mirrored = true;
        both.mirrored = true;
        both.flipped = true;
        let flipped_then_mirrored = BarsPattern {
            bars: only_flipped.shown(),
            flipped: false,
            mirrored: true,
            ..capture()
        }
        .shown();
        let mirrored_then_flipped = BarsPattern {
            bars: only_mirrored.shown(),
            flipped: true,
            mirrored: false,
            ..capture()
        }
        .shown();
        let at_once = both.shown();
        assert_eq!(at_once.len(), 4);
        assert_eq!(at_once[0][3], 0.0);
        for ((a, b), c) in flipped_then_mirrored
            .iter()
            .zip(&mirrored_then_flipped)
            .zip(&at_once)
        {
            for ((x, y), z) in a.iter().zip(b).zip(c) {
                assert!(
                    (x - y).abs() < 1e-9 && (x - z).abs() < 1e-9,
                    "{a:?} {b:?} {c:?}"
                );
            }
        }
    }

    #[test]
    fn a_line_mode_follows_one_price_of_each_bar() {
        let bar = [-1.0, 2.0, -2.0, 0.5];
        assert_eq!(BarsMode::Bars.line_price(&bar), None);
        assert_eq!(BarsMode::Candles.line_price(&bar), None);
        assert_eq!(BarsMode::LineClose.line_price(&bar), Some(0.5));
        assert_eq!(BarsMode::LineOpen.line_price(&bar), Some(-1.0));
        assert_eq!(BarsMode::LineHigh.line_price(&bar), Some(2.0));
        assert_eq!(BarsMode::LineLow.line_price(&bar), Some(-2.0));
        assert_eq!(BarsMode::LineHl2.line_price(&bar), Some(0.0));
        assert_eq!(BarsMode::ALL.len(), 7);
    }

    #[test]
    fn a_pattern_round_trips_through_json_and_old_rows_default_their_options() {
        let mut pattern = BarsPattern::capture(&source(), 0, 3, at()).unwrap();
        pattern.mode = BarsMode::LineHl2;
        pattern.mirrored = true;
        pattern.time_scale = 0.5;
        pattern.price_scale = 2.0;
        let json = serde_json::to_string(&pattern).unwrap();
        assert!(json.contains("\"time_scale\":0.5"), "{json}");
        assert!(json.contains("\"price_scale\":2.0"), "{json}");
        assert_eq!(serde_json::from_str::<BarsPattern>(&json).unwrap(), pattern);
        let bare =
            r#"{"at":{"time_ms":1,"price":2.0},"from_ms":0,"to_ms":1,"bars":[[0.0,1.0,-1.0,0.5]]}"#;
        let decoded: BarsPattern = serde_json::from_str(bare).unwrap();
        assert_eq!(decoded.mode, BarsMode::Bars);
        assert!(!decoded.mirrored && !decoded.flipped);
        assert_eq!((decoded.time_scale, decoded.price_scale), (1.0, 1.0));
        // Scales at their defaults are left out of the stored drawing.
        let plain = BarsPattern::capture(&source(), 0, 3, at()).unwrap();
        let value = serde_json::to_value(&plain).unwrap();
        assert!(value.get("time_scale").is_none());
        assert!(value.get("price_scale").is_none());
    }

    #[test]
    fn price_scale_scales_every_shown_price_and_commutes_with_both_reflections() {
        for (mirrored, flipped) in [(false, false), (true, false), (false, true), (true, true)] {
            let mut base = BarsPattern::capture(&source(), 0, 3, at()).unwrap();
            base.mirrored = mirrored;
            base.flipped = flipped;
            let unscaled = base.shown();
            let mut scaled = base.clone();
            scaled.price_scale = 2.5;
            let shown = scaled.shown();
            assert_eq!(shown.len(), unscaled.len());
            for (bar, plain) in shown.iter().zip(&unscaled) {
                for (value, raw) in bar.iter().zip(plain) {
                    assert!((value - raw * 2.5).abs() < 1e-9, "{value} vs {raw}");
                }
            }
            assert_eq!(scaled.offset_extent(), base.offset_extent());
            assert!(scaled.is_scaled() && !base.is_scaled());
        }
    }

    #[test]
    fn the_offset_extent_is_the_visible_low_and_high_or_the_line_range() {
        let mut pattern = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        for mode in [BarsMode::Bars, BarsMode::Candles] {
            pattern.mode = mode;
            assert_eq!(pattern.offset_extent(), Some((-2.0, 7.0)), "{mode:?}");
        }
        let extents = [
            (BarsMode::LineClose, Some((0.0, 5.0))),
            (BarsMode::LineOpen, Some((-1.0, 5.0))),
            (BarsMode::LineHigh, Some((2.0, 7.0))),
            (BarsMode::LineLow, Some((-2.0, 1.0))),
            (BarsMode::LineHl2, Some((0.0, 4.0))),
        ];
        for (mode, expected) in extents {
            pattern.mode = mode;
            assert_eq!(pattern.offset_extent(), expected, "{mode:?}");
        }
        // Reflected, the same range hangs the other way round.
        pattern.mode = BarsMode::Bars;
        pattern.mirrored = true;
        assert_eq!(pattern.offset_extent(), Some((-7.0, 2.0)));
        // No bars or a broken number says nothing.
        let mut empty = pattern.clone();
        empty.bars.clear();
        assert_eq!(empty.offset_extent(), None);
        let mut broken = pattern;
        broken.bars[1][1] = f64::NAN;
        assert_eq!(broken.offset_extent(), None);
    }

    #[test]
    fn a_damaged_pattern_is_not_valid() {
        let mut pattern = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        pattern.bars.clear();
        assert!(!pattern.is_valid());
        let mut nan = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        nan.bars[1][2] = f64::INFINITY;
        assert!(!nan.is_valid());
        let mut huge = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        huge.bars = vec![[0.0; 4]; MAX_BARS + 1];
        assert!(!huge.is_valid());
    }

    #[test]
    fn scales_must_be_finite_positive_and_in_bounds() {
        let good = BarsPattern::capture(&source(), 0, 2, at()).unwrap();
        for scale in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -1.0,
            MIN_TIME_SCALE / 2.0,
            MAX_TIME_SCALE * 2.0,
        ] {
            let mut pattern = good.clone();
            pattern.time_scale = scale;
            assert!(!pattern.is_valid(), "time {scale}");
        }
        for scale in [
            f64::NAN,
            f64::INFINITY,
            f64::NEG_INFINITY,
            0.0,
            -1.0,
            MIN_PRICE_SCALE / 2.0,
            MAX_PRICE_SCALE * 2.0,
        ] {
            let mut pattern = good.clone();
            pattern.price_scale = scale;
            assert!(!pattern.is_valid(), "price {scale}");
        }
        for (time, price) in [
            (MIN_TIME_SCALE, MIN_PRICE_SCALE),
            (MAX_TIME_SCALE, MAX_PRICE_SCALE),
        ] {
            let mut pattern = good.clone();
            pattern.time_scale = time;
            pattern.price_scale = price;
            assert!(pattern.is_valid(), "{time} {price}");
        }
        // A scale that overflows the shown price is not valid either.
        let mut overflow = good.clone();
        overflow.bars[0][1] = 1e308;
        overflow.price_scale = 2.0;
        assert!(!overflow.is_valid());
        let mut off_anchor = good;
        off_anchor.at.price = f64::MAX;
        off_anchor.bars = vec![[0.0, f64::MAX, 0.0, 0.0]];
        assert!(!off_anchor.is_valid());
    }
}
