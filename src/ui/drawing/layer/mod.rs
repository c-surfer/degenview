//! The drawing layer of a chart card: projects anchors onto the plot, hit-tests, runs the draw and
//! edit gestures and paints. It never mutates the drawing model; it reports changes as
//! `DrawingCommand`s in a `DrawingFrame` that the workspace applies through its undo stack.
//!
//! One interaction controller serves every tool. A tool's [`Placement`] says how its anchors
//! arrive (a freehand drag, one click, a fixed number of points, or any number finished by a
//! gesture); its [`Caps`](crate::model::Caps) say which style controls it has. Nothing below
//! branches on the tool for pointer handling.

mod draw;
mod edit;
mod erase;
mod fib_shapes;
#[cfg(test)]
mod fib_tests;
mod forecast_shapes;
#[cfg(test)]
mod forecast_tests;
mod gann_shapes;
#[cfg(test)]
mod gann_tests;
#[cfg(test)]
mod label_wrap_tests;
mod line_shapes;
#[cfg(test)]
mod line_tests;
mod measure;
mod menu;
mod note_shapes;
mod nudge;
mod pattern_shapes;
#[cfg(test)]
mod pattern_tests;
mod shape;
mod snap;
mod table_shapes;
#[cfg(test)]
mod tests;
mod text;
mod text_edit;
#[cfg(test)]
mod text_gap_tests;
mod volume_shapes;

use super::geometry as geo;
use super::render::{
    self, HANDLE_REACH, HIT_TOLERANCE, RulerCorner, RulerPart, RulerReadout, TimeIndex,
};
use crate::model::alert::PriceLine;
use crate::model::chart::price_format::{MAX_DECIMALS, SmallPrices};
use crate::model::chart::value_format::ValueFormat;
use crate::model::chart::viewport::BarWidths;
use crate::model::chart::viewport::zoom::Slots;
use crate::model::drawings::selection_bar::SelectionBarPrefs;
use crate::model::drawings::style::DrawingStyle;
use crate::model::drawings::synced::{FIRST_ID, Reach, SyncedDrawing};
use crate::model::drawings::template::TemplateBook;
use crate::model::{
    Anchor, Caps, CursorMode, Drawing, DrawingCommand, Geometry, MAX_POINTS, MagnetMode, Placement,
    PriceFormat, Tool,
};
use crate::ui::chart::axis_tags::{TagBand, keep_clear, spread};
use crate::ui::chart::canvas::Backdrop;
use crate::ui::chart::card::PriceScale;
use crate::ui::chart::{series, time_tag};
use crate::ui::kit::click;
use crate::ui::theme;
use degenview_market_core::market::bucket::{Calendar, Grid};
use degenview_market_core::{Kline, Timeframe};
use edit::{BoxHandle, Part};
use eframe::egui::{self, CursorIcon, Painter, PointerButton, Pos2, Rect, Response};
pub(crate) use menu::toolbar_layer;

/// The selected drawing's toolbar on the grid card of `chart_id`.
pub(crate) fn chart_toolbar_id(chart_id: u64) -> egui::Id {
    egui::Id::unique(("drawing-toolbar", chart_id))
}
use shape::{Screen, Tag};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
pub(in crate::ui) use text::TextMeasure;

/// Brush samples closer than this (px) to the previous one are dropped. TradingView takes one every
/// 2 px (measured 2026-12-05); just under, so that a 2 px move still counts after the trip through
/// the price and back.
const BRUSH_MIN_STEP: f32 = 1.99;
/// A drag shorter than this (px) starts a click-move-click draft instead.
const MIN_DRAG: f32 = 4.0;
/// A drawing whose anchors all lie within this many px of its first is not made.
const MIN_EXTENT: f32 = 2.0;
/// A click this near (px) the first vertex of an open shape closes it.
const CLOSE_RADIUS: f32 = 9.0;
/// The reach (px) of a table's row or column border.
const DIVIDER_REACH: f32 = 4.0;

/// Per-frame exchange between the workspace and one chart card's drawing layer.
/// The workspace fills the inputs and applies the outputs after the card draws.
pub struct DrawingFrame<'a> {
    // Inputs.
    pub drawings: Cow<'a, [Drawing]>,
    pub tool: Tool,
    /// The selected drawings, only those that belong to this chart.
    pub selected: Vec<u64>,
    /// First unused id; the layer increments it for every drawing it creates.
    pub next_id: u64,
    /// First unused id of the chart's own drawings: `next_id` unless new drawings are shared.
    pub own_next_id: u64,
    /// The chart's timeframe: a drawing shows only on the ones it is visible on.
    pub timeframe: Timeframe,
    pub magnet: MagnetMode,
    /// Every drawing is out of sight (and out of reach) while this is on.
    pub hide_all: bool,
    /// Stay on the tool after a drawing is committed; off returns to the crosshair.
    pub keep_drawing: bool,
    /// A chart of the tab holds a Ruler measurement, this one or another.
    pub ruler_on_tab: bool,
    /// Per-tool styles that replace the built-in defaults.
    pub defaults: Option<&'a HashMap<Tool, DrawingStyle>>,
    /// The saved drawing templates, for the quick toolbar's Templates menu.
    pub templates: Option<&'a TemplateBook>,
    /// Where the selected drawing's floating toolbar was last left on this device; `placement`
    /// is `None` until the user drags the toolbar by its grip.
    pub selection_bar: SelectionBarPrefs,
    /// The room the selected drawing's toolbar may be moved in: the tab's chart grid (every card
    /// and the gaps between them). `None` falls back to the selected surface's plot, for a layer
    /// drawn on its own.
    pub selection_bar_area: Option<Rect>,
    /// The id of the toolbar's area, with the drag state kept under it, so two cards or tabs
    /// never share a drag in progress. The saved place itself is app-wide.
    pub toolbar_id: egui::Id,
    /// The style the user copied, for the menu's Paste style.
    pub style_clipboard: Option<(Tool, DrawingStyle)>,
    /// A dialog or sheet has the keyboard: Return, Delete and the duplicate shortcut are its.
    pub keys_blocked: bool,
    /// A drawing shown in place of the stored one with its id: the properties dialog's live
    /// preview of an edit not yet committed.
    pub preview: Option<&'a Drawing>,
    /// The cursor the pointer rests on: the Eraser erases instead of picking, moving or drawing,
    /// and a cursor that marks the chart (Demonstration) leaves the drawings alone.
    pub cursor: CursorMode,
    /// The values tooltip has the press, so the long touch that follows it is not also a
    /// right-click. Set by the card, which knows whether it does.
    pub long_press_values: bool,
    /// The step between two prices where it is known of the market; else the arrow keys work it
    /// out from the chart.
    pub price_step: Option<f64>,
    /// The chart's grid when its bars are days or longer: what is copied off them keeps their
    /// trading dates.
    pub daily: Option<Grid>,
    /// The script pane the layer is working on for now (its instance id), `None` for the price
    /// plot. The layer sets it before it reads or paints a pane: what a drawing shows, and what
    /// the pointer can reach, is what is on that pane.
    pub pane: Option<u64>,
    /// What the chart is painted on, which handles and selection marks are read against.
    pub backdrop: Backdrop,
    // Outputs.
    pub commands: Vec<DrawingCommand>,
    /// `Some(x)` means set the selection to `x` (`Some(vec![])` clears it).
    pub select: Option<Vec<u64>>,
    /// An Escape press was spent cancelling a draft, edit or measurement on this card.
    pub escape_consumed: bool,
    /// The held tool is to be put down, back to the crosshair: a drawing was committed with
    /// `keep_drawing` off, or the chart was right-clicked.
    pub put_down: bool,
    /// A middle click was the drawings': one was under it, so nothing beneath answers it.
    pub middle_claimed: bool,
    /// The user asked to edit this drawing's properties (double-click or Enter).
    pub open_properties: Option<u64>,
    /// A double click landed on this drawing, whatever the click then did with it: a locked one
    /// opens nothing and an inline edit (text, a table cell, a pin's note) sets no
    /// `open_properties`, but the click is still the drawing's and not the empty plot's.
    pub double_click_hit: Option<u64>,
    /// A style was copied from a drawing (menu).
    pub style_copied: Option<(Tool, DrawingStyle)>,
    /// The menu's Copy: the workspace copies the selected drawings.
    pub copy_requested: bool,
    /// The menu's sync rows: share these drawings this far (`None`, not at all).
    pub share_requested: Option<(Vec<u64>, Option<Reach>)>,
    /// A removal of several drawings, some locked: the workspace asks about those.
    pub remove_requested: Option<Vec<u64>>,
    /// A right-click on empty chart (no drawing under it, nothing else claiming it): the chart's
    /// own menu opens there.
    pub background_click: Option<Pos2>,
    /// A drawing was placed while every drawing was hidden: show them again, or it would vanish.
    pub reveal_all: bool,
    /// What was chosen and waits for a click to place it (a picture), while its tool is armed.
    pub pending_content: Option<crate::model::annotation::image_content::Content>,
    /// The content was placed: the workspace forgets it, and the tool disarms.
    pub content_used: bool,
    /// Place the waiting content now, in the middle of the plot, without a click: set on the
    /// focused chart when a picture arrives by a drop or a paste.
    pub place_pending: bool,
    /// A picture to put in place of the one drawing `id` shows, from the workspace's pick.
    pub replace_with: Option<(u64, crate::model::annotation::image_content::ImageContent)>,
    /// The user asked to replace the picture of this drawing: the workspace asks for a new one.
    pub replace_request: Option<u64>,
    /// The user asked to copy the picture with this name.
    pub copy_image: Option<String>,
    /// The user asked for something of a link card: the workspace opens the link, copies it,
    /// asks for another, or fetches the preview.
    pub link_request: Option<(u64, LinkRequest)>,
    /// The user asked for a price alert at this price (a horizontal line's); the workspace opens
    /// the alert editor for them to review.
    pub alert_price: Option<f64>,
    /// The user asked for a price alert watching this drawing's sloped price line (a trend line,
    /// ray or extended line); the workspace opens the alert editor for them to review.
    pub alert_line: Option<PriceLine>,
    /// The quick toolbar's "Save as template…": the workspace saves the drawing's style and text
    /// under this name.
    pub template_save: Option<TemplateSaveRequest>,
    /// The toolbar was dragged by its grip and let go: the workspace saves this place for every
    /// chart, tab and surface.
    pub selection_bar_moved: Option<SelectionBarPrefs>,
}

/// A drawing to save as a template, as asked for by the quick toolbar's Templates menu.
#[derive(Clone, Debug, PartialEq)]
pub struct TemplateSaveRequest {
    pub drawing_id: u64,
    pub name: String,
    pub drawing: Drawing,
}

/// What can be asked of a Post card that only the workspace can do.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum LinkRequest {
    /// Open the link in the browser: always a deliberate click.
    Open,
    Copy,
    /// Choose another link for the card.
    Replace,
    /// Fetch the preview the service offers.
    Fetch,
}

impl<'a> DrawingFrame<'a> {
    /// Removes `ids`. A single locked drawing stays; several with a locked one among them are
    /// left for the workspace to ask about, so that nothing is half done meanwhile.
    pub(super) fn remove(&mut self, ids: &[u64]) {
        let locked = |id: &u64| self.drawings.iter().any(|d| d.id() == *id && d.locked());
        if ids.len() > 1 && ids.iter().any(locked) {
            self.remove_requested = Some(ids.to_vec());
            return;
        }
        let gone: Vec<u64> = ids.iter().copied().filter(|id| !locked(id)).collect();
        if gone.is_empty() {
            return;
        }
        self.commands
            .extend(gone.into_iter().map(DrawingCommand::Remove));
        self.select = Some(Vec::new());
    }

    pub fn new(drawings: &'a [Drawing], tool: Tool, selected: Option<u64>, next_id: u64) -> Self {
        Self {
            drawings: Cow::Borrowed(drawings),
            tool,
            selected: selected.into_iter().collect(),
            next_id,
            own_next_id: next_id,
            timeframe: Timeframe::DAY_1,
            magnet: MagnetMode::Off,
            hide_all: false,
            keep_drawing: true,
            ruler_on_tab: false,
            defaults: None,
            templates: None,
            selection_bar: SelectionBarPrefs::default(),
            selection_bar_area: None,
            toolbar_id: egui::Id::unique("drawing-toolbar"),
            style_clipboard: None,
            keys_blocked: false,
            price_step: None,
            backdrop: Backdrop::flat(theme::chart_surface()),
            preview: None,
            cursor: CursorMode::Cross,
            long_press_values: false,
            daily: None,
            pane: None,
            commands: Vec::new(),
            select: None,
            escape_consumed: false,
            put_down: false,
            middle_claimed: false,
            open_properties: None,
            double_click_hit: None,
            style_copied: None,
            copy_requested: false,
            share_requested: None,
            remove_requested: None,
            background_click: None,
            reveal_all: false,
            pending_content: None,
            content_used: false,
            place_pending: false,
            replace_with: None,
            replace_request: None,
            copy_image: None,
            link_request: None,
            alert_price: None,
            alert_line: None,
            template_save: None,
            selection_bar_moved: None,
        }
    }

    /// Where the chart's own ids go on, while new drawings take shared ones.
    pub fn with_own_ids(mut self, own_next_id: u64) -> Self {
        self.own_next_id = own_next_id;
        self
    }

    /// The id for a copy of the drawing `of`, which is shared as far as that one is.
    fn copy_id(&mut self, of: u64) -> u64 {
        if of >= FIRST_ID {
            return SyncedDrawing::new_id();
        }
        let next = if self.next_id < FIRST_ID {
            &mut self.next_id
        } else {
            &mut self.own_next_id
        };
        *next += 1;
        *next - 1
    }

    pub fn with_selection(mut self, selected: Vec<u64>) -> Self {
        self.selected = selected;
        self
    }

    pub fn with_view(mut self, timeframe: Timeframe, hide_all: bool) -> Self {
        self.timeframe = timeframe;
        self.hide_all = hide_all;
        self
    }

    pub fn with_behavior(mut self, magnet: MagnetMode, keep_drawing: bool) -> Self {
        self.magnet = magnet;
        self.keep_drawing = keep_drawing;
        self
    }

    pub fn with_ruler_on_tab(mut self, ruler_on_tab: bool) -> Self {
        self.ruler_on_tab = ruler_on_tab;
        self
    }

