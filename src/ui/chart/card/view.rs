//! What a frame shows: the slice of the bars in view, the price range it is scaled to, and the
//! plot area under the header.

use super::frame;
use super::scripts;
use super::*;
use crate::model::chart::canvas::ChartMargins;
use crate::model::chart::kind::PriceSource;
use crate::model::chart::snapshot::framing::Base;
use crate::model::chart::viewport::zoom::{self, Selection, Slots};
use crate::model::chart::viewport::{BarWidths, HorizontalViewport, VerticalViewport};
use crate::ui::pine::geometry::{ShownLabel, ShownMarker, label_room, marker_room};
use degenview_market_core::market::bucket::Calendar;
use std::cell::RefCell;

/// What the two series of a projection count their bars on ([`ChartCard::clocks`]). They differ on
/// a price-based chart: its bars follow no clock, the market's candles do.
#[derive(Clone, Copy, Default)]
pub(super) struct Clocks {
    bars: Option<Calendar>,
    market: Option<Calendar>,
}

impl Clocks {
    /// That of the bars drawn.
    pub(super) fn bars(self) -> Option<Calendar> {
        self.bars
    }

    /// That of the market's own candles.
    pub(super) fn market(self) -> Option<Calendar> {
        self.market
    }
}

/// The geometry of the last frame, as a test needs it to aim a pointer.
#[cfg(test)]
#[derive(Clone, Copy)]
pub(super) struct Probe {
    pub(super) plot: Rect,
    pub(super) start: usize,
    pub(super) lead: f32,
    pub(super) slot_width: f32,
    pub(super) reference: Option<f64>,
    pub(super) minimum: f64,
    pub(super) maximum: f64,
}

/// The visible slice of the data and the scales that map it onto the plot.
pub(super) struct View {
    pub(super) start: usize,
    pub(super) end: usize,
    pub(super) scale: PriceScale,
    /// The width of an ordinary slot; see [`Self::slots`] for a bar's own.
    pub(super) slot_width: f32,
    pub(super) lead: f32,
    /// Uneven slots (Volume Candles).
    pub(super) widths: Option<Arc<BarWidths>>,
    /// The free slots kept past the newest bar.
    pub(super) reserved: usize,
    /// The market's money for one point of its price, for what a drawing works out.
    pub(super) point_value: f64,
    /// The script bars on screen: what every script value range is fitted to.
    pub(super) visible: VisibleBars,
}

/// What frames a view besides the data: the bars and prices the viewer chose, the free slots
/// past the newest bar and how far the overlay scripts reach. The live chart frames itself ([`ChartCard::framing`]); a
/// snapshot may be framed otherwise without touching the card.
#[derive(Clone, Copy)]
pub(super) struct Framing<'a> {
    pub(super) viewport: &'a ChartViewport,
    pub(super) extent: &'a OverlayExtent,
    /// The free slots past the newest bar. The viewport's offset counts from them, so a
    /// snapshot framed against a view's slots keeps them whatever it leaves out.
    pub(super) reserved: usize,
    /// An extended-hours price, which has to fit while the newest bar is on screen: an
    /// earnings move is the one most worth seeing, and the furthest from the candles.
    pub(super) extended: Option<f64>,
    /// A zoom on its way: what the plot shows at this frame of it. The fit (the prices
    /// the view reaches for) still reads the viewport, which is the zoom's destination.
    pub(super) eased: Option<Eased>,
    /// Autoscale counts the price alone (the fork's "Ignore indicator scale"): the values the
    /// overlays on this scale reach are left out of the range (their markers still ask for room,
    /// as they are still drawn).
    pub(super) ignore_indicators: bool,
}

/// One frame of a zoom's transition, drawn in place of the viewport's own window.
#[derive(Clone, Copy, Debug, PartialEq)]
pub(super) struct Eased {
    /// Slots across the plot, free slots past the newest bar included, and the right offset.
    pub(super) span: f64,
    pub(super) right_offset: f64,
    /// The prices the transition left, and how far it has got toward the fitted ones.
    pub(super) from_prices: PriceRange,
    pub(super) from_logarithmic: bool,
    pub(super) from_axis_width: f32,
    pub(super) progress: f64,
}

impl Eased {
    /// The axis column's width: it eases from the old width so a label gaining a digit does not
    /// move every bar in one frame. A card too narrow for it takes the final width at once.
    pub(super) fn axis_width(&self, width: f32, card: f32) -> f32 {
        let eased = egui::lerp(self.from_axis_width..=width, self.progress as f32);
        if eased.is_finite() && eased < card {
            eased
        } else {
            width
        }
    }
}

