//! The geometry of a straight price line an alert can watch: two anchors in market coordinates
//! (time and the market's own quote price) with the drawing's anchor-relative extension flags.
//!
//! It is pure data with no screen or scale: a background alert agent evaluates a line against
//! quote timestamps, not pixels. The line is parameterised as `P(u) = a + u * (b - a)`, with
//! `u = 0` at `a` and `u = 1` at `b`. `extend_left` continues past `a` (`u < 0`) and
//! `extend_right` past `b` (`u > 1`), matching the drawing style's flags the same way the chart
//! draws them; the order of the anchors does not change which flag extends which anchor.
//!
//! This is not a drawn alert level on a chart (that is [`super::line::AlertLine`]): it is the
//! condition a price alert evaluates.

use crate::i18n::tr;
use crate::model::drawings::{Anchor, Drawing, Geometry};
use serde::{Deserialize, Serialize};

/// What drawing a [`PriceLine`] came from: a title for the alert sheet and the Alerts window
/// says what the alert watches without showing a price as its target.
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum PriceLineKind {
    /// A line saved before the kind existed or built synthetically, shown as "Price line".
    #[default]
    Line,
    TrendLine,
    Ray,
    ExtendedLine,
}

impl PriceLineKind {
    /// The localized name of the drawing, as the alert sheet and the Alerts window show it.
    pub fn title(self) -> &'static str {
        match self {
            Self::TrendLine => tr!("Trend line"),
            Self::Ray => tr!("Ray"),
            Self::ExtendedLine => tr!("Extended line"),
            Self::Line => tr!("Price line"),
        }
    }
}

/// A straight line through `a` and `b` in a market's own quote prices.
#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
pub struct PriceLine {
    /// First anchor; `extend_left` continues the line past it.
    pub a: Anchor,
    /// Second anchor; `extend_right` continues the line past it.
    pub b: Anchor,
    pub extend_left: bool,
    pub extend_right: bool,
    /// The drawing the line was taken from; older rows lack it and stay [`PriceLineKind::Line`].
    pub kind: PriceLineKind,
}

/// Strict decode of one anchor: an unknown field from a newer build makes the whole condition
/// fall back to `Unsupported` with its JSON preserved, never silently dropped.
#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawAnchor {
    time_ms: i64,
    price: f64,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawPriceLine {
    a: RawAnchor,
    b: RawAnchor,
    #[serde(default)]
    extend_left: bool,
    #[serde(default)]
    extend_right: bool,
    #[serde(default)]
    kind: PriceLineKind,
}

impl<'de> Deserialize<'de> for PriceLine {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = RawPriceLine::deserialize(deserializer)?;
        Ok(Self {
            a: Anchor {
                time_ms: raw.a.time_ms,
                price: raw.a.price,
            },
            b: Anchor {
                time_ms: raw.b.time_ms,
                price: raw.b.price,
            },
            extend_left: raw.extend_left,
            extend_right: raw.extend_right,
            kind: raw.kind,
        })
    }
}

impl PriceLine {
    /// A line through two anchors with the drawing's extension switches; its kind is
    /// [`PriceLineKind::Line`] until [`Self::with_kind`] names the drawing.
    pub fn new(a: Anchor, b: Anchor, extend_left: bool, extend_right: bool) -> Self {
        Self {
            a,
            b,
            extend_left,
            extend_right,
            kind: PriceLineKind::Line,
        }
    }

    /// Names the drawing this line came from, for the alert sheet and Alerts window.
    pub fn with_kind(mut self, kind: PriceLineKind) -> Self {
        self.kind = kind;
        self
    }

    /// The price line of a drawing on the main price chart: a trend line, a ray or an extended
    /// line, with the extension switches its own style carries. Drawings in an indicator pane
    /// are not price lines of the market's chart and offer none.
    ///
    /// The drawing menu and alert request call this.
    pub fn from_drawing(drawing: &Drawing) -> Option<Self> {
        if drawing.pane().is_some() {
            return None;
        }
        let style = drawing.style()?;
        let (a, b, kind) = match drawing.geometry()? {
            Geometry::TrendLine { a, b } => (*a, *b, PriceLineKind::TrendLine),
            Geometry::Ray { a, b } => (*a, *b, PriceLineKind::Ray),
            Geometry::ExtendedLine { a, b } => (*a, *b, PriceLineKind::ExtendedLine),
            _ => return None,
        };
        Some(Self::new(a, b, style.extend_left, style.extend_right).with_kind(kind))
    }

    /// Whether the line can be evaluated at all: two anchors at different times whose prices
    /// are finite. A vertical line has no price as a function of time.
    pub fn is_usable(&self) -> bool {
        self.a.time_ms != self.b.time_ms && self.a.price.is_finite() && self.b.price.is_finite()
    }