    pub fn with_defaults(mut self, defaults: &'a HashMap<Tool, DrawingStyle>) -> Self {
        self.defaults = Some(defaults);
        self
    }

    pub fn with_templates(mut self, templates: &'a TemplateBook) -> Self {
        self.templates = Some(templates);
        self
    }

    pub fn with_selection_bar(mut self, prefs: SelectionBarPrefs) -> Self {
        self.selection_bar = prefs;
        self
    }

    pub fn with_selection_bar_area(mut self, area: Rect) -> Self {
        self.selection_bar_area = Some(area);
        self
    }

    pub fn with_toolbar_id(mut self, id: egui::Id) -> Self {
        self.toolbar_id = id;
        self
    }

    pub fn with_style_clipboard(mut self, clipboard: Option<(Tool, DrawingStyle)>) -> Self {
        self.style_clipboard = clipboard;
        self
    }

    pub fn with_keys_blocked(mut self, blocked: bool) -> Self {
        self.keys_blocked = blocked;
        self
    }

    pub fn with_pending_content(
        mut self,
        content: Option<crate::model::annotation::image_content::Content>,
    ) -> Self {
        self.pending_content = content;
        self
    }

    pub fn with_picture_work(
        mut self,
        place_pending: bool,
        replace_with: Option<(u64, crate::model::annotation::image_content::ImageContent)>,
    ) -> Self {
        self.place_pending = place_pending;
        self.replace_with = replace_with;
        self
    }

    pub fn with_preview(mut self, preview: Option<&'a Drawing>) -> Self {
        self.preview = preview;
        self
    }

    /// Stores a move and shows it for the rest of the frame: a press read in the same frame
    /// lands on what is on screen.
    fn store_move(&mut self, moved: Vec<(Drawing, Drawing)>) {
        if moved.is_empty() {
            return;
        }
        let command = DrawingCommand::ReplaceUnchanged(moved);
        crate::model::drawings::apply_commands(self.drawings.to_mut(), vec![command.clone()]);
        self.commands.push(command);
    }

    /// The drawings as this frame leaves them: what was stored earlier in it may not be in
    /// `drawings` yet. A move starts from these.
    fn drawings_after_commands(&self) -> Vec<Drawing> {
        let mut drawings = self.drawings.to_vec();
        crate::model::drawings::apply_commands(&mut drawings, self.commands.clone());
        drawings
    }

    pub fn with_price_step(mut self, price_step: Option<f64>) -> Self {
        self.price_step = price_step;
        self
    }

    pub fn with_daily(mut self, daily: Option<Grid>) -> Self {
        self.daily = daily;
        self
    }

    pub fn with_cursor(mut self, cursor: CursorMode) -> Self {
        self.cursor = cursor;
        self
    }

    /// Whether `response` is a right-click the chart is to answer. A long touch is egui's
    /// right-click, and when it shows the values it is not also a menu.
    pub(in crate::ui) fn is_menu_click(&self, response: &Response) -> bool {
        response.secondary_clicked() && !(self.long_press_values && response.long_touched())
    }

    /// The pointer erases drawings.
    fn erases(&self) -> bool {
        self.cursor.caps().erases
    }

    /// The pointer neither picks nor erases: the drawings are out of its reach.
    fn is_inert(&self) -> bool {
        let caps = self.cursor.caps();
        !caps.edits_drawings && !caps.erases
    }

    /// The style a new drawing of `tool` starts with.
    fn style_for(&self, tool: Tool) -> DrawingStyle {
        self.defaults
            .and_then(|defaults| defaults.get(&tool))
            .copied()
            .unwrap_or_else(|| tool.default_style())
    }

    /// Whether the drawing is shown on the chart at all (timeframe visibility and Hide all).
    fn shows(&self, drawing: &Drawing) -> bool {
        !self.hide_all && drawing.is_visible(self.timeframe)
    }

    /// Whether the drawing is shown and can be picked on the surface `pane` (the main chart for
    /// `None`, a script pane for `Some(id)`). A drawing pinned to a pane that is not among the
    /// frame's surfaces matches none and stays in the data, unseen and unpicked.
    fn shows_on(&self, drawing: &Drawing, pane: Option<u64>) -> bool {
        self.shows(drawing) && drawing.is_on_pane(pane)
    }

    fn is_selected(&self, id: u64) -> bool {
        self.selected.contains(&id)
    }
}

/// Anchor <-> screen mapping for the current frame.
pub(in crate::ui) struct Projection<'a> {
    pub plot: Rect,
    /// Where what the chart paints over the plot's top ends (the header and the values line
    /// under it): a note that has to be read stays below.
    pub header_bottom: f32,
    /// Physical pixels per point, for the shapes that are painted as images.
    pub pixels_per_point: f32,
    /// How the chart writes a price: the fib labels, the ruler's readout and the arrow's
    /// price labels follow it.
    pub format: PriceFormat,
    pub scale: &'a PriceScale,
    pub times: TimeIndex<'a>,
    /// The market's own candles, cut at the replay cursor: the drawn bars, except on a price-based
    /// chart type, whose bars may never have traded. What says whether the price reached a level
    /// (a position, a forecast) reads these.
    pub market: &'a [Kline],
    /// The clock `market` follows, which the bars of a price-based chart do not.
    pub market_clock: Option<Calendar>,
    /// Global index of the first shown candle.
    pub start: usize,
    pub slot_width: f32,
    pub lead: f32,
    /// Uneven slots (Volume Candles).
    pub widths: Option<Arc<BarWidths>>,
    /// Sizes text with the painting context, for the shapes sized to their text.
    pub measure: TextMeasure,
    /// The surface this projection maps: `None` for the main price chart, `Some(id)` for the
    /// script pane with that `PineInstance::id`. Anchors of a pane surface store the pane's own
    /// value in `Anchor::price`.
    pub pane: Option<u64>,
    /// The script's declared value format in a pane; `None` on the main chart.
    pub pane_format: Option<ValueFormat>,
    /// What one point of the market's price is worth, in its money: a position is sized by it.
    pub point_value: f64,
}

/// Everything a projected shape depends on besides the drawing: when it changes, cached
/// screen shapes are rebuilt.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ProjectionKey {
    plot: Rect,
    slot_width: f32,
    start: usize,
    lead: f32,
    /// The units before the first bar shown and of every bar, which uneven slots move.
    widths: Option<(u64, u64)>,
    /// The scale's range, its screen span, and whether it is logarithmic or inverted: turning
    /// the scale over moves every shape and leaves the rest of the tuple as it was.
    price: (f64, f64, f32, f32, bool, bool),
    drawn: SeriesKey,
    /// Apart from `drawn`: on a price-based chart a tick can change the market's candle and no bar.
    market: SeriesKey,
    /// The surface (main or script pane) and the number format its labels were built with.
    pane: Option<u64>,
    pane_format: Option<ValueFormat>,
    format: PriceFormat,
    /// Another market's prices can be the same numbers; a position's amounts are not.
    point_value: u64,
}

/// A series' length, first and last times, and its newest bar's open, high, low, close and volume:
/// a regression is fitted to prices, a VWAP and a profile to prices and volume, and the live bar
/// changes them without changing the bars' count or times.
#[derive(Clone, Copy, Debug, PartialEq)]
struct SeriesKey {
    len: usize,
    times: (i64, i64),
    newest: [u64; 5],
}

impl SeriesKey {
    fn of(bars: &[Kline]) -> Self {
        let first = bars.first().map_or(0, |bar| bar.open_time);
        let last = bars.last();
        Self {
            len: bars.len(),
            times: (first, last.map_or(0, |bar| bar.open_time)),
            newest: last.map_or([0; 5], |bar| {
                [bar.open, bar.high, bar.low, bar.close, bar.volume].map(f64::to_bits)
            }),
        }
    }
}

impl Projection<'_> {
    /// The open of the market's candle that holds `time_ms`: on a price-based chart the bars drawn
    /// are others, and one of them may have opened days before.
    fn market_open(&self, time_ms: i64) -> i64 {
        TimeIndex::new(self.market, self.market_clock).open_of(time_ms)
    }

    /// The middle of the bar that holds `time_ms`.
    pub(in crate::ui) fn x(&self, time_ms: i64) -> f32 {
        self.x_at_index(self.times.index_of(time_ms))
    }

    /// Where the bar at (fractional) `index` of the bars the chart draws sits on screen.
    pub(in crate::ui) fn x_at_index(&self, index: f64) -> f32 {
        self.slots().centre(index)
    }

    /// The width of the slot of the bar at (fractional) `index`.
    pub(in crate::ui) fn width_at(&self, index: f64) -> f32 {
        self.slots().width_of(index.round())
    }

    /// [`Self::width_at`] of the bar at `time_ms`.
    pub(in crate::ui) fn width_at_time(&self, time_ms: i64) -> f32 {
        self.width_at(self.times.index_of(time_ms))
    }

    /// The (fractional) bar index at screen position `x`.
    pub(in crate::ui) fn index_at(&self, x: f32) -> f64 {
        self.slots().at(x) - 0.5
    }

    pub(in crate::ui) fn time(&self, x: f32) -> i64 {
        self.times.time_at(self.index_at(x))
    }

    pub(in crate::ui) fn point(&self, anchor: Anchor) -> Pos2 {
        Pos2::new(self.x(anchor.time_ms), self.scale.y(anchor.price))
    }

    /// A value written as this surface's numbers are: the pane's declared format in a script
    /// pane, the chart's price format on the main chart.
    pub(in crate::ui) fn value_text(&self, value: f64) -> String {
        match self.pane_format {
            Some(format) => format.text(Some(value)),
            None => self.format.format(value),
        }
    }

    /// A value on this surface's axis (a line's price tag): the pane's own tag format in a pane,
    /// the price scale's tag label on the main chart.
    pub(in crate::ui) fn axis_tag_label(&self, value: f64) -> String {
        let Some(format) = self.pane_format else {
            return self.scale.tag_label(self.format, value);
        };
        match format {
            ValueFormat::Price(_) => {
                let span = (self.scale.maximum - self.scale.minimum).abs();
                let places = (3.0 - span.log10().floor()).clamp(0.0, f64::from(MAX_DECIMALS)) as u8;
                let format = PriceFormat {
                    decimals: Some(places),
                    small: SmallPrices::Decimals,
                    in_units: false,
                };
                self.scale.tag_label(format, value)
            }
            declared => declared.text(Some(value)),
        }
    }

    /// Where an anchor of a drawing is: on its bar where `on_bars`
    /// ([`Drawing::stands_on_bars`]), else where it was put.
    pub(in crate::ui) fn place(&self, anchor: Anchor, on_bars: bool) -> Pos2 {
        if on_bars {
            self.point(anchor)
        } else {
            self.exact_point(anchor)
        }
    }

    /// The inverse of [`Self::anchor`]: where an anchor that belongs to no bar is
    /// (`Geometry::stands_on_bars`), between two bars too.
    pub(in crate::ui) fn exact_point(&self, anchor: Anchor) -> Pos2 {
        Pos2::new(
            self.x_at_index(self.times.place_of(anchor.time_ms)),
            self.scale.y(anchor.price),
        )
    }

    pub(in crate::ui) fn anchor(&self, point: Pos2) -> Anchor {
        Anchor {
            time_ms: self.time(point.x),
            price: self.scale.price(point.y),
        }
    }

    /// What the pointer at `point` points at: the anchor on the bar the crosshair's column
    /// stands on, at that bar's open (also before the first bar and after the last), and whether
    /// the magnet took the price from the bar. [`Self::anchor`] is for a screen point worked out
    /// from a shape's own size, which belongs to no bar.
    pub(in crate::ui) fn bar_anchor(&self, point: Pos2, magnet: MagnetMode) -> (Anchor, bool) {
        let column = self
            .slots()
            .middle_under(point.x, (self.plot.left(), self.plot.right()));
        if let Some(snapped) = snap::snap(point, column, self, magnet) {
            return (snapped, true);
        }
        let anchor = Anchor {
            time_ms: self.bar_time(column),
            price: self.scale.price(point.y),
        };
        (anchor, false)
    }

    /// `shaped`, a point held square or to an angle from `from`, moved onto the middle of the bar
    /// that takes it, its height following so that the shape stays, as TradingView's. A shape
    /// with any width keeps a bar of it, so that there is something to see: the next bar over, or
    /// the one on the other side at the plot's edge. A point straight above `from` stays there.
    pub(in crate::ui) fn on_column(&self, from: Pos2, shaped: Pos2) -> Pos2 {
        let slots = self.slots();
        let within = (self.plot.left(), self.plot.right());
        let mut x = slots.middle_under(shaped.x, within);
        let was = shaped.x - from.x;
        if was.abs() <= 0.5 {
            return Pos2::new(x, shaped.y);
        }
        if (x - from.x).abs() <= 0.5 {
            // By bar, not by distance: a wide slot swallows a step of an ordinary one.
            let own = slots.at(from.x).floor();
            let beside = |step: f64| slots.middle_under(slots.centre(own + step), within);
            let step = f64::from(was.signum());
            x = beside(step);
            if (x - from.x).abs() <= 0.5 {
                x = beside(-step);
            }
        }
        let scale = ((x - from.x) / was).abs();
        Pos2::new(x, from.y + (shaped.y - from.y) * scale)
    }

    /// The open of the bar whose slot holds `x`, on screen or not.
    pub(in crate::ui) fn bar_time(&self, x: f32) -> i64 {
        self.times.time_at(self.index_at(x).round())
    }

    /// Whole bar slots from the one holding `from` to the one holding `to`.
    fn slots_between(&self, from: f32, to: f32) -> f64 {
        self.index_at(to).round() - self.index_at(from).round()
    }

    fn slots(&self) -> Slots {
        Slots {
            first: self.start as f64 - f64::from(self.lead),
            left: f64::from(self.plot.left()),
            width: f64::from(self.slot_width),
            widths: self.widths.clone(),
        }
    }

    fn key(&self) -> ProjectionKey {
        ProjectionKey {
            plot: self.plot,
            slot_width: self.slot_width,
            widths: self.widths.as_ref().map(|widths| {
                let units = |slot: usize| widths.units_at(slot as f64).to_bits();
                (units(self.start), units(self.times.bars().len()))
            }),
            start: self.start,
            lead: self.lead,
            price: (
                self.scale.minimum,
                self.scale.maximum,
                self.scale.top,
                self.scale.height,
                self.scale.logarithmic,
                self.scale.inverted,
            ),
            drawn: SeriesKey::of(self.times.bars()),
            market: SeriesKey::of(self.market),
            pane: self.pane,
            pane_format: self.pane_format,
            format: self.format,
            point_value: self.point_value.to_bits(),
        }
    }

    /// The pointer clamped into the plot.
    fn clamp(&self, point: Pos2) -> Pos2 {
        Pos2::new(
            point.x.clamp(self.plot.left(), self.plot.right()),
            point.y.clamp(self.plot.top(), self.plot.bottom()),
        )
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct Hit {
    id: u64,
    part: Part,
    locked: bool,
}

/// How things stood when the button went down. A click or a drag is read from this and not from
/// the frame that tells them apart: by then the pointer has wandered, a key may be up again, and
/// the press has already changed the selection.
struct Press {
    point: Pos2,
    modifiers: egui::Modifiers,
    selected: Vec<u64>,
    /// What the cursor pressed on.
    hit: Option<Hit>,
}

/// A drawing being placed.
struct Draft {
    tool: Tool,
    /// The surface it was begun on: `None` for the main chart, `Some(id)` for that script pane.
    /// Its points are accepted only from this surface's plot and the commit carries the pane.
    pane: Option<u64>,
    /// The anchors placed so far (for a freehand stroke, every sample).
    placed: Vec<Anchor>,
    /// Where the next anchor would land: follows the pointer.
    rubber: Anchor,
    /// The button is held from the press that began this draft.
    dragging: bool,
    /// Where the button went down, while it is still the press that began this draft.
    opening_press: Option<Pos2>,
}

/// The surface under `point`: the main plot (`None`) or one script pane's plot (`Some(id)`).
/// Axes, pane axes, the time axis and dividers lie outside every surface's plot.
fn surface_at<'a, 'p>(
    main: Option<&'a Projection<'p>>,
    panes: &'a [Projection<'p>],
    point: Pos2,
) -> Option<&'a Projection<'p>> {
    if let Some(main) = main
        && main.plot.contains(point)
    {
        return Some(main);
    }
    panes.iter().find(|pane| pane.plot.contains(point))
}