/// Everything that decides the fitted prices and window of a view, independent of the plot's
/// width (the axis width pass measures on a provisional plot of another width). Every field
/// `base_fit` reads has to be here: a view fitted from older inputs must never be reused.
#[derive(Clone, Copy, PartialEq)]
struct FitKey {
    candles: usize,
    candles_len: usize,
    chart_type: ChartType,
    viewport: ChartViewport,
    extent: usize,
    /// `OverlayExtent::fingerprint`: the extent's content, not only its address.
    extent_fingerprint: u64,
    reserved: usize,
    extended: Option<u64>,
    eased: Option<Eased>,
    ignore_indicators: bool,
    height: u32,
    mode: PriceScaleMode,
    inverted: bool,
    margins: ChartMargins,
    /// What a line, area, baseline or column chart follows (`ChartStyle::value_source`).
    value_source: PriceSource,
    /// The prediction-market lines fitted alongside the candles, and their replay cutoff.
    series: usize,
    series_len: usize,
    series_cutoff: Option<i64>,
}

/// What a view is fitted from before the plot's width is known. The width only enters the slot
/// width, the room markers and labels ask for, and the eased slot width; all of that is resolved
/// per plot rect from this, so the fit is worked out once a frame.
struct BaseFit {
    widths: Option<Arc<BarWidths>>,
    fit: Window,
    eased: Option<(Eased, Window)>,
    eased_reference: Option<f64>,
    low: f64,
    high: f64,
    logarithmic: bool,
    reference: Option<f64>,
    markers: Vec<ShownMarker>,
    labels: Vec<ShownLabel>,
    vertical: VerticalViewport,
    mode: PriceScaleMode,
    inverted: bool,
    margins: chart::canvas::ChartMargins,
    height: f32,
    slot_span: f32,
    reserved: usize,
    bars_len: usize,
    point_value: f64,
}

/// How many fitted views one frame may keep: the layout measures on a provisional plot, the
/// live view may be eased by a zoom, and both are wanted again by the paint passes of the same
/// frame. A few slots keep them from evicting one another while an epoch lasts.
const FIT_CACHE_SLOTS: usize = 3;

thread_local! {
    static FIT_CACHE: RefCell<Vec<(u64, FitKey, Arc<BaseFit>)>> =
        const { RefCell::new(Vec::new()) };
}

fn fit_cache_get(epoch: u64, key: &FitKey) -> Option<Arc<BaseFit>> {
    FIT_CACHE.with(|cache| {
        cache
            .borrow()
            .iter()
            .find(|(seen, seen_key, _)| *seen == epoch && seen_key == key)
            .map(|(_, _, base)| base.clone())
    })
}

fn fit_cache_put(epoch: u64, key: FitKey, base: Arc<BaseFit>) {
    FIT_CACHE.with(|cache| {
        let mut cache = cache.borrow_mut();
        if cache.first().is_some_and(|(seen, _, _)| *seen != epoch) {
            cache.clear();
        }
        if let Some((_, _, held)) = cache
            .iter_mut()
            .find(|(seen, seen_key, _)| *seen == epoch && *seen_key == key)
        {
            *held = base;
            return;
        }
        if cache.len() >= FIT_CACHE_SLOTS {
            cache.remove(0);
        }
        cache.push((epoch, key, base));
    });
}

/// Puts a fitted view onto `plot` at the width it has now.
fn resolve_view(base: &BaseFit, plot: Rect, top_inset: f32) -> View {
    let height = base.height;
    let fit_slot_width = plot.width() / base.slot_span;
    let markers = marker_room(base.markers.iter().copied(), fit_slot_width);
    let labels = label_room(base.labels.iter().copied(), fit_slot_width);
    let screen = |above: f32, below: f32| {
        let (above, below) = (f64::from(above / height), f64::from(below / height));
        if base.inverted {
            (below, above)
        } else {
            (above, below)
        }
    };
    let labels = screen(labels.above, labels.below);
    let room = (
        f64::from(markers.above / height).max(labels.0),
        f64::from(markers.below / height).max(labels.1),
    );
    let (minimum, maximum) =
        chart::canvas::price_range(base.low, base.high, base.margins, room, base.logarithmic);
    let fitted = base
        .vertical
        .resolve(PriceRange::new(minimum, maximum), base.logarithmic);
    let (window, slot_width, PriceRange { minimum, maximum }, reference) = match &base.eased {
        Some((eased, window)) => (
            *window,
            plot.width() / eased.span as f32,
            eased
                .from_prices
                .interpolate(fitted, eased.progress, base.logarithmic),
            base.eased_reference,
        ),
        None => (base.fit, fit_slot_width, fitted, base.reference),
    };
    View {
        start: window.start,
        end: window.end,
        scale: PriceScale {
            minimum,
            maximum,
            top: plot.top() + top_inset,
            height,
            logarithmic: base.logarithmic,
            inverted: base.inverted,
            mode: base.mode,
            reference,
        },
        slot_width,
        lead: window.lead,
        widths: base.widths.clone(),
        reserved: base.reserved,
        point_value: base.point_value,
        visible: VisibleBars::from_window(window, base.bars_len),
    }
}

