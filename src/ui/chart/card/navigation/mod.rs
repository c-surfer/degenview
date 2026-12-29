//! Pointer and button navigation of one chart.
//!
//! Every gesture edits `ChartCard::viewport` (see [`crate::model::chart::viewport`]) and nothing else, so
//! the series, grid, indicators, Pine visuals, drawings and crosshair all follow from the same
//! numbers. Which gesture a press starts is decided by where it lands: the plot pans the chart,
//! the price axis stretches the price range, the time axis stretches the bars, and a script pane
//! pans through time with the main chart.

mod motion;
mod wheel;

pub(super) use motion::WheelZoom;

use std::sync::Arc;

use super::ChartCard;
use super::scripts::PaneAxis;
use crate::model::chart::viewport::{
    BarAxis, BarWidths, ChartViewport, HorizontalViewport, MIN_VISIBLE, PanGesture, PaneViewport,
    PriceRange, VerticalViewport, ZOOM_LIMITS,
};
use crate::ui::chart::buttons::NavAction;
use degenview_market_core::Kline;
use eframe::egui::{self, CursorIcon, Pos2, Rect, Response};

/// How the price axis drag maps points to a stretch: this many points double or halve the range.
const AXIS_POINTS_PER_DOUBLING: f32 = 120.0;
/// The same for the time axis.
const TIME_POINTS_PER_DOUBLING: f32 = 160.0;

/// Where a pointer is on the chart.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Region {
    /// The candles' plot.
    Plot,
    /// The price labels right of the plot.
    PriceAxis,
    /// The time labels under the plot.
    TimeAxis,
    /// A script pane under the main chart: it shares the time axis, not the price scale.
    Pane,
    /// The value axis column on the right of the script pane `id`: it stretches that pane's own
    /// value range, not the main price scale.
    PaneAxis(u64),
    /// The corner between the axes and anywhere else.
    Elsewhere,
}

/// What a script pane's value axis needs to answer a gesture: the pane's value plot and the range
/// it shows now, which the first stretch turns into the manual one. `None` while the pane has no
/// readable scale (folded, squeezed, or a script with nothing to scale).
#[derive(Clone, Copy, Debug)]
pub(super) struct PaneAxisRegion {
    pub plot: Rect,
    pub shown: PriceRange,
}

/// A script pane as the pointer sees it.
#[derive(Clone, Copy, Debug)]
pub(super) struct PaneRegion {
    pub id: u64,
    pub rect: Rect,
    pub axis: Option<PaneAxisRegion>,
}

/// The rects that decide a press's [`Region`].
#[derive(Clone, Debug)]
pub(super) struct Regions {
    pub plot: Rect,
    /// The main chart down to the bottom of its time axis.
    pub main: Rect,
    /// The whole chart, panes included.
    pub chart: Rect,
    /// The script panes, top to bottom, with their value axes where they have one.
    pub panes: Vec<PaneRegion>,
}

impl Regions {
    pub fn of(&self, point: Pos2) -> Region {
        if self.plot.contains(point) {
            Region::Plot
        } else if !self.chart.contains(point) {
            Region::Elsewhere
        } else if let Some(pane) = self.panes.iter().find(|pane| pane.rect.contains(point)) {
            if point.x > self.plot.right() && pane.axis.is_some() {
                Region::PaneAxis(pane.id)
            } else {
                Region::Pane
            }
        } else if point.y >= self.main.bottom() {
            Region::Pane
        } else if point.x > self.plot.right() && point.y <= self.plot.bottom() {
            Region::PriceAxis
        } else if point.y > self.plot.bottom() && point.x <= self.plot.right() {
            Region::TimeAxis
        } else {
            Region::Elsewhere
        }
    }

    pub fn pane_axis(&self, id: u64) -> Option<PaneAxisRegion> {
        self.panes
            .iter()
            .find(|pane| pane.id == id)
            .and_then(|pane| pane.axis)
    }
}