/// The projection of the surface `pane` (`None` main) among this frame's surfaces.
pub(super) fn projection_of<'a, 'p>(
    main: Option<&'a Projection<'p>>,
    panes: &'a [Projection<'p>],
    pane: Option<u64>,
) -> Option<&'a Projection<'p>> {
    match pane {
        None => main,
        Some(id) => panes.iter().find(|pane| pane.pane == Some(id)),
    }
}

/// The pane a drawing belongs to, looked up by id among `frame`'s drawings.
pub(super) fn drawing_pane(frame: &DrawingFrame, id: u64) -> Option<u64> {
    frame
        .drawings
        .iter()
        .find(|drawing| drawing.id() == id || drawing.stored_id() == id)
        .and_then(Drawing::pane)
}

/// Whether any known drawing in `selected` belongs to another surface than `pane`. A selection
/// stays on one surface: Command-clicking a drawing of another surface starts there instead of
/// mixing the two (unknown ids from another chart keep the selection as before).
fn selection_on_other_surface(frame: &DrawingFrame, selected: &[u64], pane: Option<u64>) -> bool {
    selected.iter().any(|id| {
        frame
            .drawings
            .iter()
            .find(|drawing| drawing.id() == *id)
            .is_some_and(|drawing| !drawing.is_on_pane(pane))
    })
}

/// Whether a press at `press` that is let go at `release` drew from `from` to `to`: the pointer
/// travelled, and the two ends are apart. Ends stand on bars, so their distance alone would take
/// a wobble over the edge between two bars for a drag.
fn dragged_apart(press: Pos2, release: Pos2, from: Anchor, to: Anchor, proj: &Projection) -> bool {
    press.distance(release) >= MIN_DRAG && proj.point(from).distance(proj.point(to)) >= MIN_DRAG
}

/// What a move changed, each drawing as it started and as it ends.
fn moved(originals: Vec<Drawing>, currents: Vec<Drawing>) -> Vec<(Drawing, Drawing)> {
    originals
        .into_iter()
        .zip(currents)
        .filter(|(from, to)| from != to)
        .collect()
}

/// A placed drawing being moved or reshaped. Every drawing it touches commits together, so a
/// move of several is one undo step.
struct Edit {
    originals: Vec<Drawing>,
    currents: Vec<Drawing>,
    part: Part,
    press: Pos2,
    /// Dragged with Command (Ctrl) held: `originals` are copies, added where they are let go.
    copies: bool,
}

enum Gesture {
    Draft(Draft),
    Edit(Edit),
    /// The selection moving while an arrow key is held.
    Nudge(nudge::Nudge),
}

impl Gesture {
    /// A press on the plot is held on it. An edit lasts exactly as long as its press; a draft
    /// also waits between clicks, holding nothing.
    fn holds_press(&self) -> bool {
        match self {
            Self::Draft(draft) => draft.dragging,
            Self::Edit(_) => true,
            Self::Nudge(_) => false,
        }
    }
}

struct CacheEntry {
    drawing: Drawing,
    key: ProjectionKey,
    screen: Option<Arc<Screen>>,
}

/// What a call to paint a pane's drawings paints.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::ui) enum Pass {
    /// Everything: the price plot, whose drawings go over its candles.
    All,
    /// The shapes alone, for a script pane to paint its plots over.
    Under,
    /// What goes over a script's plots: handles, the draft, the measurement.
    Over,
}

/// How a drawing is painted: lit by hover or selection, with its handles, or as a draft.
#[derive(Clone, Copy)]
struct Marks {
    emphasized: bool,
    with_handles: bool,
    draft: bool,
}

impl Marks {
    fn new(emphasized: bool, with_handles: bool, draft: bool) -> Self {
        Self {
            emphasized,
            with_handles,
            draft,
        }
    }
}

/// What a selected or hovered drawing is held by: its handles, or a frame when it is locked.
fn paint_grips(painter: &Painter, screen: &shape::Screen, locked: bool, backdrop: Backdrop) {
    if locked {
        draw::paint_locked_frame(painter, screen.bounds, backdrop);
    } else {
        draw::paint_handles(painter, screen, backdrop);
    }
}

/// An axis tag and the surface whose axis it belongs to.
#[derive(Clone, Copy)]
struct SurfaceTag {
    surface: Option<u64>,
    tag: shape::Tag,
}

#[derive(Default)]
pub(in crate::ui) struct DrawingLayer {
    gesture: Option<Gesture>,
    /// A measurement made with Shift from the cursor: view state, never a drawing.
    measure: Option<measure::Measure>,
    /// The Eraser's sweep: what the pointer has passed over since the press.
    sweep: Option<erase::Sweep>,
    /// The Eraser is over a locked drawing, which it leaves alone.
    erase_blocked: bool,
    hover: Option<Hit>,
    /// The primary button's press, until the click or the drag it turns into has read it.
    pressed: Option<Press>,
    /// Escape cancelled a gesture mid-drag; keep the plot from panning until release.
    cancelled_drag: bool,
    cache: HashMap<u64, CacheEntry>,
    /// Where each drawing's text was laid out last frame, for finding it with a click.
    text_boxes: HashMap<u64, draw::TextBox>,
    /// Where each drawing's labels and statistics were last painted. They pick the drawing too,
    /// and like its text only the painter can size them.
    plates: HashMap<u64, Vec<Rect>>,
    /// The axis tags of the drawings painted this frame, with the surface each belongs to, for
    /// the frame's label pass.
    tags: Vec<SurfaceTag>,
    /// What the selected drawing covers of the axes, as painted this frame.
    bands: Vec<shape::AxisBand>,
    /// The text being edited in place.
    text_edit: Option<text_edit::TextEditing>,
    /// The drawings whose note is open (a pin's): view state, never saved or synced.
    open_notes: HashSet<u64>,
    /// The selected cell of the selected table, as `(drawing, row, column)`: view state too.
    table_cell: Option<(u64, usize, usize)>,
    /// A table just placed, to start editing its first cell once it is on the chart.
    pending_cell: Option<(u64, u8)>,
    /// The pictures painted, as textures.
    textures: draw::Textures,
    /// Where the pointer was on the plot last frame, for the picture waiting to be placed.
    pointer: Option<Pos2>,
    /// Where the pointer would place its next anchor while a tool is armed and nothing is placed
    /// yet: the first click's anchor, so the crosshair shows the magnet before the click.
    landing: Option<Anchor>,
    /// Drawings asked to be duplicated from outside the chart.
    pending_clone: Option<Vec<u64>>,
    /// The right-click menu, while it is open.
    menu: Option<menu::MenuState>,
    /// The name being asked for by the toolbar's Templates menu, while its popup is open.
    template_prompt: Option<menu::TemplatePrompt>,
    /// The frame the layer last ran on: a gap means the card was not shown, and a gesture
    /// begun before it must not wait for a pointer that is long gone.
    last_frame: u64,
}

// MARK: Original line drawings

fn ruler_rect(a: Anchor, b: Anchor, proj: &Projection) -> Rect {
    Rect::from_two_pos(proj.point(a), proj.point(b))
}

/// The hit on the ruler, which paints itself.
fn hit_legacy(drawing: &Drawing, pointer: Pos2, proj: &Projection) -> Option<Part> {
    match drawing {
        Drawing::Ruler { a, b, .. } => {
            render::hit_ruler(ruler_rect(*a, *b, proj), pointer).map(|part| match part {
                RulerPart::Corner(corner) => Part::Corner(corner),
                RulerPart::Edge => Part::Body,
            })
        }
        _ => None,
    }
}

/// The pointer over a drawing's part, as TradingView shows it: the hand on a body, the plain
/// arrow on a point, a resize arrow on a box's edges and corners.
fn part_cursor(part: Part) -> CursorIcon {
    match part {
        Part::Body => CursorIcon::PointingHand,
        Part::Anchor(_) | Part::Label => CursorIcon::Default,
        Part::Width | Part::Column(_) => CursorIcon::ResizeHorizontal,
        Part::Row(_) => CursorIcon::ResizeVertical,
        Part::Box(handle) => match handle {
            BoxHandle::TopLeft | BoxHandle::BottomRight => CursorIcon::ResizeNwSe,
            BoxHandle::TopRight | BoxHandle::BottomLeft => CursorIcon::ResizeNeSw,
            BoxHandle::Top | BoxHandle::Bottom => CursorIcon::ResizeVertical,
            BoxHandle::Left | BoxHandle::Right => CursorIcon::ResizeHorizontal,
        },
        Part::Corner(RulerCorner::TopLeft | RulerCorner::BottomRight) => CursorIcon::ResizeNwSe,
        Part::Corner(_) => CursorIcon::ResizeNeSw,
    }
}

/// The resize arrow nearest to `way`, a direction on screen.
fn resize_toward(way: egui::Vec2) -> CursorIcon {
    // Eighths of a half turn: across, down to the right, up and down, down to the left.
    let eighth =
        (way.angle().rem_euclid(std::f32::consts::PI) / std::f32::consts::FRAC_PI_4).round() as u8;
    match eighth {
        1 => CursorIcon::ResizeNwSe,
        2 => CursorIcon::ResizeVertical,
        3 => CursorIcon::ResizeNeSw,
        _ => CursorIcon::ResizeHorizontal,
    }
}

// MARK: Gestures

/// The tools whose second anchor Shift holds on a multiple of 45 degrees around the first: the
/// lines and the baseline of a channel. TradingView holds neither a pitchfork nor a regression
/// trend (fitted to the bars between its ends), so neither is held here.
pub(super) fn snaps_angle(tool: Tool) -> bool {
    matches!(
        tool,
        Tool::TrendLine
            | Tool::Ray
            | Tool::InfoLine
            | Tool::ExtendedLine
            | Tool::TrendAngle
            | Tool::Arrow
            | Tool::ArrowMarker
            | Tool::ParallelChannel
            | Tool::FlatChannel
            | Tool::DisjointChannel
    )
}

/// The point [`held`] measures from: the first anchor, while the second is being placed. Later
/// anchors (a channel's width, a pitchfork's third point) are free.
fn baseline(placed: &[Anchor], proj: &Projection) -> Option<Pos2> {
    match placed {
        [first] => Some(proj.point(*first)),
        _ => None,
    }
}

/// Where a second anchor is held to keep a shape: a box under Shift square, a line under Shift on
/// a multiple of 45 degrees. `None` where the pointer is free.
fn held(tool: Tool, first: Option<Pos2>, pointer: Pos2, shift: bool) -> Option<Pos2> {
    let first = first?;
    // A signpost's plate is straight above or below its anchor, whatever the modifiers.
    if tool == Tool::Signpost {
        return Some(Pos2::new(first.x, pointer.y));
    }
    // A fixed Gann square is always square on the screen, and is placed so.
    if tool == Tool::GannSquareFixed {
        return Some(geo::constrained_corner(first, pointer, true));
    }
    if !shift {
        return None;
    }
    match tool {
        // The trend line of circles at 45 degrees is the one that makes them round.
        Tool::Rectangle | Tool::Ellipse | Tool::FibCircles => {
            Some(geo::constrained_corner(first, pointer, true))
        }
        tool if snaps_angle(tool) => Some(geo::snap_angle(first, pointer)),
        _ => None,
    }
}

/// `pointer`, or where [`held`] keeps it, on the bar that takes it: the shape holds there too.
fn constrained(
    tool: Tool,
    first: Option<Pos2>,
    pointer: Pos2,
    shift: bool,
    proj: &Projection,
) -> Pos2 {
    match (first, held(tool, first, pointer, shift)) {
        (Some(from), Some(shaped)) => proj.on_column(from, shaped),
        _ => pointer,
    }
}

/// Where the primary button was pressed or released and with which modifiers, when that was this
/// frame. The frame's own are its last state: a key let go just after the button, within the same
/// frame, is already gone from them.
fn button_event(ui: &egui::Ui, pressed: bool) -> Option<(Pos2, egui::Modifiers)> {
    ui.input(|input| {
        input.events.iter().rev().find_map(|event| match event {
            egui::Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed: down,
                modifiers,
            } if *down == pressed => Some((*pos, *modifiers)),
            _ => None,
        })
    })
}