    /// The line's price at `time_ms`, or `None` when the time lies outside the part of the line
    /// the extension flags define, or the line is vertical or not finite.
    ///
    /// The comparison is exact in integer time so the anchors and the boundary of each
    /// extension are included without a rounding step: touching an endpoint returns that
    /// anchor's price unchanged.
    pub fn value_at(&self, time_ms: i64) -> Option<f64> {
        if !self.a.price.is_finite() || !self.b.price.is_finite() {
            return None;
        }
        let span = i128::from(self.b.time_ms) - i128::from(self.a.time_ms);
        if span == 0 {
            return None;
        }
        let offset = i128::from(time_ms) - i128::from(self.a.time_ms);
        // Normalise the parameter's denominator to be positive; `num / den` is `u`.
        let (num, den) = if span > 0 {
            (offset, span)
        } else {
            (-offset, -span)
        };
        if num < 0 && !self.extend_left {
            return None;
        }
        if num > den && !self.extend_right {
            return None;
        }
        let value = if num == 0 {
            self.a.price
        } else if num == den {
            self.b.price
        } else {
            let u = num as f64 / den as f64;
            self.a.price + (self.b.price - self.a.price) * u
        };
        value.is_finite().then_some(value)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::drawings::tool::Tool;

    const T0: i64 = 1_700_000_000_000;

    fn anchor(time_ms: i64, price: f64) -> Anchor {
        Anchor { time_ms, price }
    }

    fn sloped(extend_left: bool, extend_right: bool) -> PriceLine {
        PriceLine::new(
            anchor(T0, 100.0),
            anchor(T0 + 10_000, 200.0),
            extend_left,
            extend_right,
        )
    }

    #[test]
    fn interpolates_between_the_anchors_and_keeps_their_prices_exact() {
        let line = sloped(false, false);
        assert_eq!(line.value_at(T0), Some(100.0));
        assert_eq!(line.value_at(T0 + 10_000), Some(200.0));
        assert_eq!(line.value_at(T0 + 5_000), Some(150.0));
        assert_eq!(line.value_at(T0 + 2_500), Some(125.0));
        assert_eq!(line.value_at(T0 + 1), Some(100.01));
        assert_eq!(line.value_at(T0 + 9_999), Some(199.99));
        // Outside the segment without extensions.
        assert_eq!(line.value_at(T0 - 1), None);
        assert_eq!(line.value_at(T0 + 10_001), None);
    }

    #[test]
    fn each_extension_continues_only_past_its_own_anchor() {
        let left = sloped(true, false);
        assert_eq!(left.value_at(T0 - 5_000), Some(50.0));
        assert_eq!(left.value_at(T0 - 1), Some(99.99));
        assert_eq!(left.value_at(T0 + 10_001), None);

        let right = sloped(false, true);
        assert_eq!(right.value_at(T0 - 1), None);
        assert_eq!(right.value_at(T0 + 15_000), Some(250.0));

        let both = sloped(true, true);
        assert_eq!(both.value_at(T0 - 5_000), Some(50.0));
        assert_eq!(both.value_at(T0 + 15_000), Some(250.0));
        // A ray from `a` through `b` is the right-only case.
        let ray = PriceLine::new(anchor(T0, 100.0), anchor(T0 + 10_000, 200.0), false, true);
        assert_eq!(ray.value_at(T0 - 1), None);
        assert_eq!(ray.value_at(T0 + 20_000), Some(300.0));
        // An extended line continues both ways.
        let extended = PriceLine::new(anchor(T0, 100.0), anchor(T0 + 10_000, 200.0), true, true);
        assert_eq!(extended.value_at(T0 - 20_000), Some(-100.0));
        assert_eq!(extended.value_at(T0 + 20_000), Some(300.0));
    }

    #[test]
    fn anchors_in_reverse_order_keep_extensions_anchor_relative() {
        // `a` is the later anchor and `b` the earlier one: u < 0 is past `a` (later in time)
        // and u > 1 past `b` (earlier in time), as the drawing's style flags mean.
        let line = PriceLine::new(anchor(T0 + 10_000, 200.0), anchor(T0, 100.0), true, false);
        assert_eq!(line.value_at(T0 + 10_000), Some(200.0));
        assert_eq!(line.value_at(T0), Some(100.0));
        assert_eq!(line.value_at(T0 + 5_000), Some(150.0));
        assert_eq!(
            line.value_at(T0 + 15_000),
            Some(250.0),
            "past a, extend_left"
        );
        assert_eq!(line.value_at(T0 - 5_000), None, "past b, no extend_right");
    }

    #[test]
    fn degenerate_and_non_finite_lines_have_no_value() {
        let vertical = PriceLine::new(anchor(T0, 100.0), anchor(T0, 200.0), true, true);
        assert!(!vertical.is_usable());
        for time in [T0 - 1, T0, T0 + 1] {
            assert_eq!(vertical.value_at(time), None);
        }
        let nan = PriceLine::new(anchor(T0, f64::NAN), anchor(T0 + 1_000, 100.0), true, true);
        assert!(!nan.is_usable());
        assert_eq!(nan.value_at(T0), None);
        let infinite = PriceLine::new(
            anchor(T0, 100.0),
            anchor(T0 + 1_000, f64::INFINITY),
            true,
            true,
        );
        assert!(!infinite.is_usable());
        assert_eq!(infinite.value_at(T0 + 500), None);
        // A horizontal line is usable and constant.
        let flat = PriceLine::new(anchor(T0, 100.0), anchor(T0 + 1_000, 100.0), false, false);
        assert!(flat.is_usable());
        assert_eq!(flat.value_at(T0 + 250), Some(100.0));
        // A midpoint whose interpolation overflows is not a number the engine may compare.
        let huge = PriceLine::new(
            anchor(T0, f64::MAX),
            anchor(T0 + 2, -f64::MAX),
            false,
            false,
        );
        assert_eq!(huge.value_at(T0), Some(f64::MAX));
        assert_eq!(huge.value_at(T0 + 1), None);
    }

    #[test]
    fn a_drawing_line_takes_its_style_extensions() {
        let style = |extend_left, extend_right| {
            let mut style = Tool::TrendLine.default_style();
            style.extend_left = extend_left;
            style.extend_right = extend_right;
            style
        };
        let anchors = [anchor(T0, 100.0), anchor(T0 + 60_000, 110.0)];
        let trend = Drawing::build(Tool::TrendLine, 1, &anchors, style(true, false)).unwrap();
        assert_eq!(
            PriceLine::from_drawing(&trend),
            Some(
                PriceLine::new(anchors[0], anchors[1], true, false)
                    .with_kind(PriceLineKind::TrendLine)
            )
        );
        let ray = Drawing::build(Tool::Ray, 2, &anchors, Tool::Ray.default_style()).unwrap();
        let line = PriceLine::from_drawing(&ray).unwrap();
        assert!(
            !line.extend_left && line.extend_right,
            "a ray runs on from b"
        );
        assert_eq!(line.kind, PriceLineKind::Ray);
        let extended = Drawing::build(
            Tool::ExtendedLine,
            3,
            &anchors,
            Tool::ExtendedLine.default_style(),
        )
        .unwrap();
        let line = PriceLine::from_drawing(&extended).unwrap();
        assert!(line.extend_left && line.extend_right);
        assert_eq!(line.kind, PriceLineKind::ExtendedLine);

        let horizontal = Drawing::build(
            Tool::HorizontalLine,
            4,
            &[anchor(T0, 100.0)],
            Tool::HorizontalLine.default_style(),
        )
        .unwrap();
        assert_eq!(PriceLine::from_drawing(&horizontal), None);
        let mut pane_ray = ray;
        pane_ray.set_pane(Some(7));
        assert_eq!(PriceLine::from_drawing(&pane_ray), None);
    }

    #[test]
    fn a_line_kind_round_trips_and_an_old_line_without_one_falls_back_to_price_line() {
        for (kind, title) in [
            (PriceLineKind::TrendLine, "Trend line"),
            (PriceLineKind::Ray, "Ray"),
            (PriceLineKind::ExtendedLine, "Extended line"),
            (PriceLineKind::Line, "Price line"),
        ] {
            let line = sloped(false, false).with_kind(kind);
            let json = serde_json::to_value(line).unwrap();
            assert_eq!(json["kind"], serde_json::to_value(kind).unwrap());
            assert_eq!(
                serde_json::from_value::<PriceLine>(json).unwrap(),
                line,
                "{kind:?}"
            );
            assert_eq!(kind.title(), title, "{kind:?}");
        }
        // Rows written before the kind field existed still decode, as a plain price line.
        let old = serde_json::json!({
            "a": {"time_ms": T0, "price": 100.0},
            "b": {"time_ms": T0 + 10_000, "price": 200.0},
            "extend_left": false,
            "extend_right": false
        });
        let line: PriceLine = serde_json::from_value(old).unwrap();
        assert_eq!(line.kind, PriceLineKind::Line);
        // A kind from a newer build is not silently mistaken for a known drawing.
        let future = serde_json::json!({
            "a": {"time_ms": T0, "price": 100.0},
            "b": {"time_ms": T0 + 10_000, "price": 200.0},
            "kind": "channel"
        });
        assert!(serde_json::from_value::<PriceLine>(future).is_err());
    }
}