/// What a press that became a drag is doing.
pub(super) enum Kind {
    /// Dragging the chart; `vertical` is false in a pane, which has no price scale to move.
    Pan { drag: PanGesture, vertical: bool },
    /// Dragging the price axis; `shown` is the range on screen when the gesture began, which the
    /// first stretch turns into the manual range (Auto off), and `origin` the vertical view it
    /// measures from.
    PriceAxis {
        origin: VerticalViewport,
        shown: PriceRange,
    },
    /// Dragging a script pane's value axis; `pane` is its instance id, `shown` the range drawn
    /// when the gesture began, and `origin` the pane's own vertical view.
    PaneAxis {
        pane: u64,
        origin: PaneViewport,
        shown: PriceRange,
        /// The pane's stretch when the press found it, restored on Escape.
        origin_zoom: f64,
    },
    /// Dragging the time axis.
    TimeAxis { origin_visible: usize },
}

/// The drag in progress, with the view to return to if it is cancelled.
pub(super) struct ActiveGesture {
    kind: Kind,
    start: ChartViewport,
    /// For a gesture on a script pane's value axis: the pane and its view when the press found
    /// it, restored with the main viewport on Escape.
    start_pane: Option<(u64, PaneViewport)>,
    /// The pane and its stretch (at the press) for a pane-axis drag, restored on Escape.
    start_pane_zoom: Option<(u64, Option<f64>)>,
    /// Escape was pressed: the drag is ignored until the button comes up.
    cancelled: bool,
}

impl ActiveGesture {
    /// `bars` arrived after the newest one: what the drag measures from moves with the view.
    fn arrived(&mut self, bars: f64) {
        self.start.horizontal.right_offset += bars;
        if let Kind::Pan { drag, .. } = &mut self.kind {
            drag.arrived(bars);
        }
    }
}

/// What the card gives a frame of input handling beyond the response.
pub(super) struct Navigation<'a> {
    pub regions: &'a Regions,
    /// The script panes whose axis can be stretched.
    pub panes: Vec<PaneAxis>,
    /// The price range the axis shows now, if the main chart has one.
    pub shown: Option<PriceRange>,
    pub total: usize,
    pub slot_width: f32,
    /// Uneven slots (Volume Candles).
    pub widths: Option<Arc<BarWidths>>,
    /// The free slots past the newest bar that share the plot with the bars shown.
    pub reserved: usize,
    /// The height the price scale spans: the plot's, less the part the header covers.
    pub scale_height: f32,
    pub logarithmic: bool,
    /// Whether prices grow downward: dragging the chart up then moves toward lower prices.
    pub inverted: bool,
    /// Whether a drawing gesture owns the drag.
    pub drawing_claims: bool,
    /// A click on the chart answers a script's point.
    pub picking: bool,
    pub response: &'a Response,
}

/// The system pointer a plot shows for a cursor mode. The arrow is the platform's own, so nothing
/// is set for it.
fn plot_pointer(shape: crate::model::PointerShape) -> Option<CursorIcon> {
    use crate::model::PointerShape;
    match shape {
        PointerShape::Crosshair => Some(CursorIcon::Crosshair),
        PointerShape::Arrow => None,
        PointerShape::Hidden => Some(CursorIcon::None),
    }
}

impl Navigation<'_> {
    /// The pane whose axis `point` is on.
    fn pane_axis(&self, point: Pos2) -> Option<&PaneAxis> {
        match self.regions.of(point) {
            Region::PaneAxis(id) => self
                .panes
                .iter()
                .find(|pane| pane.id == id && pane.rect.contains(point)),
            _ => None,
        }
    }

    /// What a horizontal limit or move is measured over.
    fn bar_axis(&self) -> BarAxis<'_> {
        BarAxis::new(self.total, self.reserved, self.widths.as_deref())
    }
}