impl DrawingLayer {
    /// Whether the press being held is the drawings', so the card must not act on its drag.
    /// Something waiting for its next click holds none: the axes and panes stay draggable.
    pub(in crate::ui) fn claims_drag(&self) -> bool {
        self.gesture.as_ref().is_some_and(Gesture::holds_press)
            || self.measure_holds_press()
            || self.sweep.is_some()
            || self.cancelled_drag
    }

    /// A drawing or a measurement is being placed: the pointer, its button held or not between
    /// two clicks, is where its next point goes.
    pub(in crate::ui) fn is_placing(&self) -> bool {
        matches!(self.gesture, Some(Gesture::Draft(_))) || self.is_measuring()
    }

    /// The pointer is over a drawing it could pick (last frame's hover).
    pub(in crate::ui) fn is_over_drawing(&self) -> bool {
        self.hover.is_some()
    }

    /// Whether the layer's own right-click menu is open (a drawing's menu).
    pub(in crate::ui) fn menu_open(&self) -> bool {
        self.menu.is_some()
    }

    /// The drawings whose note is open, in no particular order.
    pub(in crate::ui) fn open_notes(&self) -> Vec<u64> {
        self.open_notes.iter().copied().collect()
    }

    /// Opens the notes of these drawings: a snapshot shows a pin as it stands on the chart.
    pub(in crate::ui) fn set_open_notes(&mut self, ids: &[u64]) {
        self.open_notes = ids.iter().copied().collect();
    }

    /// Forgets the hovered drawing (input is bypassed this frame).
    pub(in crate::ui) fn clear_hover(&mut self) {
        self.hover = None;
        self.landing = None;
    }