/// Where a view's bars and prices lie on its plot, in points: what a rectangle drawn over the
/// plot is read against, and what a picture of the chart is framed by.
#[derive(Clone, Debug, PartialEq)]
pub struct ViewGeometry {
    /// The first bar drawn and one past the last.
    pub start: usize,
    pub end: usize,
    /// Slots between the plot's left edge and the first drawn bar's own slot.
    pub lead: f32,
    /// Points per ordinary bar slot.
    pub slot_width: f32,
    /// Uneven slots (Volume Candles).
    pub widths: Option<Arc<BarWidths>>,
    /// The prices at the bottom and top of the price scale.
    pub minimum: f64,
    pub maximum: f64,
    pub logarithmic: bool,
    /// Whether prices grow downward: `minimum` is then at the top of the scale.
    pub inverted: bool,
    pub plot: Rect,
    /// What the header covers of the plot's top: the price scale starts below it.
    pub top_inset: f32,
    /// The bars the chart holds, and the free slots kept past the newest.
    pub total: usize,
    pub reserved: usize,
}

impl ViewGeometry {
    pub(super) fn slots(&self) -> Slots {
        Slots {
            first: self.start as f64 - f64::from(self.lead),
            left: f64::from(self.plot.left()),
            width: f64::from(self.slot_width),
            widths: self.widths.clone(),
        }
    }

    pub(super) fn scale(&self) -> PriceScale {
        PriceScale {
            minimum: self.minimum,
            maximum: self.maximum,
            top: self.plot.top() + self.top_inset,
            height: (self.plot.height() - self.top_inset).max(1.0),
            logarithmic: self.logarithmic,
            inverted: self.inverted,
            mode: PriceScaleMode::Regular,
            reference: None,
        }
    }

    /// The prices between `selection`'s top and bottom, if it is tall enough to choose any and
    /// they can be drawn.
    pub(super) fn zoomed_prices(&self, selection: &Selection) -> Option<PriceRange> {
        let scale = self.scale();
        selection
            .spans_price()
            .then(|| {
                zoom::price_range(
                    scale.price(selection.top),
                    scale.price(selection.bottom),
                    self.logarithmic,
                )
            })
            .flatten()
    }

    /// The bars across `selection`, kept to a chart's own limits (what Zoom In shows). `None` for
    /// a rectangle too narrow to be a choice.
    pub(super) fn zoomed_bars(
        &self,
        selection: &Selection,
        shown: usize,
    ) -> Option<HorizontalViewport> {
        zoom::horizontal(selection, &self.slots(), self.total, self.reserved, shown)
    }

    /// The view as the Studio reframes it: where it starts, how many slots it spans across the
    /// plot, the prices it shows and the plot's size. Drawing the chart with
    /// `Framing::default().viewport(&base, plot)`, drawn with
    /// [`SnapshotFrame::exactly`](super::SnapshotFrame::exactly), shows what this shows.
    pub fn framing_base(&self) -> Base {
        let slots = f64::from(self.plot.width() / self.slot_width);
        let first = self.start as f64 - f64::from(self.lead);
        Base {
            start_bar_center: self.slots().units_at(first) + slots / 2.0,
            bars_in_view: slots,
            price: PriceRange::new(self.minimum, self.maximum),
            logarithmic: self.logarithmic,
            total_bars: self.total,
            reserved: self.reserved,
            plot: self.plot.size(),
            widths: self.widths.clone(),
        }
    }

    /// The viewport that shows exactly what `selection` (a rectangle on the plot) covers: the bars
    /// across it, however few, and the prices between its edges as a manual range (autoscale when
    /// it is too flat to choose any). Reads, never changes, the chart it was measured on. It
    /// reserves no slots: draw it with [`SnapshotFrame::exactly`](super::SnapshotFrame::exactly).
    pub fn viewport_for(&self, selection: &Selection) -> Option<ChartViewport> {
        let horizontal = zoom::portion(selection, &self.slots(), self.total)?;
        Some(ChartViewport {
            margin_folded: false,
            horizontal,
            vertical: VerticalViewport {
                manual: self.zoomed_prices(selection),
                ..VerticalViewport::default()
            },
        })
    }
}

impl View {
    /// How this view's bars lie across `plot`.
    pub(super) fn slots(&self, plot: Rect) -> Slots {
        Slots {
            first: self.start as f64 - f64::from(self.lead),
            left: f64::from(plot.left()),
            width: f64::from(self.slot_width),
            widths: self.widths.clone(),
        }
    }

    /// Where this view lies on `plot`.
    pub(super) fn geometry(&self, plot: Rect, total: usize) -> ViewGeometry {
        ViewGeometry {
            start: self.start,
            end: self.end,
            lead: self.lead,
            slot_width: self.slot_width,
            widths: self.widths.clone(),
            minimum: self.scale.minimum,
            maximum: self.scale.maximum,
            logarithmic: self.scale.logarithmic,
            inverted: self.scale.inverted,
            plot,
            top_inset: self.scale.top - plot.top(),
            total,
            reserved: self.reserved,
        }
    }