impl ChartCard {
    /// Applies one frame of wheel, trackpad and drag input to the viewport. Returns whether an
    /// Escape press was spent cancelling a drag, so nothing else answers it too.
    pub(super) fn handle_input(&mut self, ui: &egui::Ui, nav: &Navigation<'_>) -> bool {
        let response = nav.response;
        let primary = egui::PointerButton::Primary;

        // A drag that lost its button (focus left the window, the pointer was released outside
        // it) must not stay half-alive.
        if self.gesture.is_some() && !ui.input(|input| input.pointer.primary_down()) {
            self.gesture = None;
        }

        // A row of the legend takes presses from the plot, not the wheel.
        let wheeled = response.hovered() || self.legend_has_pointer(ui.ctx());
        if wheeled && !self.snapshot_select {
            self.scroll_and_zoom(ui, nav);
        }

        if response.drag_started_by(primary)
            && !nav.drawing_claims
            && let Some(origin) = ui.input(|input| input.pointer.press_origin())
        {
            self.begin_gesture(nav, nav.regions.of(origin));
        }

        let escaped = self
            .gesture
            .as_ref()
            .is_some_and(|active| !active.cancelled)
            && ui.input(|input| input.key_pressed(egui::Key::Escape));
        if escaped {
            self.cancel_gesture();
        }

        if response.dragged_by(primary)
            && let Some(total) = response.total_drag_delta()
        {
            self.update_gesture(nav, (total.x, total.y));
        }
        if response.drag_stopped_by(primary) {
            self.gesture = None;
        }

        self.viewport.horizontal.clamp(nav.bar_axis());
        self.set_cursor(ui, nav);
        escaped
    }

    /// TradingView's rule (Lightweight Charts' `shiftVisibleRangeOnNewBar`): a bar that arrives
    /// while the previous newest bar is on screen keeps the offset, so the chart slides left by a
    /// slot and the new bar appears where the newest one was, wherever the user has scrolled to.
    /// Only a chart whose newest bar is already out of view is held on its bars: the offset counts
    /// from the newest bar, so it grows by what arrived. Older bars loading need no such care: the
    /// offset never counted them.
    pub(super) fn keep_view_on_its_bars(&mut self, bars: &[Kline]) {
        let newest = bars.last().map(|bar| bar.open_time);
        if let (Some(previous), Some(_)) = (self.newest_bar, newest)
            && let Ok(index) = bars.binary_search_by_key(&previous, |bar| bar.open_time)
        {
            let arrived = (bars.len() - 1 - index) as f64;
            if arrived > 0.0 {
                // Counted for every view, shown or stored: a stored one is translated by it.
                self.arrivals += arrived as u64;
                if !self.viewport.horizontal.shows_newest(self.reserved_slots()) {
                    self.viewport.horizontal.right_offset += arrived;
                    if let Some(zoom) = self.wheel_zoom.as_mut() {
                        zoom.arrived(arrived);
                    }
                    if let Some(active) = self.gesture.as_mut() {
                        active.arrived(arrived);
                    }
                }
            }
        }
        self.newest_bar = newest;
    }

    /// The wheel zooms the bars about the right edge; Ctrl/⌘ with the wheel, and a pinch, zoom
    /// them about the pointer; either over the price axis stretches the price range. A sideways
    /// swipe scrolls through time.
    fn scroll_and_zoom(&mut self, ui: &egui::Ui, nav: &Navigation<'_>) {
        let zoom_modifier = ui
            .ctx()
            .options(|options| options.input_options.zoom_modifier);
        let (scroll, wheel, pinch) = ui.input(|input| {
            (
                input.smooth_scroll_delta,
                wheel::steps(
                    &input.events,
                    zoom_modifier,
                    crate::service::system::mouse::wheel_line_pixels,
                ),
                wheel::pinch(input),
            )
        });
        let pointer = nav
            .response
            .hover_pos()
            .or_else(|| ui.ctx().pointer_latest_pos());
        let on_price_axis = nav.shown.is_some()
            && pointer.is_some_and(|point| nav.regions.of(point) == Region::PriceAxis);
        let on_pane_axis = pointer.and_then(|point| match nav.regions.of(point) {
            Region::PaneAxis(id) => nav.regions.pane_axis(id).map(|axis| (id, axis, point)),
            _ => None,
        });
        if scroll.x.abs() > scroll.y.abs() {
            // Swiping right moves the chart right, as dragging does.
            let horizontal = &mut self.viewport.horizontal;
            horizontal.pan(
                horizontal.right_offset,
                scroll.x,
                nav.slot_width.max(1.0),
                nav.bar_axis(),
            );
        }
        // Keep raw notches separate for the speed and clamp rules. Only the transition to
        // their combined destination is smoothed.
        let before = self.viewport.horizontal;
        for step in wheel {
            if let Some(point) = pointer.filter(|_| on_price_axis) {
                let plot = nav.regions.plot;
                let factor =
                    wheel::price_factor(step.pixels, plot.bottom() - point.y, plot.height());
                self.stretch_prices(factor, nav);
            } else if let Some((id, axis, point)) = on_pane_axis {
                let factor = wheel::price_factor(
                    step.pixels,
                    axis.plot.bottom() - point.y,
                    axis.plot.height(),
                );
                self.stretch_pane(id, factor, axis.shown);
            } else {
                let anchor = if step.about_pointer {
                    self.pointer_anchor(pointer, nav)
                } else {
                    1.0
                };
                self.zoom_by(wheel::time_factor(step.pixels), anchor, nav);
            }
        }
        if self.viewport.horizontal != before && ui.style().animation_time > 0.0 {
            self.start_wheel_zoom(ui, nav, before);
        }
        // A pinch spreading the fingers (above 1) shows fewer bars.
        if pinch.is_finite() && pinch > 0.0 && pinch != 1.0 {
            self.wheel_zoom = None;
            let factor = f64::from((1.0 / pinch).clamp(0.5, 2.0));
            if on_price_axis {
                self.stretch_prices(factor, nav);
            } else if let Some((id, axis, _)) = on_pane_axis {
                self.stretch_pane(id, factor, axis.shown);
            } else {
                self.zoom_by(factor, self.pointer_anchor(pointer, nav), nav);
            }
        }
    }