    /// Where the pointer would place its next anchor this frame, while a tool is armed and no
    /// point is down: the anchor the first click lands on, magnet and boost key included. The
    /// chart's crosshair reads it, so the magnet is seen on the pointer before that click.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(in crate::ui) fn landing(&self) -> Option<Anchor> {
        self.landing
    }

    /// Drops everything in progress on the drawings shown, committing nothing: the gesture, an
    /// inline text edit (a draft too, so keeping it later adds nothing), the table cell being
    /// started or selected, a measurement and the open menu. For a chart that shows another
    /// market, whose drawings these are not.
    pub(in crate::ui) fn abandon(&mut self) {
        self.abort();
        self.measure = None;
        self.sweep = None;
        self.text_edit = None;
        self.pending_cell = None;
        self.table_cell = None;
        self.menu = None;
        self.template_prompt = None;
    }

    /// Ends a move under way before an undo or redo, and returns what to store first: a held
    /// arrow's move, so that it is the step taken back. A drag is dropped, so that letting go
    /// of it later does not count as a new edit and empty Redo.
    pub(in crate::ui) fn end_move_for_history(&mut self) -> Option<DrawingCommand> {
        match self.gesture.take_if(|g| !matches!(g, Gesture::Draft(_)))? {
            Gesture::Nudge(nudge) => {
                let moved = nudge.into_moved();
                (!moved.is_empty()).then_some(DrawingCommand::ReplaceUnchanged(moved))
            }
            _ => {
                // The press is still down, and must not go on to pan the plot.
                self.cancelled_drag = true;
                None
            }
        }
    }

    /// Drops whatever gesture is in progress without committing anything.
    fn abort(&mut self) {
        self.gesture = None;
    }

    /// Whether the drawings a move started from have changed since: an undo, another Mac or an
    /// MCP client. Storing the move would put back what was changed.
    fn move_is_overtaken(&self, frame: &DrawingFrame) -> bool {
        let originals = match &self.gesture {
            Some(Gesture::Edit(edit)) if !edit.copies => &edit.originals,
            Some(Gesture::Nudge(nudge)) => &nudge.originals,
            _ => return false,
        };
        originals
            .iter()
            .any(|original| !frame.drawings.contains(original))
    }

    /// The cached screen shape of `drawing` under `proj`, built if it is new or changed.
    fn screen(&mut self, drawing: &Drawing, proj: &Projection) -> Option<Arc<Screen>> {
        let key = proj.key();
        let id = drawing.id();
        if let Some(entry) = self.cache.get(&id)
            && entry.key == key
            && entry.drawing == *drawing
        {
            return entry.screen.clone();
        }
        let screen = shape::build(drawing, proj).map(Arc::new);
        self.cache.insert(
            id,
            CacheEntry {
                drawing: drawing.clone(),
                key,
                screen: screen.clone(),
            },
        );
        screen
    }

    /// The drawing under `pointer`, found as TradingView finds it: a handle of any drawing wins
    /// over every body, and among equals the selected ones come before the rest, each from the
    /// top down.
    fn hit_test(
        &mut self,
        frame: &DrawingFrame,
        pointer: Pos2,
        proj: &Projection,
        handles: bool,
    ) -> Option<Hit> {
        let drawings = &frame.drawings;
        let order: Vec<&Drawing> = [true, false]
            .into_iter()
            .flat_map(|selected| {
                drawings.iter().rev().filter(move |drawing| {
                    frame.shows_on(drawing, proj.pane)
                        && frame.is_selected(drawing.id()) == selected
                })
            })
            .collect();
        let hit = |drawing: &Drawing, part| Hit {
            id: drawing.id(),
            part,
            locked: drawing.locked(),
        };
        if handles {
            for drawing in order.iter().filter(|drawing| !drawing.locked()) {
                if let Some(part) = self.handle_of(frame, drawing, pointer, proj) {
                    return Some(hit(drawing, part));
                }
            }
        }
        order.iter().find_map(|drawing| {
            self.body_of(frame, drawing, pointer, proj)
                .map(|part| hit(drawing, part))
        })
    }

    /// The handle of `drawing` under `pointer`, or a border of the one selected table.
    fn handle_of(
        &mut self,
        frame: &DrawingFrame,
        drawing: &Drawing,
        pointer: Pos2,
        proj: &Projection,
    ) -> Option<Part> {
        match drawing {
            Drawing::Brush { .. } | Drawing::Shape { .. } => {
                let screen = self.screen(drawing, proj)?;
                screen.handle_at(pointer, HANDLE_REACH).or_else(|| {
                    (frame.selected == [drawing.id()])
                        .then(|| screen.divider_at(pointer, DIVIDER_REACH))
                        .flatten()
                })
            }
            _ => hit_legacy(drawing, pointer, proj).filter(|part| *part != Part::Body),
        }
    }

    /// Whether `pointer` is on the body of `drawing`. The inside of a rectangle, circle or
    /// ellipse counts only while it is selected, as on TradingView.
    fn body_of(
        &mut self,
        frame: &DrawingFrame,
        drawing: &Drawing,
        pointer: Pos2,
        proj: &Projection,
    ) -> Option<Part> {
        match drawing {
            Drawing::Brush { .. } | Drawing::Shape { .. } => {
                let screen = self.screen(drawing, proj)?;
                let width = drawing.style().copied().unwrap_or_default().stroke.width;
                let interior = frame.is_selected(drawing.id())
                    && matches!(
                        drawing.tool(),
                        Some(Tool::Rectangle | Tool::Circle | Tool::Ellipse)
                    );
                let open = self.open_notes.contains(&drawing.id());
                screen
                    .hits_body(pointer, HIT_TOLERANCE + width / 2.0, interior, open)
                    .then_some(Part::Body)
                    .or_else(|| self.words_at(drawing.id(), pointer).then_some(Part::Body))
            }
            _ => hit_legacy(drawing, pointer, proj),
        }
    }

    /// Whether `pointer` is on a label or the text painted for the drawing `id`.
    fn words_at(&self, id: u64, pointer: Pos2) -> bool {
        self.plates
            .get(&id)
            .is_some_and(|plates| plates.iter().any(|plate| plate.contains(pointer)))
            || self
                .text_boxes
                .get(&id)
                .is_some_and(|text| text.contains(pointer, 0.0))
    }

    /// Runs one frame of drawing input on the main chart alone. Returns whether the plot drag is
    /// claimed. The card drives [`Self::update_with`] over all its surfaces; this is the one
    /// surface form the layer's tests use.
    #[cfg(test)]
    pub(in crate::ui) fn update(
        &mut self,
        ui: &egui::Ui,
        response: &Response,
        proj: &Projection,
        frame: &mut DrawingFrame,
    ) -> bool {
        self.update_with(ui, response, Some(proj), &[], frame)
    }

    /// Runs one frame of drawing input over the chart's surfaces: the main plot when it has room
    /// (`main`), and every readable script pane (`panes`, each with its `pane` set). Pointer
    /// events are routed to the surface under the pointer; a gesture keeps the surface it began
    /// on. Returns whether the plot drag is claimed.
    pub(in crate::ui) fn update_with<'p>(
        &mut self,
        ui: &egui::Ui,
        response: &Response,
        main: Option<&Projection<'p>>,
        panes: &[Projection<'p>],
        frame: &mut DrawingFrame,
    ) -> bool {
        let (pointer, press, modifiers, focused) = ui.input(|input| {
            (
                input.pointer.latest_pos(),
                input.pointer.press_origin(),
                input.modifiers,
                input.focused,
            )
        });
        // The surface a gesture in progress belongs to: a draft's pane or the pane of the
        // drawing(s) being edited.
        let gesture_surface: Option<Option<u64>> = match &self.gesture {
            Some(Gesture::Draft(draft)) => Some(draft.pane),
            Some(Gesture::Edit(edit)) => Some(
                edit.originals
                    .first()
                    .and_then(Drawing::pane)
                    .or_else(|| edit.currents.first().and_then(Drawing::pane)),
            ),
            Some(Gesture::Nudge(nudge)) => Some(nudge.originals.first().and_then(Drawing::pane)),
            None => None,
        };
        let active_proj = gesture_surface.and_then(|pane| projection_of(main, panes, pane));
        if self.gesture.is_some() && (gesture_surface.is_none() || active_proj.is_none()) {
            self.abort();
        }
        let hover_surface = pointer.and_then(|point| surface_at(main, panes, point));
        self.pointer = pointer.filter(|point| surface_at(main, panes, *point).is_some());
        self.landing = None;
        // A gesture must not outlive the conditions it began under: the card going unseen
        // (another tab), the window losing focus, or the tool being switched.
        let frame_nr = ui.ctx().cumulative_frame_nr();
        let unseen = frame_nr > self.last_frame + 1;
        if unseen {
            self.abort();
        }
        if self.move_is_overtaken(frame) {
            // A drag let go of this way must not go on to pan the plot.
            self.cancelled_drag = response.dragged();
            self.abort();
        }
        self.settle_nudge(ui, frame);
        if !focused {
            self.abort();
        }
        self.last_frame = frame_nr;
        if matches!(&self.gesture, Some(Gesture::Draft(draft)) if draft.tool != frame.tool) {
            self.abort();
        }
        // A measurement is the cursor's and the main chart's: another tool, a cursor that does
        // not pick, or a window that loses focus while it is being made ends it.
        if frame.tool != Tool::Cursor
            || frame.erases()
            || frame.is_inert()
            || (!focused && self.is_measuring())
            || main.is_none()
        {
            self.measure = None;
        }
        if !frame.is_inert()
            && response.middle_clicked()
            && let Some(point) = click::position(ui, response, PointerButton::Middle)
            && let Some(proj) = surface_at(main, panes, point)
        {
            self.middle_click(point, frame, proj);
        }
        if frame.erases() {
            self.update_eraser_with(ui, response, main, panes, frame, pointer, unseen);
            let hovered_pointer = pointer.filter(|_| response.hovered());
            let hover_pane = hovered_pointer
                .and_then(|point| surface_at(main, panes, point))
                .map(|proj| proj.pane);
            self.set_cursor(ui, hovered_pointer, frame, hover_pane);
            return self.claims_drag();
        }
        self.sweep = None;
        self.erase_blocked = false;
        if frame.is_inert() {
            self.update_inert_with(response, main, panes, frame, pointer);
            return false;
        }
        // A cell is selected only while its table is the one thing selected.
        if let Some((id, ..)) = self.table_cell
            && frame.selected != [id]
        {
            self.table_cell = None;
        }
        if self.table_cell.is_some() {
            crate::ui::mark_table_cell_selected(ui.ctx());
        }
        if let Some(main) = main {
            self.place_waiting_content(frame, main);
        }
        self.replace_picture(frame);
        // The projection a key-driven edit acts through: the gesture's surface, else the first
        // selected drawing's surface, else the main chart.
        let key_proj = active_proj
            .or_else(|| {
                let pane = frame
                    .selected
                    .first()
                    .copied()
                    .and_then(|id| drawing_pane(frame, id));
                projection_of(main, panes, pane)
            })
            .or(main);
        if let Some(key_proj) = key_proj {
            self.handle_table_keys(ui, frame, key_proj);
            self.handle_nudge_keys(ui, frame, key_proj);
            self.handle_keys(ui, response, frame, key_proj, main, panes);
        }

        self.hover = None;
        // A drawing tool in hand picks nothing up, so nothing lights up under it.
        if self.gesture.is_none()
            && frame.tool == Tool::Cursor
            && !self.is_measuring()
            && response.hovered()
            && let Some((point, proj)) = pointer.zip(hover_surface)
        {
            self.hover = self.hit_test(frame, point, proj, true);
        }

        let primary = PointerButton::Primary;
        // A draft's clicks and drags belong to the surface it was begun on: a press elsewhere
        // neither adds its point nor starts another surface's edit.
        let draft_surface = match &self.gesture {
            Some(Gesture::Draft(draft)) => Some((draft.pane, active_proj)),
            _ => None,
        };
        let draft_allows = |point: Pos2| match draft_surface {
            Some((_, Some(proj))) => proj.plot.contains(point),
            Some((_, None)) => false,
            None => true,
        };
        if ui.input(|input| input.pointer.primary_pressed()) {
            self.pressed = None;
            // A press and release read in one frame holds nothing down any more: it is a click.
            if (response.is_pointer_button_down_on() || response.clicked())
                && let Some((point, held)) = button_event(ui, true)
                && draft_allows(point)
                && let Some(proj) = surface_at(main, panes, point)
            {
                self.press(point, held, frame, proj);
            }
        }
        // Only a drag begun on a surface is the drawings': one on an axis, a pane axis or a
        // divider is the chart's.
        if response.drag_started_by(primary)
            && let Some(point) = press.filter(|point| draft_allows(*point))
            && let Some(proj) = surface_at(main, panes, point)
        {
            self.begin_drag(point, modifiers, frame, proj);
        }
        let pointer_on_pane =
            pointer.is_some_and(|point| panes.iter().any(|pane| pane.plot.contains(point)));
        if (response.dragged_by(primary) || response.drag_stopped_by(primary))
            && let Some(point) = pointer
        {
            if let Some(proj) = active_proj {
                let point = proj.clamp(point);
                self.continue_drag(point, modifiers, frame, proj);
            }
            // A measurement is the main chart's: pointer motion over a script pane never drives
            // it, and a drag begun in a pane never puts it in the pressed phase.
            if let Some(main) = main
                && !pointer_on_pane
                && self.measure_holds_press()
            {
                self.measure_to(main.clamp(point), modifiers, frame, main);
            }
        }
        if response.drag_stopped_by(primary) {
            self.cancelled_drag = false;
            let held = button_event(ui, false).map_or(modifiers, |(_, held)| held);
            if let Some(proj) = active_proj {
                let at = pointer.map(|point| proj.clamp(point));
                self.finish_drag(at, held, frame, proj);
            }
            if let Some(main) = main {
                if pointer_on_pane {
                    // A measure drag that ends over a pane is dropped, never completed there.
                    if self.measure_holds_press() {
                        self.measure = None;
                    }
                } else if self.measure_holds_press() {
                    let at = pointer.map(|point| main.clamp(point));
                    self.measure_drag_stopped(at, held, frame, main);
                }
            }
        }
        if response.clicked()
            && let Some(point) = click::position(ui, response, primary).or(pointer)
            && draft_allows(point)
            && let Some(proj) = if let Some((_, Some(proj))) = draft_surface {
                Some(proj)
            } else {
                surface_at(main, panes, point)
            }
        {
            // A fast third click (egui counts it as a triple) is still the second click of a double.
            let double = response.double_clicked() || response.triple_clicked();
            let held = button_event(ui, false).map_or(modifiers, |(_, held)| held);
            let measured = proj.pane.is_none()
                && main.is_some_and(|main| self.measure_click(point, held, frame, main));
            if !measured {
                self.click(point, held, double, frame, proj);
            }
        }
        if frame.is_menu_click(response)
            && let Some(point) = click::position(ui, response, PointerButton::Secondary).or(pointer)
            && let Some(proj) = surface_at(main, panes, point)
        {
            // A right-click takes a main-chart measurement off and opens no menu; in a pane it
            // leaves the measurement alone and opens the pane's/drawing's menu.
            let consumed_measure = proj.pane.is_none() && self.measure.take().is_some();
            if !consumed_measure {
                self.secondary_click(point, frame, proj);
            }
        }

        // A measurement started by a click follows the pointer.
        if let Some(main) = main
            && let Some(point) = pointer.filter(|point| main.plot.contains(*point))
        {
            self.measure_to(point, modifiers, frame, main);
        }

        // A draft follows the pointer between clicks, within its own surface.
        if let Some(Gesture::Draft(draft)) = &mut self.gesture
            && !draft.dragging
            && let Some(proj) = active_proj
            && let Some(point) = pointer.filter(|point| proj.plot.contains(*point))
        {
            let first = baseline(&draft.placed, proj);
            let point = constrained(draft.tool, first, point, modifiers.shift, proj);
            draft.rubber = Self::anchor_for(draft.tool, point, modifiers, frame, proj);
        }

        // With a tool in hand and nothing placed yet, the pointer's next point is known now: the
        // crosshair follows it, so the magnet (and Ctrl/⌘'s boost) is seen on the pointer itself
        // before the first click lands, as it is on the rubber after it. A tool that does not
        // belong in script panes offers nothing there.
        if self.gesture.is_none()
            && frame.tool != Tool::Cursor
            && let Some((point, proj)) = pointer.zip(hover_surface)
            && (proj.pane.is_none() || frame.tool.allowed_in_pane())
        {
            self.landing = Some(Self::anchor_for(frame.tool, point, modifiers, frame, proj));
        }

        let hovered_pointer = pointer.filter(|_| response.hovered());
        let hover_pane = hovered_pointer
            .and_then(|point| surface_at(main, panes, point))
            .map(|proj| proj.pane);
        self.set_cursor(ui, hovered_pointer, frame, hover_pane);
        self.claims_drag()
    }

    /// The magnet the next point placed or dragged at `point` takes, for the crosshair to show
    /// where it lands. Off where a click or drag there would snap nothing, so that ⌘/Ctrl never
    /// jerks a resting crosshair.
    pub(in crate::ui) fn hover_magnet(
        &mut self,
        frame: &DrawingFrame,
        point: Pos2,
        modifiers: egui::Modifiers,
        proj: &Projection,
    ) -> MagnetMode {
        if frame.erases() || frame.is_inert() {
            return MagnetMode::Off;
        }
        if self.is_measuring()
            || (self.gesture.is_none() && self.shift_measures(point, modifiers, frame, proj))
        {
            return Self::measure_magnet(modifiers, frame);
        }
        match &self.gesture {
            Some(Gesture::Edit(edit)) if edit.part != Part::Body => {
                Self::point_magnet(Tool::Cursor, modifiers, frame)
            }
            _ if frame.tool == Tool::Cursor => MagnetMode::Off,
            _ => Self::point_magnet(frame.tool, modifiers, frame),
        }
    }

    /// The magnet a drawing's point takes: raised to Strong while the boost key (Ctrl/⌘) is
    /// held; Shift holds it off, and a freehand stroke never takes it.
    fn point_magnet(tool: Tool, modifiers: egui::Modifiers, frame: &DrawingFrame) -> MagnetMode {
        if tool.spec().placement == Placement::Freehand || modifiers.shift {
            MagnetMode::Off
        } else {
            frame.magnet.boosted(modifiers.command)
        }
    }

    /// The anchor a placed or dragged point lands on: on the bar under the pointer, its price
    /// snapped by [`Self::point_magnet`].
    fn anchor_for(
        tool: Tool,
        point: Pos2,
        modifiers: egui::Modifiers,
        frame: &DrawingFrame,
        proj: &Projection,
    ) -> Anchor {
        proj.bar_anchor(point, Self::point_magnet(tool, modifiers, frame))
            .0
    }

    fn handle_keys<'p>(
        &mut self,
        ui: &egui::Ui,
        response: &Response,
        frame: &mut DrawingFrame,
        proj: &Projection,
        main: Option<&Projection<'p>>,
        panes: &[Projection<'p>],
    ) {
        // A press already spent (on a measurement, a script's point) is not spent twice.
        let escape = !frame.escape_consumed && crate::ui::kit::focus::escape_uncovered(ui.ctx());
        let (enter, delete, backspace) = ui.input(|input| {
            (
                input.key_pressed(egui::Key::Enter),
                input.key_pressed(egui::Key::Delete),
                input.key_pressed(egui::Key::Backspace),
            )
        });
        let typing = ui.ctx().egui_wants_keyboard_input()
            || frame.keys_blocked
            || self.template_prompt.is_some();
        if escape
            && self.gesture.is_none()
            && !self.is_editing_text()
            && (!self.open_notes.is_empty() || self.table_cell.is_some())
        {
            // Escape lets go of what was opened or selected inside a drawing first.
            self.open_notes.clear();
            self.table_cell = None;
            frame.escape_consumed = true;
            return;
        }
        if escape {
            match self.gesture.take() {
                Some(Gesture::Draft(draft)) => {
                    // A path or polyline with something to show is finished; anything else is
                    // abandoned. Either way the key is spent.
                    if is_open(draft.tool) && draft.placed.len() >= 2 {
                        self.commit_draft(draft, false, frame, proj);
                    }
                    frame.escape_consumed = true;
                    self.cancelled_drag = response.dragged();
                }
                Some(Gesture::Edit(_)) => {
                    frame.escape_consumed = true;
                    self.cancelled_drag = response.dragged();
                }
                Some(Gesture::Nudge(_)) => frame.escape_consumed = true,
                None => {}
            }
        }
        if enter
            && !typing
            && let Some(Gesture::Draft(draft)) = &self.gesture
            && is_open(draft.tool)
            && let Some(Gesture::Draft(draft)) = self.gesture.take()
        {
            self.finish_open(draft, false, frame, proj);
            return;
        }
        if backspace
            && !typing
            && let Some(Gesture::Draft(draft)) = &mut self.gesture
            && (is_open(draft.tool)
                || (matches!(draft.tool.spec().placement, Placement::Points(_)) && !draft.dragging))
        {
            draft.placed.pop();
            if draft.placed.is_empty() {
                self.gesture = None;
            }
            return;
        }
        if self.gesture.is_none()
            && !typing
            && !frame.selected.is_empty()
            && ui.input_mut(|input| crate::ui::shortcut::DUPLICATE_DRAWING.consume(input))
        {
            self.duplicate_selection(frame, main, panes);
            return;
        }
        if self.gesture.is_none() && !typing {
            if (delete || backspace) && !frame.selected.is_empty() {
                let ids = frame.selected.clone();
                frame.remove(&ids);
            } else if enter
                && let [id] = frame.selected[..]
                && frame.drawings.iter().any(|d| d.id() == id && !d.locked())
            {
                frame.open_properties = Some(id);
            }
        }
    }

    /// The button went down on the plot with the cursor in hand: selection answers the press,
    /// not the release, so a drag of empty chart lets go of what was selected.
    fn press(
        &mut self,
        point: Pos2,
        modifiers: egui::Modifiers,
        frame: &mut DrawingFrame,
        proj: &Projection,
    ) {
        let hit = (frame.tool == Tool::Cursor)
            .then(|| self.hit_test(frame, point, proj, true))
            .flatten();
        self.pressed = Some(Press {
            point,
            modifiers,
            selected: frame.selected.clone(),
            hit,
        });
        if frame.tool != Tool::Cursor
            || self.gesture.is_some()
            || (self.measure.is_some() && !modifiers.shift)
            // The text place and the cells of the one selected drawing are part of it,
            // wherever they reach.
            || self.text_at(frame, point, proj.pane).is_some()
            || self.table_cell_at(frame, point, proj).is_some()
        {
            return;
        }
        let measures = self.shift_measures(point, modifiers, frame, proj);
        match hit.filter(|_| !measures) {
            Some(hit) if !frame.is_selected(hit.id) => {
                let mut selection = if modifiers.command
                    && !selection_on_other_surface(frame, &frame.selected, proj.pane)
                {
                    frame.selected.clone()
                } else {
                    Vec::new()
                };
                selection.push(hit.id);
                frame.select = Some(selection);
            }
            // Even with none of this chart's selected: another chart's may be.
            None if !modifiers.command => {
                frame.select = Some(Vec::new());
            }
            _ => {}
        }
    }

    fn begin_drag(
        &mut self,
        press: Pos2,
        modifiers: egui::Modifiers,
        frame: &mut DrawingFrame,
        proj: &Projection,
    ) {
        // A drag is never followed by a click: the press ends here.
        let pressed = self.pressed.take();
        let modifiers = pressed.as_ref().map_or(modifiers, |press| press.modifiers);
        if Self::ends_measurement(frame) {
            return;
        }
        if let Some(Gesture::Draft(draft)) = &self.gesture {
            if proj.pane != draft.pane {
                return;
            }
            // A press while a draft waits for its next anchor: the anchor lands at release.
            self.begin_press_in_draft();
            return;
        }
        if self.measure_drag_started(press, modifiers, frame, proj) {
            return;
        }
        if frame.tool == Tool::Cursor {
            let Some(hit) = pressed.and_then(|press| press.hit) else {
                return;
            };
            // Pressing a drawing outside the selection selects it alone, or with Command adds
            // it; inside, the selection moves together.
            let selection = if frame.is_selected(hit.id) {
                frame.selected.clone()
            } else {
                let mut selection = if modifiers.command
                    && !selection_on_other_surface(frame, &frame.selected, proj.pane)
                {
                    frame.selected.clone()
                } else {
                    Vec::new()
                };
                selection.push(hit.id);
                frame.select = Some(selection.clone());
                selection
            };
            // Reshaping is of one drawing, which is left as the only one selected.
            if hit.part != Part::Body && selection != [hit.id] {
                frame.select = Some(vec![hit.id]);
            }
            if hit.locked {
                return;
            }
            let moving = hit.part == Part::Body;
            let copies = moving && modifiers.command;
            let mut originals: Vec<Drawing> = frame
                .drawings_after_commands()
                .into_iter()
                .filter(|drawing| {
                    drawing.pane() == proj.pane
                        && if moving {
                            selection.contains(&drawing.id())
                                && !drawing.locked()
                                && !(copies && drawing.is_ruler())
                        } else {
                            drawing.id() == hit.id
                        }
                })
                .collect();
            if copies {
                originals = originals
                    .into_iter()
                    .map(|drawing| {
                        let id = frame.copy_id(drawing.id());
                        drawing.with_id(id)
                    })
                    .collect();
            }
            if !originals.is_empty() {
                self.gesture = Some(Gesture::Edit(Edit {
                    currents: originals.clone(),
                    originals,
                    part: hit.part,
                    press,
                    copies,
                }));
            }
            return;
        }
        Self::replace_measurement(frame);
        let tool = frame.tool;
        if proj.pane.is_some() && !tool.allowed_in_pane() {
            return;
        }
        // The press's own modifiers, not `NONE`: a drawing placed by dragging is under the key
        // from the press on, and the anchor it starts from must be the boosted one too.
        let anchor = Self::anchor_for(tool, press, modifiers, frame, proj);
        self.gesture = Some(Gesture::Draft(Draft {
            tool,
            pane: proj.pane,
            placed: vec![anchor],
            rubber: anchor,
            dragging: true,
            opening_press: Some(press),
        }));
    }

    /// With Keep drawing off a tool is one-shot. The ruler's result is read after it is placed, so
    /// its one-shot ends at the next press: the measurement stays up until then, and the press
    /// puts the tool down (the workspace takes the measurement with it) instead of starting
    /// another. Reports whether it did.
    fn ends_measurement(frame: &mut DrawingFrame) -> bool {
        let ends = frame.tool == Tool::Ruler
            && !frame.keep_drawing
            && (frame.ruler_on_tab || frame.drawings.iter().any(Drawing::is_ruler));
        frame.put_down |= ends;
        ends
    }

    /// One measurement at a time, as on TradingView: with Keep drawing on, the press that starts
    /// the ruler's next measurement takes the last one off the chart.
    fn replace_measurement(frame: &mut DrawingFrame) {
        if frame.tool != Tool::Ruler {
            return;
        }
        let measured = frame.drawings.iter().filter(|drawing| drawing.is_ruler());
        frame
            .commands
            .extend(measured.map(|ruler| DrawingCommand::Remove(ruler.id())));
    }

    fn begin_press_in_draft(&mut self) {
        if let Some(Gesture::Draft(draft)) = &mut self.gesture {
            draft.dragging = true;
            draft.opening_press = None;
        }
    }

    fn continue_drag(
        &mut self,
        pointer: Pos2,
        modifiers: egui::Modifiers,
        frame: &DrawingFrame,
        proj: &Projection,
    ) {
        match &mut self.gesture {
            Some(Gesture::Edit(edit)) => {
                let target = match edit.part {
                    Part::Body => proj.anchor(pointer),
                    _ => Self::anchor_for(Tool::Cursor, pointer, modifiers, frame, proj),
                };
                edit.currents = edit
                    .originals
                    .iter()
                    .map(|original| {
                        let edited = edit::edited(
                            original,
                            edit.part,
                            edit.press,
                            pointer,
                            target,
                            proj,
                            modifiers.shift,
                        );
                        // Shift holds a Gann square's ratio of price to time while a corner moves.
                        if modifiers.shift {
                            edit::keep_ratio(original, edited, edit.part, proj)
                        } else {
                            edited
                        }
                    })
                    .collect();
            }
            Some(Gesture::Draft(draft)) if draft.dragging => {
                let tool = draft.tool;
                if tool.spec().placement == Placement::Freehand {
                    let anchor = Self::anchor_for(tool, pointer, modifiers, frame, proj);
                    draft.rubber = anchor;
                    // Measured sample to sample: a pointer resting beside its bar's middle
                    // adds nothing.
                    let far_enough = draft.placed.last().is_none_or(|last| {
                        proj.point(*last).distance(proj.point(anchor)) >= BRUSH_MIN_STEP
                    });
                    if far_enough && draft.placed.len() < MAX_POINTS {
                        draft.placed.push(anchor);
                    }
                } else {
                    let first = baseline(&draft.placed, proj);
                    let point = constrained(tool, first, pointer, modifiers.shift, proj);
                    draft.rubber = Self::anchor_for(tool, point, modifiers, frame, proj);
                }
            }
            _ => {}
        }
    }

    fn finish_drag(
        &mut self,
        at: Option<Pos2>,
        modifiers: egui::Modifiers,
        frame: &mut DrawingFrame,
        proj: &Projection,
    ) {
        match self.gesture.take() {
            Some(Gesture::Edit(edit)) if edit.copies => {
                frame.select = Some(edit.currents.iter().map(Drawing::id).collect());
                for mut copy in edit.currents {
                    copy.set_locked(false);
                    frame.commands.push(DrawingCommand::Add(copy));
                }
            }
            Some(Gesture::Edit(edit)) => frame.store_move(moved(edit.originals, edit.currents)),
            Some(Gesture::Draft(mut draft)) if draft.dragging => {
                draft.dragging = false;
                let tool = draft.tool;
                let placement = tool.spec().placement;
                if placement == Placement::Freehand {
                    self.commit_draft(draft, false, frame, proj);
                    return;
                }
                if placement == Placement::Single {
                    // Pressed and let go (with a wobble): the anchor is where it was pressed.
                    self.commit_draft(draft, false, frame, proj);
                    return;
                }
                let first = baseline(&draft.placed, proj);
                let release = at.map(|point| {
                    let point = constrained(tool, first, point, modifiers.shift, proj);
                    Self::anchor_for(tool, point, modifiers, frame, proj)
                });
                let opening = draft.opening_press;
                let dragged_far =
                    opening
                        .zip(at.zip(release))
                        .is_some_and(|(press, (at, anchor))| {
                            dragged_apart(press, at, draft.placed[0], anchor, proj)
                        });
                if let Some(anchor) = release
                    && (dragged_far || opening.is_none())
                {
                    draft.placed.push(anchor);
                }
                draft.rubber = release.unwrap_or(draft.rubber);
                self.after_placement(draft, frame, proj);
            }
            other => self.gesture = other,
        }
    }

    /// A draft has gained anchors: commit it if it is complete, else keep waiting.
    fn after_placement(&mut self, draft: Draft, frame: &mut DrawingFrame, proj: &Projection) {
        match draft.tool.spec().placement {
            Placement::Points(count) if draft.placed.len() >= usize::from(count) => {
                self.commit_draft(draft, false, frame, proj);
            }
            Placement::Open { .. } if draft.placed.len() >= MAX_POINTS => {
                self.commit_draft(draft, false, frame, proj);
            }
            _ => self.gesture = Some(Gesture::Draft(draft)),
        }
    }

    fn click(
        &mut self,
        point: Pos2,
        modifiers: egui::Modifiers,
        double: bool,
        frame: &mut DrawingFrame,
        proj: &Projection,
    ) {
        if Self::ends_measurement(frame) {
            return;
        }
        // A click while a draft waits for its next anchor.
        if let Some(Gesture::Draft(mut draft)) = self.gesture.take() {
            let tool = draft.tool;
            if is_open(tool) {
                if double {
                    // The first click of the double click already placed the last vertex.
                    self.finish_open(draft, false, frame, proj);
                    return;
                }
                // A click on the first vertex lands on it, however wide the bar it stands on.
                let landing = proj.point(Self::anchor_for(tool, point, modifiers, frame, proj));
                let closes = matches!(tool.spec().placement, Placement::Open { closable: true })
                    && draft.placed.len() >= 3
                    && draft.placed.first().is_some_and(|first| {
                        let first = proj.point(*first);
                        first.distance(point).min(first.distance(landing)) <= CLOSE_RADIUS
                    });
                if closes {
                    self.finish_open(draft, true, frame, proj);
                    return;
                }
            }
            let first = baseline(&draft.placed, proj);
            let point = constrained(tool, first, point, modifiers.shift, proj);
            draft
                .placed
                .push(Self::anchor_for(tool, point, modifiers, frame, proj));
            draft.dragging = false;
            self.after_placement(draft, frame, proj);
            return;
        }
        match frame.tool {
            Tool::Cursor => {
                let Some(press) = self.pressed.take() else {
                    return;
                };
                let (point, modifiers, before) = (press.point, press.modifiers, press.selected);
                // A click on a cell of the table that was already the one selected selects it;
                // a second edits it.
                if !modifiers.command
                    && let Some((id, row, column)) = self.table_cell_at(frame, point, proj)
                    && before == [id]
                {
                    self.table_cell = Some((id, row, column));
                    if double {
                        frame.double_click_hit = Some(id);
                        self.begin_cell_edit(id, row, column, None, frame, proj);
                    }
                    return;
                }
                // A click on the text place of the drawing that was already the one selected
                // edits its text, ahead of whatever line the text sits on.
                if !modifiers.command
                    && let Some(id) = self.text_at(frame, point, proj.pane)
                    && before == [id]
                    && self.begin_text_edit(id, frame, proj)
                {
                    if double {
                        frame.double_click_hit = Some(id);
                    }
                    return;
                }
                let hit = press.hit;
                if !modifiers.command {
                    self.toggle_notes(hit, point, frame, proj);
                }
                // Command (Ctrl) adds and takes away; a plain click, with Shift or not, selects
                // the one drawing.
                let selection = match (hit, modifiers.command) {
                    (Some(hit), true) => {
                        let mut selection = if selection_on_other_surface(frame, &before, proj.pane)
                        {
                            Vec::new()
                        } else {
                            before
                        };
                        if let Some(index) = selection.iter().position(|id| *id == hit.id) {
                            selection.remove(index);
                        } else {
                            selection.push(hit.id);
                        }
                        Some(selection)
                    }
                    (Some(hit), false) => Some(vec![hit.id]),
                    // Command on empty chart keeps the selection, whichever chart it is on.
                    (None, true) => None,
                    (None, false) => Some(Vec::new()),
                };
                if let Some(selection) = selection {
                    frame.select = Some(selection);
                }
                if double && let Some(hit) = hit {
                    // The click is the drawing's however it is answered: a locked one opens
                    // nothing, and a pin's note is written in place instead.
                    frame.double_click_hit = Some(hit.id);
                    if !hit.locked {
                        // A pin's note is written where it opens; the rest open their properties.
                        let in_place = frame.drawings.iter().any(|drawing| {
                            drawing.id() == hit.id
                                && drawing.edits_text_in_place()
                                && drawing
                                    .tool()
                                    .is_some_and(|tool| tool.caps().has(Caps::COLLAPSIBLE))
                        });
                        if !(in_place && self.begin_text_edit(hit.id, frame, proj)) {
                            frame.open_properties = Some(hit.id);
                        }
                    }
                }
            }
            tool => {
                if proj.pane.is_some() && !tool.allowed_in_pane() {
                    return;
                }
                Self::replace_measurement(frame);
                let anchor = Self::anchor_for(tool, point, modifiers, frame, proj);
                let draft = Draft {
                    tool,
                    pane: proj.pane,
                    placed: vec![anchor],
                    rubber: anchor,
                    dragging: false,
                    opening_press: None,
                };
                match tool.spec().placement {
                    // One click is the whole gesture for a dot and for a marker.
                    Placement::Freehand | Placement::Single => {
                        self.commit_draft(draft, false, frame, proj);
                    }
                    _ => self.gesture = Some(Gesture::Draft(draft)),
                }
            }
        }
    }

    /// A click on a pin opens its note, or shuts it when it is open; a click anywhere else shuts
    /// every note, except on the open note itself.
    fn toggle_notes(
        &mut self,
        hit: Option<Hit>,
        point: Pos2,
        frame: &DrawingFrame,
        proj: &Projection,
    ) {
        let pin = hit.and_then(|hit| {
            frame
                .drawings
                .iter()
                .find(|drawing| drawing.id() == hit.id)
                .filter(|drawing| {
                    drawing
                        .tool()
                        .is_some_and(|tool| tool.caps().has(Caps::COLLAPSIBLE))
                })
        });
        let Some(pin) = pin else {
            self.open_notes.clear();
            return;
        };
        let id = pin.id();
        let was_open = self.open_notes.contains(&id);
        let on_note = was_open
            && self
                .screen(pin, proj)
                .and_then(|screen| screen.popup.as_ref().map(|popup| popup.rect))
                .is_some_and(|rect| rect.contains(point));
        self.open_notes.clear();
        if was_open == on_note {
            // Opened, or the note itself was clicked and stays as it is.
            self.open_notes.insert(id);
        }
    }

    fn secondary_click(&mut self, point: Pos2, frame: &mut DrawingFrame, proj: &Projection) {
        self.open_menu(point, frame, proj);
    }

    /// Removes the drawing under the pointer, or the whole selection when it is part of it, as
    /// TradingView does, whatever tool is held. A locked drawing is not a target. Not while a drag or an Eraser sweep holds the drawings.
    fn middle_click(&mut self, point: Pos2, frame: &mut DrawingFrame, proj: &Projection) {
        if self.sweep.is_some() || matches!(self.gesture, Some(Gesture::Edit(_))) {
            frame.middle_claimed = true;
            return;
        }
        let hit = self.hit_test(frame, point, proj, true);
        frame.middle_claimed = hit.is_some();
        let Some(hit) = hit.filter(|hit| !hit.locked) else {
            return;
        };
        let ids = if frame.is_selected(hit.id) {
            frame
                .selected
                .iter()
                .copied()
                .filter(|id| {
                    frame
                        .drawings
                        .iter()
                        .find(|drawing| drawing.id() == *id)
                        .is_none_or(|drawing| drawing.is_on_pane(proj.pane))
                })
                .collect()
        } else {
            vec![hit.id]
        };
        frame.remove(&ids);
    }

    /// The held tool is being put down (a right-click on the plot or a script pane): an open
    /// shape (a polyline's documented alternative to a double-click) with two or more vertices
    /// is finished, and anything else half placed is let go.
    #[cfg(test)]
    pub(in crate::ui) fn release(&mut self, frame: &mut DrawingFrame, proj: &Projection) {
        self.release_with(frame, Some(proj), &[]);
    }

    /// [`Self::release`] over all the chart's surfaces: an open draft is finished with its own
    /// surface's projection.
    pub(in crate::ui) fn release_with<'p>(
        &mut self,
        frame: &mut DrawingFrame,
        main: Option<&Projection<'p>>,
        panes: &[Projection<'p>],
    ) {
        if let Some(Gesture::Draft(draft)) = &self.gesture
            && is_open(draft.tool)
            && draft.placed.len() >= 2
        {
            let pane = draft.pane;
            if let Some(proj) = projection_of(main, panes, pane) {
                if let Some(Gesture::Draft(draft)) = self.gesture.take() {
                    self.finish_open(draft, false, frame, proj);
                }
            } else {
                // The surface the draft was begun on has gone: abandon it rather than commit it
                // with another surface's projection.
                self.gesture = None;
            }
            return;
        }
        self.gesture = None;
    }

    /// Finishes a path or polyline: commits it when it has enough vertices, else drops it.
    fn finish_open(
        &mut self,
        mut draft: Draft,
        closed: bool,
        frame: &mut DrawingFrame,
        proj: &Projection,
    ) {
        // A double-click lands two clicks on one spot; keep one vertex.
        if let [.., previous, last] = draft.placed[..]
            && proj.point(previous).distance(proj.point(last)) < 2.0
        {
            draft.placed.pop();
        }
        self.commit_draft(draft, closed, frame, proj);
    }

    /// Turns a draft into a committed drawing (one command, one undo step), or drops it when
    /// its anchors make no shape.
    fn commit_draft(
        &mut self,
        draft: Draft,
        closed: bool,
        frame: &mut DrawingFrame,
        proj: &Projection,
    ) {
        self.gesture = None;
        let tool = draft.tool;
        let anchors = draft.placed;
        // Anchors that all land within a couple of pixels of the first make a shape nobody
        // can see or grab: treat the gesture as a mis-click.
        let spec = tool.spec();
        if matches!(
            spec.placement,
            Placement::Points(_) | Placement::Open { .. }
        ) && let Some(first) = anchors.first().map(|anchor| proj.point(*anchor))
            && anchors
                .iter()
                .all(|anchor| proj.point(*anchor).distance(first) < MIN_EXTENT)
        {
            return;
        }
        let id = frame.next_id;
        let built = if tool.caps().has(Caps::CONTENT) {
            // What was chosen is dropped where the click was: a picture at its own size, brought
            // to fit the plot.
            let Some(content) = frame.pending_content.clone() else {
                return;
            };
            // A dropped or pasted one is put in the plot's middle, not on a bar.
            let Some(first) = anchors.first().map(|anchor| proj.exact_point(*anchor)) else {
                return;
            };
            // Where its top-left corner goes, and (for a picture) the size the plot allows it.
            let (corner, content) = match content {
                crate::model::annotation::image_content::Content::Image(mut picture) => {
                    let rect = placed_rect(&picture, first, proj.plot);
                    picture.size = [rect.width(), rect.height()];
                    (
                        proj.anchor(rect.left_top()),
                        crate::model::annotation::image_content::Content::Image(picture),
                    )
                }
                crate::model::annotation::image_content::Content::Link(card) => {
                    let rect = placed_card_rect(&card, first, proj.plot);
                    (
                        proj.anchor(rect.left_top()),
                        crate::model::annotation::image_content::Content::Link(card),
                    )
                }
            };
            Drawing::build_with(tool, id, &[corner], frame.style_for(tool), &content)
        } else if tool.caps().has(Caps::POSITION) && anchors.len() == 1 {
            // A position is a click: its target, stop and width come from what is on screen.
            forecast_shapes::sized_position(tool, anchors[0], proj)
                .and_then(|sized| Drawing::build(tool, id, &sized, frame.style_for(tool)))
        } else if tool.caps().has(Caps::BARS) {
            // A bars pattern copies the bars the chart draws between its first two clicks and sets
            // them down at the third.
            forecast_shapes::captured_pattern(&anchors, frame.daily, proj)
                .and_then(|geometry| Drawing::from_geometry(id, geometry, frame.style_for(tool)))
        } else {
            Drawing::build(tool, id, &anchors, frame.style_for(tool))
        };
        let Some(mut drawing) = built else {
            return;
        };
        drawing.set_pane(draft.pane);
        drawing.smooth_stroke();
        if closed && let Some(Geometry::Polyline { closed, .. }) = drawing.geometry_mut() {
            *closed = true;
        }
        frame.next_id += 1;
        if tool.caps().has(Caps::TEXT_FIRST) {
            // Nothing without its text: the editor opens, and the drawing is added with what is
            // typed. Escape leaves nothing behind.
            self.begin_draft_text_edit(drawing, frame, proj);
        } else {
            frame.commands.push(DrawingCommand::Add(drawing));
            frame.select = Some(vec![id]);
            if tool.caps().has(Caps::TABLE) {
                // Its first cell takes the keyboard as soon as the table is on the chart.
                self.pending_cell = Some((id, 0));
            }
        }
        if frame.hide_all {
            frame.reveal_all = true;
        }
        if tool.caps().has(Caps::CONTENT) {
            // What was chosen is used up: the next one is chosen again.
            frame.content_used = true;
            frame.put_down = true;
        } else if !frame.keep_drawing && tool != Tool::Ruler {
            // The ruler is read once placed, so its one-shot ends at the next press instead
            // (`ends_measurement`).
            frame.put_down = true;
        }
    }

    /// `pointer` is where the pointer is over the plot itself: `None` while something floating
    /// over the chart (a menu) covers it, so the chart does not claim the cursor over it.
    /// The pointer over `part` of `drawing`: a handle that goes one way only shows that way.
    fn handle_cursor(&self, drawing: Option<&Drawing>, part: Part) -> CursorIcon {
        match (drawing.and_then(Drawing::tool), part) {
            (Some(Tool::ParallelChannel), Part::Anchor(2))
            | (Some(Tool::LongPosition | Tool::ShortPosition), Part::Anchor(1 | 2)) => {
                CursorIcon::ResizeVertical
            }
            // A rotated rectangle's width is dragged square to its axis, whatever its tilt.
            (Some(Tool::RotatedRectangle), Part::Anchor(2)) => drawing
                .and_then(|drawing| self.cache.get(&drawing.id()))
                .and_then(|entry| entry.screen.as_ref())
                .and_then(|screen| match screen.handles.as_slice() {
                    [a, b, ..] => Some(resize_toward((b.pos - a.pos).rot90())),
                    _ => None,
                })
                .unwrap_or(CursorIcon::Default),
            _ => part_cursor(part),
        }
    }

    fn set_cursor(
        &self,
        ui: &egui::Ui,
        pointer: Option<Pos2>,
        frame: &DrawingFrame,
        hover_pane: Option<Option<u64>>,
    ) {
        let icon = match &self.gesture {
            Some(Gesture::Edit(edit)) if edit.part == Part::Body => Some(CursorIcon::Grabbing),
            Some(Gesture::Edit(edit)) => Some(self.handle_cursor(edit.currents.first(), edit.part)),
            Some(Gesture::Draft(_)) => Some(CursorIcon::Crosshair),
            Some(Gesture::Nudge(_)) => None,
            None if hover_pane.is_none() => None,
            None if self.is_measuring() => Some(CursorIcon::Crosshair),
            None if frame.erases() && self.erase_blocked => Some(CursorIcon::NotAllowed),
            None if frame.erases() => Some(CursorIcon::Crosshair),
            None if frame.tool != Tool::Cursor => Some(CursorIcon::Crosshair),
            None if pointer.is_some_and(|point| {
                hover_pane.is_some_and(|pane| self.text_at(frame, point, pane).is_some())
            }) =>
            {
                Some(CursorIcon::Text)
            }
            // A locked drawing can only be picked, wherever on it the pointer is.
            None => self.hover.map(|hit| {
                let drawing = frame.drawings.iter().find(|drawing| drawing.id() == hit.id);
                self.handle_cursor(drawing, if hit.locked { Part::Body } else { hit.part })
            }),
        };
        if let Some(icon) = icon {
            ui.ctx().set_cursor_icon(icon);
        }
    }

    // MARK: Painting

    /// Asks for a tag on an axis. A price on one pane, and a time, are each tagged once.
    fn add_tag(&mut self, pane: Option<u64>, tag: shape::Tag) {
        let known = self.tags.iter().any(|seen| match (&seen.tag, &tag) {
            (shape::Tag::Time { time_ms: a, .. }, shape::Tag::Time { time_ms: b, .. }) => a == b,
            _ => false,
        }) || matches!(tag, shape::Tag::Price { price, .. } if self.tags.iter().any(|seen| {
            seen.surface == pane
                && matches!(seen.tag, shape::Tag::Price { price: known, .. } if known == price)
        }));
        if !known {
            self.tags.push(SurfaceTag { surface: pane, tag });
        }
    }

    /// Marks the selected drawing's points on the axes: a tag for each price and time, and the
    /// stretch between them. Taken from the points, so it stays with the drawing scrolled out
    /// of sight.
    fn mark_axes(&mut self, proj: &Projection, drawing: &Drawing) {
        let color = drawing.style().map_or_else(
            || theme::text_secondary().to_array(),
            |style| style.stroke.color,
        );
        let color = [color[0], color[1], color[2], u8::MAX];
        let (times, prices) = drawing.axis_values();
        let span = |values: &[f32]| {
            let low = values.iter().copied().fold(f32::INFINITY, f32::min);
            let high = values.iter().copied().fold(f32::NEG_INFINITY, f32::max);
            (high > low).then_some((low, high))
        };
        let on_bars = drawing.stands_on_bars();
        let mut xs = Vec::with_capacity(times.len());
        for time_ms in times {
            let x = proj
                .place(
                    Anchor {
                        time_ms,
                        price: 0.0,
                    },
                    on_bars,
                )
                .x;
            // A point on a bar is named after that bar, as a line's own tag is.
            let time_ms = if on_bars {
                proj.times.open_of(time_ms)
            } else {
                time_ms
            };
            xs.push(x);
            if x >= proj.plot.left() && x <= proj.plot.right() {
                self.add_tag(proj.pane, shape::Tag::Time { x, time_ms, color });
            }
        }
        let mut ys = Vec::with_capacity(prices.len());
        for price in prices {
            let y = proj.scale.y(price);
            ys.push(y);
            if y >= proj.plot.top() && y <= proj.plot.bottom() {
                self.add_tag(proj.pane, shape::Tag::Price { y, price, color });
            }
        }
        self.bands.push(shape::AxisBand {
            pane: proj.pane,
            times: span(&xs),
            prices: span(&ys),
            color,
        });
    }

    /// A frame of the price plot alone: its drawings (the ones being edited at their live
    /// position) and any draft.
    #[cfg(test)]
    pub(in crate::ui) fn paint(
        &mut self,
        painter: &Painter,
        proj: &Projection,
        frame: &DrawingFrame,
    ) {
        self.tags.clear();
        self.bands.clear();
        self.textures.begin();
        self.paint_surface(painter, proj, frame);
        self.textures.end();
    }

    /// Starts a frame's drawings pass over every surface: clears the axis tags, starts the
    /// picture textures used by all surfaces, and drops the cached screen shapes and text boxes
    /// of drawings whose surface is not in `active` this frame (a removed pane no longer keeps
    /// its drawings' cache alive).
    pub(in crate::ui) fn begin_paint_frame(
        &mut self,
        active: &[Option<u64>],
        drawings: &[Drawing],
    ) {
        self.tags.clear();
        self.bands.clear();
        self.textures.begin();
        let active: HashSet<Option<u64>> = active.iter().copied().collect();
        self.cache
            .retain(|_, entry| active.contains(&entry.key.pane));
        let on_active_surface = |id: u64| {
            drawings
                .iter()
                .find(|drawing| drawing.id() == id)
                .is_some_and(|drawing| active.contains(&drawing.pane()))
        };
        self.text_boxes.retain(|id, _| on_active_surface(*id));
        self.plates.retain(|id, _| on_active_surface(*id));
    }

    /// Ends the drawings pass begun by [`Self::begin_paint_frame`].
    pub(in crate::ui) fn end_paint_frame(&mut self) {
        self.textures.end();
    }

    /// Paints one surface's drawings, its draft or edit and text preview, clipped to its plot.
    /// Only drawings belonging to `proj.pane` are drawn; a drawing pinned to a pane with no
    /// surface is never shown.
    #[cfg(test)]
    pub(in crate::ui) fn paint_surface(
        &mut self,
        painter: &Painter,
        proj: &Projection,
        frame: &DrawingFrame,
    ) {
        self.paint_pane(painter, proj, frame, Pass::All);
    }

    /// Paints one pane's drawings. A script pane paints them in two passes, around what the
    /// script draws: the shapes under it ([`Pass::Under`]), as on TradingView, and over it
    /// whatever is being worked on ([`Pass::Over`]): handles, a draft, a measurement.
    pub(in crate::ui) fn paint_pane(
        &mut self,
        painter: &Painter,
        proj: &Projection,
        frame: &DrawingFrame,
        pass: Pass,
    ) {
        let surface = proj.pane;
        let clipped = painter.with_clip_rect(proj.plot);
        // The gesture is borrowed while painting, so it is lifted out and put back.
        let gesture = self.gesture.take();
        let gesture_surface = match &gesture {
            Some(Gesture::Draft(draft)) => Some(draft.pane),
            Some(Gesture::Edit(edit)) => Some(
                edit.originals
                    .first()
                    .and_then(Drawing::pane)
                    .or_else(|| edit.currents.first().and_then(Drawing::pane)),
            ),
            Some(Gesture::Nudge(nudge)) => Some(nudge.originals.first().and_then(Drawing::pane)),
            None => None,
        };
        let on_surface = gesture_surface == Some(surface);
        let moving: &[Drawing] = match &gesture {
            Some(Gesture::Edit(edit)) if on_surface => &edit.currents,
            Some(Gesture::Nudge(nudge)) if on_surface => &nudge.currents,
            _ => &[],
        };
        let editing: HashMap<u64, &Drawing> = moving
            .iter()
            .map(|drawing| (drawing.id(), drawing))
            .collect();
        let hovered = self.hover.map(|hit| hit.id);
        let single = frame.selected.len() == 1;
        let mut live = HashSet::new();
        // Input queues commands before painting; the workspace persists them after the frame.
        // Paint that same resulting state so completing an edit is visually continuous.
        let drawings = if frame.commands.is_empty() {
            Cow::Borrowed(&*frame.drawings)
        } else {
            Cow::Owned(frame.drawings_after_commands())
        };
        for stored in drawings.iter() {
            if !frame.shows_on(stored, surface) {
                if stored.is_on_pane(surface) {
                    self.text_boxes.remove(&stored.id());
                    self.plates.remove(&stored.id());
                }
                continue;
            }
            live.insert(stored.id());
            let drawing = match (editing.get(&stored.id()), frame.preview) {
                (Some(current), _) => *current,
                (None, Some(preview)) if preview.id() == stored.id() => preview,
                _ => stored,
            };
            let id = drawing.id();
            let selected = frame.is_selected(id);
            let emphasized = selected || hovered == Some(id);
            // What a sweep has passed over is about to go: drawn faint.
            let marked = self.is_marked_for_erasing(id);
            let faint;
            let painter = if marked {
                let mut dimmed = clipped.clone();
                dimmed.set_opacity(0.3);
                faint = dimmed;
                &faint
            } else {
                &clipped
            };
            self.paint_drawing(
                painter,
                proj,
                drawing,
                Marks::new(emphasized, selected && single, false),
                pass,
                frame.backdrop,
            );
            // After the drawing, whose own tag wins at a price both name.
            if selected && single && pass != Pass::Over && drawing.pane() == proj.pane {
                self.mark_axes(proj, drawing);
            }
        }
        // The copies being dragged are not among the drawings until they are let go.
        if let Some(Gesture::Edit(edit)) = &gesture
            && edit.copies
            && on_surface
        {
            for copy in &edit.currents {
                live.insert(copy.id());
                self.paint_drawing(
                    &clipped,
                    proj,
                    copy,
                    Marks::new(true, false, false),
                    pass,
                    frame.backdrop,
                );
            }
        }
        // Remember what is drawn on other surfaces so this pass keeps its cache and boxes.
        let belongs_elsewhere = |id: u64| {
            drawings
                .iter()
                .find(|drawing| drawing.id() == id)
                .is_some_and(|drawing| !drawing.is_on_pane(surface))
        };
        self.cache
            .retain(|id, entry| live.contains(id) || entry.key.pane != surface);
        self.text_boxes
            .retain(|id, _| live.contains(id) || belongs_elsewhere(*id));
        self.plates
            .retain(|id, _| live.contains(id) || belongs_elsewhere(*id));

        if pass != Pass::Under {
            if let Some(Gesture::Draft(draft)) = &gesture
                && on_surface
            {
                self.paint_draft(&clipped, proj, frame, draft);
            }
            // A measurement belongs to the main chart.
            if surface.is_none()
                && let Some(measure) = self.measure_drawing()
            {
                let draft = self.is_measuring();
                self.paint_drawing(
                    &clipped,
                    proj,
                    &measure,
                    Marks::new(false, false, draft),
                    Pass::All,
                    frame.backdrop,
                );
            }
            // The picture waiting to be placed follows the pointer, faint, where a click would put
            // it on the main plot (never from a pointer resting over a script pane).
            if surface.is_none()
                && frame.tool.caps().has(Caps::CONTENT)
                && let Some(content) = &frame.pending_content
                && let Some(point) = self.pointer.filter(|point| proj.plot.contains(*point))
            {
                match content {
                    crate::model::annotation::image_content::Content::Image(picture) => {
                        let rect = placed_rect(picture, point, proj.plot);
                        draw::draw_picture(
                            &clipped,
                            &mut self.textures,
                            rect,
                            &picture.asset,
                            &picture.name,
                            0.55,
                        );
                    }
                    crate::model::annotation::image_content::Content::Link(card) => {
                        let rect = placed_card_rect(card, point, proj.plot);
                        crate::ui::drawing::content::card::paint(&clipped, rect, card, 0.55, None);
                    }
                }
            }
            // A drawing waiting for its text is shown as it will be, growing as it is typed into.
            if let Some(preview) = self
                .text_edit
                .as_ref()
                .and_then(text_edit::TextEditing::preview)
                && preview.is_on_pane(surface)
            {
                self.paint_drawing(
                    &clipped,
                    proj,
                    &preview,
                    Marks::new(true, true, true),
                    Pass::All,
                    frame.backdrop,
                );
            }
        }
        drop(editing);
        self.gesture = gesture;
    }

    /// Tints what the selected drawing covers of `proj`'s price axis and of the time axis. Goes
    /// under the axes' tags.
    pub(in crate::ui) fn paint_axis_bands(
        &self,
        painter: &Painter,
        rect: Rect,
        plot: Rect,
        proj: &Projection,
        style: &crate::ui::chart::canvas::CanvasStyle,
    ) {
        for band in self.bands.iter().filter(|band| band.pane == proj.pane) {
            draw::paint_axis_band(painter, *band, rect, plot, proj.plot, style);
        }
    }

    /// Paints the tags the drawings painted this frame asked for on the price and time axes.
    /// `plot` is the main price plot, whose right edge and x range the shared axis column and
    /// time axis follow; each surface's price tags are stacked inside its own `proj.plot`, so a
    /// script pane's tags stay on the pane and are not clamped into the main chart. A price tag is
    /// placed in the axis's column like the card's own tags, clear of `avoid` (the last price's
    /// tag) and of its neighbours — even on an axis too full to spread them, where the last price
    /// wins.
    #[allow(clippy::too_many_arguments)]
    pub(in crate::ui) fn paint_tags(
        &self,
        painter: &Painter,
        rect: Rect,
        plot: Rect,
        proj: &Projection,
        style: &crate::ui::chart::canvas::CanvasStyle,
        time_text: &dyn Fn(i64) -> String,
        avoid: Option<TagBand>,
    ) {
        let mut prices = Vec::new();
        for tagged in &self.tags {
            if tagged.surface != proj.pane {
                continue;
            }
            match tagged.tag {
                Tag::Price { y, price, color } => prices.push((
                    y,
                    series::color(color).to_opaque(),
                    proj.axis_tag_label(price),
                )),
                Tag::Time { x, time_ms, color } => time_tag::paint(
                    painter,
                    plot,
                    rect,
                    x,
                    time_text(time_ms),
                    series::color(color).to_opaque(),
                    style,
                ),
            }
        }
        let half = style.tag_half_height();
        // A script pane's tags are on the pane's own vertical range, not the main plot's.
        let area = proj.plot;
        let placed = spread(prices, half, area, avoid);
        // An axis too full for the tags it holds leaves them over the last price; a drawing's tag
        // is the one thing that may never hide it.
        let placed = match avoid {
            Some(band) => keep_clear(placed, band, half, area),
            None => placed,
        };
        for (y, fill, label) in placed {
            draw::paint_price_tag(painter, y, &label, fill, rect, plot, style);
        }
    }
    fn paint_draft(
        &mut self,
        painter: &Painter,
        proj: &Projection,
        frame: &DrawingFrame,
        draft: &Draft,
    ) {
        let tool = draft.tool;
        let mut anchors = draft.placed.clone();
        if tool.spec().placement != Placement::Freehand {
            anchors.push(draft.rubber);
        }
        let preview = match tool {
            Tool::Ruler => Some(Drawing::Ruler {
                id: 0,
                a: draft.placed[0],
                b: draft.rubber,
            }),
            Tool::Brush => Drawing::build(Tool::Brush, 0, &anchors, frame.style_for(tool)),
            _ => {
                let geometry = if tool.caps().has(Caps::POSITION) {
                    // Sized from the view as it will be when placed.
                    anchors
                        .last()
                        .and_then(|last| forecast_shapes::sized_position(tool, *last, proj))
                        .and_then(|sized| Geometry::from_anchors(tool, &sized))
                } else if tool.caps().has(Caps::BARS) {
                    forecast_shapes::bars_preview(&anchors, proj)
                } else {
                    Geometry::preview(tool, &anchors)
                };
                geometry.map(|geometry| Drawing::Shape {
                    id: 0,
                    geometry,
                    style: frame.style_for(tool),
                    text: String::new(),
                    locked: false,
                    hidden: false,
                    visibility: Default::default(),
                    filing: Default::default(),
                    pane: draft.pane,
                })
            }
        };
        let Some(mut preview) = preview else {
            return;
        };
        preview.set_pane(draft.pane);
        preview.smooth_stroke();
        // Handles on the placed anchors, except for a freehand stroke, which has none.
        let handles = tool.spec().placement != Placement::Freehand;
        self.paint_drawing(
            painter,
            proj,
            &preview,
            Marks::new(true, handles, true),
            Pass::All,
            frame.backdrop,
        );
        // A closable shape shows where a click would close it.
        if matches!(tool.spec().placement, Placement::Open { closable: true })
            && draft.placed.len() >= 3
        {
            let first = proj.point(draft.placed[0]);
            let near = proj.point(draft.rubber).distance(first) <= CLOSE_RADIUS;
            if near {
                let ring = egui::Stroke::new(1.5, render::mark_color(frame.backdrop.at(first.y)));
                painter.circle_stroke(first, CLOSE_RADIUS, ring);
            }
        }
    }

    fn paint_drawing(
        &mut self,
        painter: &Painter,
        proj: &Projection,
        drawing: &Drawing,
        marks: Marks,
        pass: Pass,
        backdrop: Backdrop,
    ) {
        let Marks {
            emphasized,
            with_handles,
            draft,
        } = marks;
        match drawing {
            Drawing::Ruler { .. } if pass == Pass::Over => {}
            Drawing::Ruler { a, b, .. } => {
                let readout = RulerReadout::new(
                    a.price,
                    b.price,
                    proj.times.bars_between(a.time_ms, b.time_ms),
                    (b.time_ms - a.time_ms) / 1000,
                );
                render::draw_ruler(
                    painter,
                    proj.plot,
                    ruler_rect(*a, *b, proj),
                    &readout,
                    proj.format,
                    draft,
                    (emphasized && !draft).then_some(backdrop),
                );
            }
            Drawing::Brush { .. } | Drawing::Shape { .. } => {
                // A draft is rebuilt every frame as it grows; a placed drawing is cached.
                let screen = if draft {
                    shape::build(drawing, proj).map(Arc::new)
                } else {
                    self.screen(drawing, proj)
                };
                // Nothing showing means nothing to click: forget where the text was. The text
                // and labels a click can find are those of the pane the drawing is on.
                let own = drawing.pane() == proj.pane;
                let Some(screen) = screen.filter(|screen| screen.shows_on(proj.plot)) else {
                    if !draft && own {
                        self.text_boxes.remove(&drawing.id());
                        self.plates.remove(&drawing.id());
                    }
                    return;
                };
                if !draft && pass != Pass::Over {
                    for tag in &screen.tags {
                        self.add_tag(proj.pane, *tag);
                    }
                }
                // Over what the script draws: the handles of what is picked or hovered, and
                // nothing else.
                if pass == Pass::Over {
                    if with_handles || (emphasized && !draft) {
                        paint_grips(painter, &screen, drawing.locked(), backdrop);
                    }
                    return;
                }
                let text = if self
                    .text_edit
                    .as_ref()
                    .is_some_and(|editing| editing.id == drawing.id())
                {
                    draw::TextMode::Editing
                } else if with_handles
                    && !draft
                    && !drawing.locked()
                    && drawing.edits_text_in_place()
                {
                    draw::TextMode::Invite
                } else {
                    draw::TextMode::Text
                };
                let mut plates = Vec::new();
                let text_box = draw::paint(
                    painter,
                    &screen,
                    drawing,
                    proj,
                    draw::Emphasis {
                        emphasized: emphasized && !draft,
                        selected: with_handles,
                        text,
                        open: !draft && self.open_notes.contains(&drawing.id()),
                        cell: self
                            .table_cell
                            .filter(|(id, ..)| !draft && *id == drawing.id())
                            .map(|(_, row, column)| (row, column)),
                        divider: self
                            .hover
                            .filter(|hit| !draft && hit.id == drawing.id())
                            .map(|hit| hit.part)
                            .filter(|part| matches!(part, Part::Column(_) | Part::Row(_))),
                    },
                    &mut self.textures,
                    &mut plates,
                );
                if !draft && own {
                    self.plates.insert(drawing.id(), plates);
                    match text_box {
                        Some(found) => {
                            self.text_boxes.insert(drawing.id(), found);
                        }
                        None => {
                            self.text_boxes.remove(&drawing.id());
                        }
                    }
                }
                // Hovered and selected drawings show their handles, over the script's plots on a
                // pane.
                if pass != Pass::Under && (with_handles || (emphasized && !draft)) {
                    paint_grips(painter, &screen, drawing.locked(), backdrop);
                }
            }
            Drawing::Unreadable(_) => {}
        }
    }
}