    pub(super) fn projection<'a>(
        &'a self,
        plot: Rect,
        bars: &'a [Kline],
        market: &'a [Kline],
        format: PriceFormat,
        clocks: Clocks,
        ctx: &egui::Context,
    ) -> Projection<'a> {
        self.projection_on(None, plot, &self.scale, format, bars, market, clocks, ctx)
    }

    /// Where this view lies on one plot: the price plot (`pane` is `None`, `scale` the view's own)
    /// or a script pane's, whose `scale` is the pane's own value scale.
    #[allow(clippy::too_many_arguments)]
    pub(super) fn projection_on<'a>(
        &'a self,
        pane: Option<u64>,
        plot: Rect,
        scale: &'a PriceScale,
        format: PriceFormat,
        bars: &'a [Kline],
        market: &'a [Kline],
        clocks: Clocks,
        ctx: &egui::Context,
    ) -> Projection<'a> {
        Projection {
            pane,
            plot,
            header_bottom: scale.top,
            pixels_per_point: ctx.pixels_per_point(),
            measure: TextMeasure::new(ctx),
            format,
            // A script pane's values are not the market's prices, so no contract sizes them.
            point_value: if pane.is_none() {
                self.point_value
            } else {
                1.0
            },
            scale,
            times: TimeIndex::new(bars, clocks.bars),
            market,
            market_clock: clocks.market,
            start: self.start,
            slot_width: self.slot_width,
            lead: self.lead,
            widths: self.widths.clone(),
            pane_format: None,
        }
    }
}

impl ChartCard {
    /// The uneven slots `bars` are drawn in as `chart_type`: those of Volume Candles, which
    /// follow each bar's volume. `None` for every other type, and without volume.
    pub(super) fn weigh(&self, bars: &[Kline], chart_type: ChartType) -> Option<Arc<BarWidths>> {
        (chart_type == ChartType::VolumeCandles)
            .then(|| self.width_cache.of(bars))
            .flatten()
    }

    /// [`Self::weigh`] as the chart is set now: for what measures the view outside the passes
    /// that are told the type they draw.
    pub(super) fn bar_widths(&self, bars: &[Kline]) -> Option<Arc<BarWidths>> {
        let chart_type = self.appearance.style.chart_type;
        self.market_volume
            .then(|| self.weigh(bars, chart_type))
            .flatten()
    }

    /// The clock the bars a frame draws follow; `None` for a price-based chart, a series whose
    /// times no grid tells (`DataSource::bar_clock`) and before a timeframe is set.
    pub(super) fn bar_calendar(
        &self,
        chart_type: ChartType,
        (symbol, source): (&str, DataSource),
    ) -> Option<Calendar> {
        let timeframe = self.timeframe?;
        source.bar_clock(symbol)?;
        let grid = self.grid(symbol, source);
        chart_type
            .is_time_based()
            .then_some(Calendar { grid, timeframe })
    }

    /// The calendar the bars this card draws of `market` follow, if one does.
    pub fn calendar(&self, market: (&str, DataSource)) -> Option<Calendar> {
        self.bar_calendar(self.plotted_type(market.1), market)
    }

    /// The clocks of the bars a frame draws as `chart_type` and of the market's own candles.
    pub(super) fn clocks(&self, chart_type: ChartType, market: (&str, DataSource)) -> Clocks {
        Clocks {
            bars: self.bar_calendar(chart_type, market),
            market: self.bar_calendar(ChartType::Candles, market),
        }
    }

    /// Whether the header has a cross that asks to remove the chart.
    pub fn set_closable(&mut self, closable: bool) {
        self.closable = closable;
    }

    /// Tells the card how much of the plot's top the header covers (zero when there is none). The
    /// plot reaches the card's top edge; the price scale starts below the header.
    pub fn set_top_inset(&mut self, inset: f32) {
        self.top_inset = inset.max(0.0);
    }

    /// `plot` less the part the header covers: what top-anchored readouts and tags are placed in.
    pub(in crate::ui) fn below_header(&self, plot: Rect) -> Rect {
        Rect::from_min_max(
            Pos2::new(plot.min.x, (plot.min.y + self.top_inset).min(plot.max.y)),
            plot.max,
        )
    }