    /// Where the pointer is across the plot, 0 at its left edge and 1 at its right; off the plot
    /// the right edge.
    fn pointer_anchor(&self, pointer: Option<Pos2>, nav: &Navigation<'_>) -> f64 {
        let plot = nav.regions.plot;
        pointer.map_or(1.0, |point| {
            f64::from((point.x - plot.left()) / plot.width().max(1.0))
        })
    }

    /// Shows `factor` times the bars, the slot at `anchor` (a fraction of the plot's width)
    /// staying where it is.
    fn zoom_by(&mut self, factor: f64, anchor: f64, nav: &Navigation<'_>) {
        let horizontal = &mut self.viewport.horizontal;
        // The bars shown are whole, so a smooth scroll of less than one bar a frame would round
        // away: the unrounded count is kept while it still is the one shown.
        let from = if self.zoom_exact.round() as usize == horizontal.visible {
            self.zoom_exact
        } else {
            horizontal.visible as f64
        };
        let wanted = from * factor;
        horizontal.zoom_at(wanted.round() as usize, anchor, nav.bar_axis());
        self.zoom_exact = if wanted.round() as usize == horizontal.visible {
            wanted
        } else {
            horizontal.visible as f64
        };
    }

    /// Shows `factor` times the price range about its centre, as dragging the price axis does. The
    /// first step of a wheel over the axis turns Auto off: the range drawn last frame is what
    /// stretches.
    fn stretch_prices(&mut self, factor: f64, nav: &Navigation<'_>) {
        let from = self.viewport.vertical;
        let shown = nav.shown.unwrap_or_else(|| PriceRange::new(0.0, 1.0));
        self.viewport
            .vertical
            .stretch(&from, shown, factor, nav.logarithmic);
    }

    /// Stretches the value range of the script pane `id` about its centre, as dragging that
    /// pane's value axis does. The first step while it fits the data turns Auto off and holds the
    /// range it drew.
    fn stretch_pane(&mut self, id: u64, factor: f64, shown: PriceRange) {
        let from = self.pane_viewport(id);
        let mut next = from;
        next.stretch(&from, shown, factor);
        self.set_pane_viewport(id, next);
        let zoom = (self.pane_zoom(id) / factor).clamp(ZOOM_LIMITS.0, ZOOM_LIMITS.1);
        self.set_pane_zoom(id, zoom);
    }

    /// Every pane's axis back to the range its script fits.
    pub(super) fn reset_pane_scales(&mut self) {
        for instance in &mut self.instances {
            instance.pane.zoom = None;
        }
    }