impl DrawingLayer {
    /// Puts the waiting picture in the middle of the plot when the workspace says it arrived by
    /// a drop or a paste, instead of waiting for a click.
    fn place_waiting_content(&mut self, frame: &mut DrawingFrame, proj: &Projection) {
        if !frame.place_pending || frame.pending_content.is_none() {
            return;
        }
        frame.place_pending = false;
        let (tool, size) = match frame.pending_content.clone().expect("checked above") {
            crate::model::annotation::image_content::Content::Image(picture) => (
                Tool::Image,
                placed_rect(&picture, proj.plot.center(), proj.plot).size(),
            ),
            crate::model::annotation::image_content::Content::Link(card) => (
                Tool::Post,
                placed_card_rect(&card, proj.plot.center(), proj.plot).size(),
            ),
        };
        let at = proj.anchor(proj.plot.center() - size / 2.0);
        let draft = Draft {
            tool,
            pane: None,
            placed: vec![at],
            rubber: at,
            dragging: false,
            opening_press: None,
        };
        self.commit_draft(draft, false, frame, proj);
    }

    /// Swaps the picture of a drawing for the one the user chose: the same place, the same
    /// width and the same opacity, one undo step. A picture of another shape takes the shape
    /// that suits it, from the same top-left corner, unless the drawing was told not to keep it.
    fn replace_picture(&mut self, frame: &mut DrawingFrame) {
        let Some((id, content)) = frame.replace_with.take() else {
            return;
        };
        let Some(drawing) = frame
            .drawings
            .iter()
            .find(|drawing| drawing.id() == id && !drawing.locked())
        else {
            return;
        };
        let mut changed = drawing.clone();
        let Some(Geometry::Image(image)) = changed.geometry_mut() else {
            return;
        };
        image.name.clone_from(&content.name);
        image.swap_picture(&content);
        frame.commands.push(DrawingCommand::Replace {
            id,
            drawing: changed,
        });
    }
}