    /// The live chart's own framing: its viewport and the extent its scripts last reached.
    pub(super) fn framing(&self) -> Framing<'_> {
        Framing {
            viewport: &self.viewport,
            extent: &self.script_extent,
            reserved: self.reserved_slots(),
            extended: self.shown_extended_quote().map(|extended| extended.price),
            eased: None,
            ignore_indicators: self.ignore_indicator_scale,
        }
    }

    /// Visible range and price scale for `framing`'s pan/zoom, if anything is shown, on the
    /// card's own scale orientation.
    pub(super) fn view(
        &self,
        framing: Framing,
        candles: &[Kline],
        plot: (Rect, f32),
        mode: PriceScaleMode,
        chart_type: ChartType,
    ) -> Option<View> {
        self.view_with(
            framing,
            candles,
            plot,
            (mode, self.scale_inverted),
            chart_type,
        )
    }

    /// [`Self::view`] with the scale's orientation given: a picture of the chart reads the
    /// chart's, which may not be the one this card was last told.
    pub(super) fn view_with(
        &self,
        framing: Framing,
        candles: &[Kline],
        (plot, top_inset): (Rect, f32),
        (mode, inverted): (PriceScaleMode, bool),
        chart_type: ChartType,
    ) -> Option<View> {
        let height = (plot.height() - top_inset).max(1.0);
        let epoch = crate::ui::pine::geometry::frame_epoch();
        let mut key = None;
        if let Some(epoch) = epoch {
            let candidate = FitKey {
                candles: candles.as_ptr() as usize,
                candles_len: candles.len(),
                chart_type,
                viewport: *framing.viewport,
                extent: framing.extent as *const OverlayExtent as usize,
                extent_fingerprint: framing.extent.fingerprint(),
                reserved: framing.reserved,
                extended: framing.extended.map(|value| value.to_bits()),
                eased: framing.eased,
                ignore_indicators: framing.ignore_indicators,
                height: height.to_bits(),
                mode,
                inverted,
                margins: self.appearance.canvas.margins,
                value_source: self.appearance.style.value_source(),
                series: self.series.as_ptr() as usize,
                series_len: self.series.len(),
                series_cutoff: self.series_cutoff,
            };
            if let Some(base) = fit_cache_get(epoch, &candidate) {
                return Some(resolve_view(&base, plot, top_inset));
            }
            key = Some(candidate);
        }
        let base =
            Arc::new(self.base_fit(framing, candles, (mode, inverted), chart_type, height)?);
        if let (Some(epoch), Some(key)) = (epoch, key) {
            fit_cache_put(epoch, key, base.clone());
        }
        Some(resolve_view(&base, plot, top_inset))
    }

    /// The part of a view that does not depend on the plot's width: everything the scale is
    /// fitted to.
    fn base_fit(
        &self,
        framing: Framing,
        candles: &[Kline],
        (mode, inverted): (PriceScaleMode, bool),
        chart_type: ChartType,
        height: f32,
    ) -> Option<BaseFit> {
        crate::perf::count("view_with", 1);
        let widths = self.weigh(candles, chart_type);
        // What the viewport asks for decides the prices; a zoom in motion only moves what is drawn.
        let fit = self.window(framing, candles.len(), widths.as_deref());
        let (start, end) = (fit.start, fit.end);
        let shown = &candles[start..end];
        if shown.is_empty() {
            return None;
        }
        crate::perf::count("view_bars", shown.len() as u64);
        let (mut low, mut high) = self.value_range(shown, chart_type);
        if low > high {
            (low, high) = (0.0, 1.0);
        }
        // Every line has to fit, not only the first choice the candles come from.
        let (from, to) = (shown[0].open_time, shown[shown.len() - 1].open_time);
        for line in &self.series {
            for candle in self
                .series_points(line)
                .filter(|candle| (from..=to).contains(&candle.open_time))
            {
                low = low.min(candle.low);
                high = high.max(candle.high);
            }
        }
        // The marked high and low stand within the scale, a line chart's wicks included.
        let canvas = &self.appearance.canvas;
        if (canvas.high_low_label || canvas.high_low_line)
            && let Some((bottom, top)) = self.high_low(shown)
        {
            low = low.min(bottom);
            high = high.max(top);
        }
        if end == candles.len()
            && let Some(price) = framing.extended
        {
            low = low.min(price);
            high = high.max(price);
        }
        // So do the comparison lines drawn on the chart's own scale, rebased as they will be drawn.
        // With the fork's "Ignore indicator scale" on, only the price counts: the overlays on this
        // scale, compared markets and Pine scripts alike, are left out of the range and clipped
        // instead. Their markers still ask for the room a marker needs, as they are still drawn; a
        // script with `scale = scale.none` already has a hidden scale of its own and is never here.
        let reference = chart::price_scale::reference_from(shown[0].close);
        if !framing.ignore_indicators
            && let Some((from, to)) = self
                .overlay_frame(candles, start, end, chart_type, reference)
                .extent(mode.is_logarithmic())
        {
            low = low.min(from);
            high = high.max(to);
        }
        // Whatever an overlay script draws has to fit too. With the fork's "Ignore indicator
        // scale" on, its values are left out of the range while its markers and labels still ask
        // for room (they are still drawn), and a script far from the price is drawn off the scale.
        if !framing.ignore_indicators {
            for value in &framing.extent.values {
                low = low.min(*value);
                high = high.max(*value);
            }
        }
        // A logarithm takes no price at or below zero. Such a view is drawn linear, the mode
        // staying chosen so the log scale comes back with the data.
        let logarithmic = mode.is_logarithmic() && chart::price_scale::can_draw_logarithmic(low);
        let slot_span = (framing.viewport.horizontal.visible + framing.reserved) as f32;
        let margins = {
            let margins = self.appearance.canvas.margins;
            if inverted {
                chart::canvas::ChartMargins {
                    top: margins.bottom,
                    bottom: margins.top,
                    ..margins
                }
            } else {
                margins
            }
        };
        // A transition from a log axis to a linear one (a bar at or below zero came into the
        // window or left it) has no common space to ease in: the new view is drawn at once.
        let eased = framing
            .eased
            .filter(|eased| eased.from_logarithmic == logarithmic)
            .and_then(|eased| {
                let window = chart::canvas::window_for_span(
                    candles.len(),
                    eased.span,
                    eased.right_offset,
                    framing.reserved,
                    widths.as_deref(),
                );
                (window.start < window.end).then_some((eased, window))
            });
        let eased_reference = eased.as_ref().and_then(|(_, window)| {
            chart::price_scale::reference_from(candles[window.start].close)
        });
        Some(BaseFit {
            widths,
            fit,
            eased,
            eased_reference,
            low,
            high,
            logarithmic,
            reference,
            markers: framing.extent.markers.clone(),
            labels: framing.extent.labels.clone(),
            vertical: framing.viewport.vertical,
            mode,
            inverted,
            margins,
            height,
            slot_span,
            reserved: framing.reserved,
            bars_len: candles.len(),
            point_value: self.money_point_value,
        })
    }

    /// The open times of the first and last candle the plot shows: what `chart.left_visible_bar_time`
    /// and `chart.right_visible_bar_time` read. A run that reads them is given this range.
    pub(crate) fn visible_open_range(&self, candles: &[Kline]) -> Option<(i64, i64)> {
        crate::perf::count("visible_open_range", 1);
        let widths = self.bar_widths(candles);
        let window = self.window(self.framing(), candles.len(), widths.as_deref());
        candles
            .get(window.start..window.end)
            .and_then(|visible| Some((visible.first()?.open_time, visible.last()?.open_time)))
    }

    /// The bars the plot shows out of `len`, and where they sit in its slots.
    fn window(&self, framing: Framing, len: usize, widths: Option<&BarWidths>) -> Window {
        chart::canvas::visible_window_of(
            len,
            framing.viewport.horizontal.visible,
            framing.viewport.horizontal.right_offset,
            framing.reserved,
            widths,
        )
    }

    /// The prices the main series spans over `shown`, which the scale has to reach. Only what is
    /// drawn counts: a line chart follows its one value, not the bars' wicks.
    pub(super) fn value_range(&self, shown: &[Kline], chart_type: ChartType) -> (f64, f64) {
        let style = &self.appearance.style;
        let reach = |value: fn(&Kline) -> f64| {
            shown
                .iter()
                .map(value)
                .filter(|value| value.is_finite())
                .fold((f64::MAX, f64::MIN), |(low, high), value| {
                    (low.min(value), high.max(value))
                })
        };
        match chart_type.data_class() {
            DataClass::StandardLine => match chart_type {
                ChartType::HlcArea => {
                    let (low, _) = reach(|bar| bar.low);
                    let (_, high) = reach(|bar| bar.high);
                    (low, high)
                }
                _ => {
                    let source = style.value_source();
                    shown
                        .iter()
                        .map(|bar| source.value(bar))
                        .filter(|value| value.is_finite())
                        .fold((f64::MAX, f64::MIN), |(low, high), value| {
                            (low.min(value), high.max(value))
                        })
                }
            },
            // The wicks are drawn to the open and close when a bar's own high and low stop short.
            _ => shown
                .iter()
                .map(|bar| chart::look::drawn_extremes(bar.open, bar.high, bar.low, bar.close))
                .filter(|(high, low)| high.is_finite() && low.is_finite())
                .fold((f64::MAX, f64::MIN), |(low, high), drawn| {
                    (low.min(drawn.1), high.max(drawn.0))
                }),
        }
    }

    /// The lowest and highest prices that "High and low" marks over the bars `shown`: a market's
    /// wicks whatever the chart type draws, as on TradingView, and every line's on a chart of
    /// several choices. `None` when no bar has a price.
    pub(super) fn high_low(&self, shown: &[Kline]) -> Option<(f64, f64)> {
        let (from, to) = (shown.first()?.open_time, shown.last()?.open_time);
        let lines = self
            .series
            .iter()
            .flat_map(|line| self.series_points(line))
            .filter(|bar| (from..=to).contains(&bar.open_time));
        let bars: &[Kline] = if self.series.is_empty() { shown } else { &[] };
        // `min` and `max` pass over a bar with no price.
        let (low, high) = bars
            .iter()
            .chain(lines)
            .fold((f64::NAN, f64::NAN), |(low, high), bar| {
                (f64::min(low, bar.low), f64::max(high, bar.high))
            });
        (low.is_finite() && high.is_finite()).then_some((low, high))
    }

    /// The width of one ordinary candle slot: the plot shared by the visible candles and the free slots an
    /// overlay script reserves past the last one.
    pub(super) fn slot_width(&self, framing: Framing, plot: Rect) -> f32 {
        plot.width() / (framing.viewport.horizontal.visible + framing.reserved) as f32
    }

    /// Back to the newest bars at the natural scale, autoscale on.
    pub fn reset_view(&mut self) {
        self.viewport.reset();
        self.pin_prices_on_draw = false;
        self.pane_vertical.clear();
        self.pin_panes_on_draw.clear();
        self.pane_auto_ranges.clear();
        self.reset_pane_scales();
        self.gesture = None;
        self.newest_bar = None;
        self.forget_zoom_history();
    }

    /// A timeframe change is another view of the same market: the time axis goes back to the
    /// newest bars at the default count, while the price axis keeps what the user chose (its
    /// manual range and its stretch). A market still waiting to pin its range keeps that wait
    /// for its first valid frame.
    pub fn reset_view_for_timeframe(&mut self) {
        self.viewport.horizontal = HorizontalViewport::default();
        self.gesture = None;
        self.newest_bar = None;
        self.forget_zoom_history();
    }

    /// A market change keeps the price axis' mode (Auto on or off, its stretch) but never the old
    /// market's absolute price range: those prices may leave the new market off screen. Auto on
    /// stays on; a stretch keeps fitting the new data with it; a range the user held (Auto off)
    /// is dropped and pinned again to the new market's first drawn frame.
    pub fn reset_view_for_market(&mut self) {
        let pin = self.viewport.vertical.manual.is_some() || self.pin_prices_on_draw;
        let pane_pins: std::collections::BTreeSet<u64> = self
            .pane_vertical
            .iter()
            .filter_map(|(id, viewport)| viewport.manual.is_some().then_some(*id))
            .chain(self.pin_panes_on_draw.iter().copied())
            .collect();
        self.viewport.horizontal = HorizontalViewport::default();
        self.viewport.vertical.manual = None;
        self.pin_prices_on_draw = pin;
        self.pane_vertical.clear();
        self.pin_panes_on_draw = pane_pins;
        self.pane_auto_ranges.clear();
        // The old market's remembered pane scales (for hidden scripts) would pin its range on
        // the new market's first frame.
        self.pane_scales.clear();
        self.gesture = None;
        self.newest_bar = None;
        self.forget_zoom_history();
    }

    /// Pins the range `view` showed as the manual range when a market change left Auto off while
    /// its old range was dropped. Does nothing until a frame has a valid range; a range placed
    /// since is kept and ends the wait.
    pub(super) fn pin_prices_on_drawn_frame(&mut self, view: &View) {
        if !self.pin_prices_on_draw {
            return;
        }
        if self.viewport.vertical.manual.is_some() {
            self.pin_prices_on_draw = false;
            return;
        }
        let range = PriceRange::new(view.scale.minimum, view.scale.maximum);
        if !range.is_valid(view.scale.logarithmic) {
            return;
        }
        self.viewport.vertical.manual = Some(range);
        self.pin_prices_on_draw = false;
    }

    /// Pins each script pane that a market change left with Auto off to the automatic range its
    /// new market's first drawn frame fits, as [`Self::pin_prices_on_drawn_frame`] does for the
    /// price chart. A pane the frame did not draw keeps waiting, and one where the user already
    /// placed a range ends its wait without being overwritten.
    pub(super) fn pin_panes_on_drawn_frame(&mut self, layout: &frame::FrameLayout, view: &View) {
        if self.pin_panes_on_draw.is_empty() {
            return;
        }
        let shown = &layout.bars[view.start..view.end];
        let mut pinned = Vec::new();
        for ((id, pine), pane_rect) in layout.pane_outputs.iter().zip(&layout.pane_rects) {
            if !self.pin_panes_on_draw.contains(id) {
                continue;
            }
            if self
                .pane_vertical
                .get(id)
                .is_some_and(|viewport| viewport.manual.is_some())
            {
                pinned.push(*id);
                continue;
            }
            // A pane whose script has not run for the new market yet gets an empty placeholder:
            // its placeholder `(0, 1)` range must not be pinned, so keep waiting for real output.
            if !self.pane_can_scale(*id, pine, view.visible, shown, *pane_rect) {
                continue;
            }
            let plot = scripts::pane_plot(layout.plot, *pane_rect);
            let range = scripts::pane_auto_range(
                pine,
                view.visible,
                shown,
                plot.height(),
                view.slot_width,
                self.pane_zoom(*id),
            );
            if range.is_valid(false) {
                self.pane_vertical.insert(
                    *id,
                    PaneViewport {
                        manual: Some(range),
                    },
                );
                // The placed range now holds the pane; a legacy stretch would duplicate it.
                self.clear_pane_zoom(*id);
                pinned.push(*id);
            }
        }
        for id in pinned {
            self.pin_panes_on_draw.remove(&id);
        }
    }

    /// [`Self::reset_view`] as the user asks for it outside the chart's own draw (the menu row,
    /// the shortcut): linked charts follow it, as they follow the Reset button. A market or
    /// timeframe change is not the user's navigation and calls its own reset.
    pub fn reset_view_for_user(&mut self) {
        self.scroll_from.get_or_insert(self.viewport.horizontal);
        self.reset_view();
    }

    /// Scrolls to the newest bar and keeps the zoom and the price range, as TradingView's
    /// "Scroll to the most recent bar" does.
    pub(super) fn scroll_to_latest(&mut self) {
        self.viewport.horizontal.follow_latest();
        self.viewport.margin_folded = false;
        self.gesture = None;
    }

    /// [`Self::scroll_to_latest`] as the user asks for it outside the chart's own draw (the
    /// shortcut): linked charts follow it, as they follow [`Self::reset_view_for_user`].
    pub fn scroll_to_latest_for_user(&mut self) {
        self.scroll_from.get_or_insert(self.viewport.horizontal);
        self.scroll_to_latest();
    }

    /// Whether the newest bar is out of view, so a way back to it is worth showing.
    pub(super) fn latest_is_away(&self) -> bool {
        !self.viewport.horizontal.shows_newest(self.reserved_slots())
    }

    /// Drops a drawing being placed or moved, and the Demonstration marks: their anchors belong
    /// to the market that was shown.
    pub fn abort_drawing(&mut self) {
        self.layer.abandon();
        self.demo.clear();
        self.event_pin = None;
        self.event_hits.clear();
    }

    /// Whether the price axis follows the bars on screen (no range placed by dragging).
    #[cfg(test)]
    pub(crate) fn prices_are_autoscaled(&self) -> bool {
        self.viewport.vertical.manual.is_none() && !self.pin_prices_on_draw
    }

    /// Turns autoscale ("Auto") on or off from the price-axis menu. On keeps the axis stretch
    /// (`zoom`) and follows the data again, unlike [`Self::reset_price_scale`], which returns the
    /// stretch as well. Off holds the range drawn at the last frame in place: the scale stops
    /// following the bars until Auto is turned back on, and a drag of the body moves that range.
    #[cfg(test)]
    pub(crate) fn set_price_auto(&mut self, on: bool) {
        if on {
            self.viewport.vertical.manual = None;
            self.pin_prices_on_draw = false;
            return;
        }
        if self.viewport.vertical.manual.is_some() || self.pin_prices_on_draw {
            return;
        }
        // The last frame's range is what the user sees, margins and axis stretch included: it is
        // what a drag of the chart would have left. Before a frame is drawn there is nothing to
        // hold, and Auto stays on.
        if let Some(view) = &self.drawn {
            let range = PriceRange::new(view.minimum, view.maximum);
            if range.is_valid(view.logarithmic) {
                self.viewport.vertical.manual = Some(range);
            }
        }
    }

    /// Places the price range as turning Auto off does.
    #[cfg(test)]
    pub(crate) fn place_prices_for_test(&mut self, minimum: f64, maximum: f64) {
        self.viewport.vertical.manual = Some(crate::model::chart::viewport::PriceRange::new(
            minimum, maximum,
        ));
    }

    /// Whether the price axis fits the data to the screen: no range placed by dragging and no
    /// stretch, so the range is the automatic one. TradingView's checked "Auto".
    pub fn prices_fit_screen(&self) -> bool {
        self.viewport.vertical.is_default() && !self.pin_prices_on_draw
    }

    /// Price scale back to autoscale at the natural zoom, leaving the time window where it is.
    pub fn reset_price_scale(&mut self) {
        self.viewport.vertical.reset();
        self.pin_prices_on_draw = false;
    }

    /// TradingView's "Auto": fitting the data to the screen turns it off by pinning the range as
    /// drawn, and a pinned or stretched range turns it back on. Before the first frame there is
    /// no range to pin, so the scale stays automatic.
    pub fn toggle_price_autoscale(&mut self) {
        if !self.prices_fit_screen() {
            self.reset_price_scale();
        } else if let Some(shown) = self.drawn.as_ref() {
            self.viewport.vertical.manual = Some(PriceRange::new(shown.minimum, shown.maximum));
        }
    }
}