    fn begin_gesture(&mut self, nav: &Navigation<'_>, region: Region) {
        let start = self.viewport;
        let mut start_pane = None;
        let mut start_pane_zoom = None;
        let kind = match region {
            Region::Plot | Region::Pane => {
                let shown = nav.shown.unwrap_or_else(|| PriceRange::new(0.0, 1.0));
                Kind::Pan {
                    drag: PanGesture::begin(&self.viewport, shown),
                    vertical: region == Region::Plot && nav.shown.is_some(),
                }
            }
            Region::PriceAxis => match nav.shown {
                Some(shown) => Kind::PriceAxis {
                    origin: self.viewport.vertical,
                    shown,
                },
                None => return,
            },
            Region::PaneAxis(id) => match nav.regions.pane_axis(id) {
                Some(axis) => {
                    let origin = self.pane_viewport(id);
                    let current_zoom = self
                        .instances
                        .iter()
                        .find(|instance| instance.id == id)
                        .and_then(|instance| instance.pane.zoom);
                    let origin_zoom = current_zoom.unwrap_or(1.0);
                    start_pane = Some((id, origin));
                    start_pane_zoom = Some((id, current_zoom));
                    Kind::PaneAxis {
                        pane: id,
                        origin,
                        shown: axis.shown,
                        origin_zoom,
                    }
                }
                None => return,
            },
            Region::TimeAxis => Kind::TimeAxis {
                origin_visible: self.viewport.horizontal.visible,
            },
            _ => return,
        };
        self.gesture = Some(ActiveGesture {
            kind,
            start,
            start_pane,
            start_pane_zoom,
            cancelled: false,
        });
    }

    fn update_gesture(&mut self, nav: &Navigation<'_>, (dx, dy): (f32, f32)) {
        let pane = {
            let Some(active) = self.gesture.as_mut().filter(|active| !active.cancelled) else {
                return;
            };
            match &mut active.kind {
                Kind::Pan { drag, vertical } => {
                    // Dragged content follows the pointer: on an inverted scale a drag down shows
                    // lower prices, not higher.
                    let dy = match (*vertical, nav.inverted) {
                        (false, _) => 0.0,
                        (true, false) => dy,
                        (true, true) => -dy,
                    };
                    drag.update(
                        &mut self.viewport,
                        (dx, dy),
                        nav.slot_width,
                        nav.scale_height,
                        nav.bar_axis(),
                        nav.logarithmic,
                    );
                    None
                }
                Kind::PriceAxis { origin, shown } => {
                    // Dragging up stretches the candles taller: a smaller span is shown.
                    let factor = 2_f64.powf(f64::from(dy) / f64::from(AXIS_POINTS_PER_DOUBLING));
                    self.viewport
                        .vertical
                        .stretch(origin, *shown, factor, nav.logarithmic);
                    None
                }
                Kind::PaneAxis {
                    pane,
                    origin,
                    shown,
                    origin_zoom,
                } => {
                    // Dragging up stretches the pane's values taller: a smaller span is shown.
                    let factor = 2_f64.powf(f64::from(dy) / f64::from(AXIS_POINTS_PER_DOUBLING));
                    let mut next = *origin;
                    next.stretch(origin, *shown, factor);
                    let zoom = (*origin_zoom / factor).clamp(ZOOM_LIMITS.0, ZOOM_LIMITS.1);
                    Some((*pane, next, zoom))
                }
                Kind::TimeAxis { origin_visible } => {
                    // Dragging right spreads the bars apart, so fewer fit.
                    let factor = 2_f64.powf(-f64::from(dx) / f64::from(TIME_POINTS_PER_DOUBLING));
                    self.viewport
                        .horizontal
                        .stretch(*origin_visible, factor, nav.bar_axis());
                    None
                }
            }
        };
        if let Some((pane, viewport, zoom)) = pane {
            self.set_pane_viewport(pane, viewport);
            self.set_pane_zoom(pane, zoom);
        }
    }

    /// Escape: the view goes back to where the press found it.
    fn cancel_gesture(&mut self) {
        if let Some((id, viewport)) = self.gesture.as_ref().and_then(|active| active.start_pane) {
            self.set_pane_viewport(id, viewport);
        }
        if let Some((id, zoom)) = self
            .gesture
            .as_ref()
            .and_then(|active| active.start_pane_zoom)
            && let Some(instance) = self.instances.iter_mut().find(|i| i.id == id)
        {
            instance.pane.zoom = zoom;
        }
        if let Some(active) = self.gesture.as_mut() {
            self.viewport = active.start;
            active.cancelled = true;
        }
    }