/// The rectangle a picture takes when it is dropped with its top-left corner at `at`: the size it
/// starts at, scaled down to at most 40 % of the plot's width and half its height, and moved back
/// onto the plot if that would put it over an edge.
fn placed_rect(
    picture: &crate::model::annotation::image_content::ImageContent,
    at: Pos2,
    plot: Rect,
) -> Rect {
    let (width, height) = (picture.size[0].max(1.0), picture.size[1].max(1.0));
    let scale = (plot.width() * 0.4 / width)
        .min(plot.height() * 0.5 / height)
        .min(1.0);
    let size = egui::vec2((width * scale).max(24.0), (height * scale).max(24.0));
    let left = at.x.min(plot.right() - size.x).max(plot.left());
    let top = at.y.min(plot.bottom() - size.y).max(plot.top());
    Rect::from_min_size(Pos2::new(left, top), size)
}

/// The rectangle a card takes when it is dropped with its top-left corner at `at`: its own size,
/// moved back onto the plot if that would put it over an edge.
fn placed_card_rect(
    card: &crate::model::annotation::link_card::LinkCard,
    at: Pos2,
    plot: Rect,
) -> Rect {
    let size = egui::vec2(
        card.size[0].min(plot.width()),
        card.size[1].min(plot.height()),
    );
    let left = at.x.min(plot.right() - size.x).max(plot.left());
    let top = at.y.min(plot.bottom() - size.y).max(plot.top());
    Rect::from_min_size(Pos2::new(left, top), size)
}

/// Whether a tool collects any number of vertices (a path or polyline).
fn is_open(tool: Tool) -> bool {
    matches!(tool.spec().placement, Placement::Open { .. })
}