    fn set_cursor(&mut self, ui: &egui::Ui, nav: &Navigation<'_>) {
        self.dot_shown = false;
        let icon = match &self.gesture {
            Some(active) if active.cancelled => None,
            Some(ActiveGesture {
                kind: Kind::Pan { .. },
                ..
            }) => Some(CursorIcon::Grabbing),
            Some(ActiveGesture {
                kind: Kind::PriceAxis { .. } | Kind::PaneAxis { .. },
                ..
            }) => Some(CursorIcon::ResizeVertical),
            Some(ActiveGesture {
                kind: Kind::TimeAxis { .. },
                ..
            }) => Some(CursorIcon::ResizeHorizontal),
            None if nav.drawing_claims => None,
            None => nav
                .response
                .hover_pos()
                .map(|point| nav.regions.of(point))
                .and_then(|region| match region {
                    // A click here answers the point being asked: the hand, as TradingView shows.
                    Region::Plot | Region::Pane if nav.picking => Some(CursorIcon::PointingHand),
                    // A drawing or its tool chose a cursor already: it keeps it.
                    Region::Plot | Region::Pane
                        if !self.layer.is_over_drawing()
                            && ui.ctx().output(|output| output.cursor_icon)
                                == CursorIcon::Default =>
                    {
                        plot_pointer(self.cursor.caps().pointer)
                    }
                    Region::PriceAxis => Some(CursorIcon::ResizeVertical),
                    Region::PaneAxis(_) => nav
                        .response
                        .hover_pos()
                        .and_then(|point| nav.pane_axis(point))
                        .map(|_| CursorIcon::ResizeVertical),
                    Region::TimeAxis => Some(CursorIcon::ResizeHorizontal),
                    _ => None,
                }),
        };
        self.dot_shown = icon == Some(CursorIcon::None);
        if let Some(icon) = icon {
            ui.ctx().set_cursor_icon(icon);
        }
    }

    /// A double click on an axis puts it back: the price axis to autoscale at its natural scale,
    /// the time axis to the newest bars at the natural spacing.
    pub(super) fn handle_axis_double_click(&mut self, response: &Response, nav: &Navigation<'_>) {
        if !response.double_clicked_by(egui::PointerButton::Primary) {
            return;
        }
        let Some(point) = response.interact_pointer_pos() else {
            return;
        };
        match nav.regions.of(point) {
            Region::PriceAxis => self.reset_price_scale(),
            Region::PaneAxis(id) => self.reset_pane_scale(id),
            Region::TimeAxis => self.viewport.horizontal = Default::default(),
            _ => {}
        }
        self.gesture = None;
    }

    /// Applies a navigation button to the one viewport the wheel and the drag also drive.
    pub(super) fn apply_navigation<'a>(&mut self, action: NavAction, axis: impl Into<BarAxis<'a>>) {
        let axis = axis.into();
        let visible = self.viewport.horizontal.visible;
        let offset = self.viewport.horizontal.right_offset;
        let step = (visible / 5).max(1) as f64;
        let maximum = self.viewport.horizontal.offset_limits(axis).1;
        match action {
            NavAction::ZoomIn => self.set_zoom(
                (visible as f32 * 0.8).round() as usize,
                visible.saturating_sub(1),
                axis,
            ),
            NavAction::ZoomOut => {
                self.set_zoom((visible as f32 * 1.25).round() as usize, visible + 1, axis)
            }
            // The chart's right edge moves back in time: older bars come into view.
            NavAction::ScrollLeft => {
                self.viewport.horizontal.right_offset = axis.moved(offset, step).min(maximum);
            }
            // The buttons stop at the newest bar; only a drag goes on into empty space.
            NavAction::ScrollRight => {
                if offset > 0.0 {
                    self.viewport.horizontal.right_offset = axis.moved(offset, -step).max(0.0);
                }
            }
            NavAction::Reset => self.reset_view(),
            NavAction::ScrollToLatest => self.scroll_to_latest(),
        }
        self.viewport.horizontal.clamp(axis);
    }

    /// Sets how many candles are in view, at least one away from the current count when `forced`
    /// says where a rounded factor would stand still.
    fn set_zoom(&mut self, wanted: usize, forced: usize, axis: BarAxis) {
        let visible = self.viewport.horizontal.visible;
        let next = if wanted == visible { forced } else { wanted };
        self.viewport.horizontal.visible =
            next.clamp(MIN_VISIBLE, HorizontalViewport::max_visible(axis));
    }
}
