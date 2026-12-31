//! Navigation through real pointer events: that a drag follows the pointer, that each part of the
//! chart answers its own gesture, and that moving the view never edits a drawing or the data.

use super::*;
use crate::model::chart::viewport::{
    DEFAULT_VISIBLE, MIN_BARS_AHEAD, MIN_VISIBLE, VERTICAL_ENGAGE,
};
use crate::model::{Anchor, Drawing, IndicatorConfig, Tool};
use crate::service::work_queue::wait_until;
use crate::ui::chart::card::view::Eased;
use crate::ui::replay::overlay::{PickKind, ReplayChartFrame};
use eframe::egui::Modifiers;

const HOUR: i64 = 3_600_000;
const SIZE: Vec2 = Vec2::new(760.0, 520.0);

fn series(count: usize) -> Vec<Kline> {
    (0..count)
        .map(|index| {
            let close = 100.0 + (index as f64 * 0.7).sin() * 20.0 + index as f64 * 0.5;
            Kline {
                open_time: index as i64 * HOUR,
                close_time: (index as i64 + 1) * HOUR - 1,
                open: close - 1.0,
                high: close + 2.0,
                low: close - 3.0,
                close,
                volume: 10.0 + index as f64,
            }
        })
        .collect()
}

/// A chart on a window that takes pointer events.
struct Rig {
    ctx: egui::Context,
    card: ChartCard,
    candles: Vec<Kline>,
    drawings: Vec<Drawing>,
    scale_mode: PriceScaleMode,
    tool: Tool,
    /// The workspace's cursor, as the drawing layer is told it.
    cursor_mode: crate::model::CursorMode,
    /// Whether the drawing layer was told a long touch is not a right-click, last frame.
    long_press_values: bool,
    selected: Vec<u64>,
    time: f64,
    rect: Rect,
    commands: usize,
    /// The cursor the last frame asked for.
    cursor: egui::CursorIcon,
    /// The chart is in "drag over bars" mode, and what it answered with the last time.
    selecting: bool,
    picked_range: Option<(i64, i64)>,
    /// An Escape was spent by the card, so the workspace's own Escape would not also act.
    escape_consumed: bool,
    /// The window has the keyboard focus.
    focused: bool,
    /// The keys held down, as the window reports them.
    modifiers: Modifiers,
    sent_modifiers: Modifiers,
    /// Whether a drawing tool stays armed after a drawing is placed.
    keep_drawing: bool,
    /// How many times the card asked for the held tool to be put down.
    put_downs: usize,
    /// The chart menu the last frame asked for.
    menu: Option<ContextRequest>,
    /// Drawings added, replaced or styled and ids removed by commands since the test last
    /// cleared them.
    added: Vec<Drawing>,
    replaced: Vec<Drawing>,
    removed: Vec<u64>,
    /// The last drawing whose properties the layer asked to open.
    opened: Option<u64>,
    /// The shapes the last frame painted, for checking which surface was drawn on.
    shapes: Vec<egui::epaint::ClippedShape>,
}

impl Rig {
    fn new() -> Self {
        let mut card = ChartCard::default();
        card.set_timeframe(Timeframe::HOUR_1);
        let mut rig = Self {
            ctx: egui::Context::default(),
            card,
            candles: series(400),
            drawings: Vec::new(),
            scale_mode: PriceScaleMode::Regular,
            tool: Tool::Cursor,
            cursor_mode: crate::model::CursorMode::Cross,
            long_press_values: false,
            selected: Vec::new(),
            time: 0.0,
            rect: Rect::NOTHING,
            commands: 0,
            cursor: egui::CursorIcon::Default,
            selecting: false,
            picked_range: None,
            escape_consumed: false,
            focused: true,
            modifiers: Modifiers::NONE,
            sent_modifiers: Modifiers::NONE,
            keep_drawing: true,
            put_downs: 0,
            menu: None,
            added: Vec::new(),
            replaced: Vec::new(),
            removed: Vec::new(),
            opened: None,
            shapes: Vec::new(),
        };
        rig.frames(&[]);
        rig
    }

    fn frame(&mut self, mut events: Vec<egui::Event>) {
        self.time += 0.016;
        if self.modifiers != self.sent_modifiers {
            events.insert(0, egui::Event::ModifiersChanged(self.modifiers));
            self.sent_modifiers = self.modifiers;
        }
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SIZE)),
            time: Some(self.time),
            events,
            focused: self.focused,
            ..Default::default()
        };
        let (card, candles, drawings, scale_mode) = (
            &mut self.card,
            &self.candles,
            &self.drawings,
            self.scale_mode,
        );
        let (tool, selected) = (self.tool, self.selected.clone());
        let (selecting, cursor_mode) = (self.selecting, self.cursor_mode);
        let keep_drawing = self.keep_drawing;
        let (mut rect, mut commands) = (Rect::NOTHING, 0);
        let (mut put_down, mut menu) = (false, None);
        let mut picked = None;
        let mut consumed = false;
        let mut long_press = false;
        let mut selected_now = None;
        let mut opened = None;
        let mut frame_commands: Vec<crate::model::DrawingCommand> = Vec::new();
        let mut output = self.ctx.run_ui(input, |ui| {
            let mut frame = DrawingFrame::new(drawings, tool, None, 100)
                .with_selection(selected.clone())
                .with_cursor(cursor_mode)
                .with_behavior(crate::model::MagnetMode::default(), keep_drawing);
            let mut replay = ReplayChartFrame {
                selecting,
                active: false,
                picked_ms: None,
                picked_range: None,
            };
            let pointer = card.body(
                ui,
                "BTCUSDT",
                candles,
                None,
                None,
                scale_mode,
                DataSource::Binance,
                &IndicatorConfig::default(),
                None,
                1,
                &mut frame,
                &mut replay,
            );
            rect = pointer.rect.unwrap_or(Rect::NOTHING);
            menu = pointer.context;
            put_down = frame.put_down;
            commands = frame.commands.len();
            selected_now = frame.select.take();
            opened = frame.open_properties;
            frame_commands = std::mem::take(&mut frame.commands);
            picked = replay.picked_range;
            consumed = frame.escape_consumed;
            long_press = frame.long_press_values;
        });
        output.textures_delta.clear();
        self.cursor = output.platform_output.cursor_icon;
        self.rect = rect;
        self.commands += commands;
        self.shapes = output.shapes;
        for command in frame_commands {
            match command {
                crate::model::DrawingCommand::Add(drawing) => self.added.push(drawing),
                crate::model::DrawingCommand::Replace { drawing, .. }
                | crate::model::DrawingCommand::Style { drawing, .. } => {
                    self.replaced.push(drawing)
                }
                crate::model::DrawingCommand::ReplaceUnchanged(moved) => {
                    self.replaced.extend(moved.into_iter().map(|(_, to)| to));
                }
                crate::model::DrawingCommand::Remove(id) => self.removed.push(id),
                _ => {}
            }
        }
        if let Some(selected_now) = selected_now {
            self.selected = selected_now;
        }
        if opened.is_some() {
            self.opened = opened;
        }
        self.long_press_values = long_press;
        self.menu = menu;
        if put_down {
            // What the workspace does with the card's request.
            self.put_downs += 1;
            self.tool = Tool::Cursor;
            self.card.set_zoom_armed(false);
        }
        self.escape_consumed |= consumed;
        if picked.is_some() {
            self.picked_range = picked;
        }
    }

    fn frames(&mut self, events: &[egui::Event]) {
        for _ in 0..3 {
            self.frame(Vec::new());
        }
        self.frame(events.to_vec());
    }

    fn button(&self, pos: Pos2, pressed: bool) -> egui::Event {
        egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: self.modifiers,
        }
    }

    fn press(&mut self, at: Pos2) {
        self.frame(vec![egui::Event::PointerMoved(at)]);
        self.frame(vec![self.button(at, true)]);
    }

    /// Moves the held pointer to `to` over a few frames, as a hand does.
    fn drag_to(&mut self, from: Pos2, to: Pos2) {
        for step in 1..=6 {
            let at = from + (to - from) * (step as f32 / 6.0);
            self.frame(vec![egui::Event::PointerMoved(at)]);
        }
    }

    fn release(&mut self, at: Pos2) {
        self.frame(vec![self.button(at, false)]);
        self.frame(Vec::new());
    }

    fn drag(&mut self, from: Pos2, delta: Vec2) {
        self.press(from);
        self.drag_to(from, from + delta);
        self.release(from + delta);
    }

    fn in_plot(&self) -> Pos2 {
        Pos2::new(self.rect.left() + 300.0, self.rect.top() + 180.0)
    }

    fn on_price_axis(&self) -> Pos2 {
        Pos2::new(self.rect.right() - 20.0, self.rect.top() + 180.0)
    }

    fn on_time_axis(&self) -> Pos2 {
        Pos2::new(self.rect.left() + 300.0, self.rect.bottom() - 6.0)
    }

    fn offset(&self) -> f64 {
        self.card.viewport.horizontal.right_offset
    }

    fn probe(&self) -> Probe {
        self.card.probe.expect("the chart was drawn")
    }

    fn pane_rects(&self) -> Vec<Rect> {
        self.card.probe_panes.clone()
    }

    fn slot_width(&self) -> f32 {
        self.probe().slot_width
    }

    /// The x a bar is drawn at.
    fn x_of(&self, index: usize) -> f32 {
        let probe = self.probe();
        probe.plot.left()
            + probe.slot_width * (index as f32 - probe.start as f32 + 0.5 + probe.lead)
    }

    /// The y a price is drawn at on a linear scale.
    fn y_of(&self, price: f64) -> f32 {
        let probe = self.probe();
        let (low, high) = (probe.minimum, probe.maximum);
        probe.plot.top() + ((high - price) / (high - low)) as f32 * probe.plot.height()
    }

    fn range(&self) -> (f64, f64) {
        let probe = self.probe();
        (probe.minimum, probe.maximum)
    }

    /// Adds a script pane that draws a readable scale and waits for its first output.
    fn add_scaled_pane(&mut self, name: &str, source: &str) -> u64 {
        let id = self.card.add_pine_instance(None, name, source);
        wait_for_script(self, id);
        wait_until("the script pane did not draw a scale", || {
            self.frame(Vec::new());
            self.card.pane_auto_ranges.contains_key(&id)
        });
        id
    }

    /// Adds a script pane that plots the close and waits for its first run.
    fn with_pane(&mut self) -> u64 {
        let id = self.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
        self.frames(&[]);
        assert_eq!(self.card.pane_count(), 1, "the script has a pane");
        id
    }

    /// A chart with two plotting pane scripts and both of their scales drawn.
    fn with_two_panes(&mut self) -> (u64, u64) {
        let first = self
            .card
            .add_pine_instance(None, "Pane A", PANE_PLOT_SCRIPT);
        let second = self
            .card
            .add_pine_instance(None, "Pane B", PANE_PLOT_SCRIPT_2);
        wait_for_script(self, first);
        wait_for_script(self, second);
        wait_until("the script panes did not draw scale", || {
            self.frame(Vec::new());
            self.card.pane_auto_ranges.contains_key(&first)
                && self.card.pane_auto_ranges.contains_key(&second)
        });
        self.frames(&[]);
        assert_eq!(self.card.pane_count(), 2, "both scripts have panes");
        assert_eq!(self.pane_rects().len(), 2);
        (first, second)
    }

    /// A point inside the body of pane `index`, away from its buttons and the navigation group.
    fn pane_body(&self, index: usize) -> Pos2 {
        let probe = self.probe();
        let pane = self.pane_rects()[index];
        Pos2::new(
            probe.plot.left() + probe.plot.width() * 0.75,
            pane.center().y,
        )
    }

    /// A point in the value-axis column on the right of pane `index`.
    fn pane_axis(&self, index: usize) -> Pos2 {
        let probe = self.probe();
        let pane = self.pane_rects()[index];
        Pos2::new(
            probe.plot.right() + (pane.right() - probe.plot.right()) / 2.0,
            pane.center().y,
        )
    }
}

const PANE_PLOT_SCRIPT: &str = "//@version=6\nindicator(\"Pane\")\nplot(close)\n";
const PANE_PLOT_SCRIPT_2: &str = "//@version=6\nindicator(\"Pane 2\")\nplot(close * 2)\n";
const EMPTY_PANE_SCRIPT: &str = "//@version=6\nindicator(\"Empty\")\nplot(na)\n";

fn close(a: f64, b: f64) -> bool {
    (a - b).abs() < 1e-3 * a.abs().max(b.abs()).max(1.0)
}

/// A paste places a drawing by the plot the chart last drew: the map says where an anchor is on
/// it, and reads the same place back.
#[test]
fn the_plot_map_agrees_with_what_was_drawn() {
    let mut rig = Rig::new();
    rig.frames(&[]);
    let probe = rig.probe();
    let candles = rig.candles.clone();
    let map = rig
        .card
        .plot_map(&candles, ("BTCUSDT", DataSource::Binance))
        .expect("a drawn plot");
    let index = probe.start + 5;
    let anchor = crate::model::drawings::Anchor {
        time_ms: candles[index].open_time,
        price: (probe.minimum + probe.maximum) / 2.0,
    };

    let [x, y] = map.fraction(anchor, true);

    let at = probe.plot.left() + x * probe.plot.width();
    assert!(
        (at - rig.x_of(index)).abs() < 0.5,
        "{at} {}",
        rig.x_of(index)
    );
    let at = probe.plot.top() + y * probe.plot.height();
    assert!((at - rig.y_of(anchor.price)).abs() < 0.5);
    assert_eq!(map.time_at(x, anchor.time_ms, true), anchor.time_ms);
    // A time inside the bar is drawn on it, and comes back as it was.
    let inside = anchor.time_ms + 1_000;
    let within = crate::model::drawings::Anchor {
        time_ms: inside,
        ..anchor
    };
    assert_eq!(map.fraction(within, true), [x, y]);
    assert_eq!(map.time_at(x, inside, true), inside);
    assert!(close(map.price_at(y, 0.0), anchor.price));
    assert!(map.price_at(y, 40.0) > anchor.price);
}

#[test]
fn dragging_right_reveals_older_bars_following_the_pointer_exactly() {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(100.0, 0.0));
    let slot = rig.slot_width();
    assert!(
        close(rig.offset(), f64::from(100.0 / slot)),
        "{} bars for 100 points of {slot}",
        rig.offset()
    );
    assert!(rig.offset().fract() != 0.0, "a fraction of a bar is kept");
    assert!(rig.card.viewport.vertical.is_auto());
}

#[test]
fn dragging_left_moves_toward_newer_bars_and_then_into_empty_space() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 50.0;
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(-100.0, 0.0));
    let slot = rig.slot_width();
    assert!(close(rig.offset(), 50.0 - f64::from(100.0 / slot)));

    rig.card.viewport.horizontal.right_offset = 0.0;
    rig.drag(from, Vec2::new(-150.0, 0.0));
    assert!(rig.offset() < 0.0, "past the newest bar: {}", rig.offset());
    assert!(!rig.card.viewport.horizontal.follows_latest());
}

#[test]
fn shift_and_a_drag_measures_instead_of_panning() {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.modifiers = Modifiers::SHIFT;
    rig.drag(from, Vec2::new(100.0, 40.0));
    rig.modifiers = Modifiers::NONE;
    rig.frames(&[]);
    assert_eq!(rig.offset(), 0.0, "the chart stayed");
    assert!(rig.card.viewport.vertical.is_auto());
    assert!(rig.card.measure_drawing().is_some());
    assert_eq!(rig.commands, 0, "no drawing was added");
    // A plain drag pans again and takes the measurement with it.
    rig.drag(from, Vec2::new(100.0, 0.0));
    assert!(rig.offset() > 0.0);
    assert!(rig.card.measure_drawing().is_none());
}

#[test]
fn escape_takes_a_measurement_off_even_under_a_pointer_the_drawing_layer_does_not_have() {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.modifiers = Modifiers::SHIFT;
    rig.drag(from, Vec2::new(100.0, 40.0));
    rig.modifiers = Modifiers::NONE;
    // Zoom In takes the pointer from the layer; the key is still the measurement's.
    rig.card.set_zoom_armed(true);
    rig.escape_consumed = false;
    rig.frame(vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]);
    assert!(rig.card.measure_drawing().is_none());
    assert!(rig.escape_consumed);
}

#[test]
fn a_half_placed_measurement_gives_way_to_picking_bars() {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.modifiers = Modifiers::SHIFT;
    rig.press(from);
    rig.release(from);
    rig.modifiers = Modifiers::NONE;
    assert!(rig.card.measure_drawing().is_some());
    rig.selecting = true;
    rig.frames(&[]);
    assert!(rig.card.measure_drawing().is_none());
}

/// A chart with a measurement whose second point is still to be set.
fn half_measured() -> Rig {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.modifiers = Modifiers::SHIFT;
    rig.press(from);
    rig.release(from);
    rig.modifiers = Modifiers::NONE;
    rig.frames(&[]);
    assert!(rig.card.measure_drawing().is_some());
    rig
}

#[test]
fn a_half_placed_measurement_leaves_the_axes_to_be_dragged() {
    let mut rig = half_measured();
    let before = rig.range();
    rig.drag(rig.on_price_axis(), Vec2::new(0.0, 80.0));
    assert_ne!(rig.range(), before, "the prices stretched");
    let width = rig.slot_width();
    rig.drag(rig.on_time_axis(), Vec2::new(80.0, 0.0));
    assert_ne!(rig.slot_width(), width, "the bars stretched");
    assert!(rig.card.measure_drawing().is_some(), "still being placed");
}

#[test]
fn a_drag_of_the_plot_places_the_second_point_and_does_not_pan() {
    let mut rig = half_measured();
    rig.drag(rig.in_plot(), Vec2::new(90.0, 30.0));
    assert_eq!(rig.offset(), 0.0);
    assert!(rig.card.measure_drawing().is_some());
}

#[test]
fn a_long_press_between_the_two_clicks_shows_no_values_tooltip() {
    for measuring in [false, true] {
        let mut rig = if measuring {
            half_measured()
        } else {
            Rig::new()
        };
        rig.card.set_values_tooltip(true);
        rig.press(rig.in_plot());
        for _ in 0..60 {
            rig.frame(Vec::new());
        }
        assert_eq!(rig.card.shows_values_tooltip(), !measuring);
    }
}

/// A chart with a Trend Line waiting for its second click.
fn half_drawn() -> Rig {
    let mut rig = Rig::new();
    rig.tool = crate::model::Tool::TrendLine;
    let from = rig.in_plot();
    rig.press(from);
    rig.release(from);
    rig.frames(&[]);
    rig
}

/// The click that gives a half drawn Trend Line its second point.
fn finish_the_line(rig: &mut Rig) {
    let at = rig.in_plot() + Vec2::new(120.0, 40.0);
    assert_eq!(rig.commands, 0, "not placed yet");
    rig.press(at);
    rig.release(at);
    assert_eq!(rig.commands, 1, "the line was still waiting");
}

#[test]
fn a_half_placed_drawing_leaves_the_axes_to_be_dragged() {
    let mut rig = half_drawn();
    let before = rig.range();
    rig.drag(rig.on_price_axis(), Vec2::new(0.0, 80.0));
    assert_ne!(rig.range(), before, "the prices stretched");
    let width = rig.slot_width();
    rig.drag(rig.on_time_axis(), Vec2::new(80.0, 0.0));
    assert_ne!(rig.slot_width(), width, "the bars stretched");
    finish_the_line(&mut rig);
}

#[test]
fn a_drag_begun_on_an_axis_places_no_point_though_it_ends_on_the_plot() {
    let mut rig = half_drawn();
    let from = rig.on_price_axis();
    rig.drag(from, rig.in_plot() - from);
    finish_the_line(&mut rig);
}

#[test]
fn a_drag_of_the_plot_places_the_next_point_and_does_not_pan() {
    let mut rig = half_drawn();
    rig.drag(rig.in_plot(), Vec2::new(90.0, 30.0));
    assert_eq!(rig.offset(), 0.0);
    assert!(rig.card.viewport.vertical.is_auto());
    assert_eq!(rig.commands, 1);
}

#[test]
fn the_axes_show_their_resize_pointers_while_a_drawing_is_half_placed() {
    let mut rig = half_drawn();
    for (at, icon) in [
        (rig.on_price_axis(), egui::CursorIcon::ResizeVertical),
        (rig.on_time_axis(), egui::CursorIcon::ResizeHorizontal),
    ] {
        rig.frames(&[egui::Event::PointerMoved(at)]);
        assert_eq!(rig.cursor, icon);
    }
}

#[test]
fn whitespace_past_the_newest_bar_is_bounded() {
    let mut rig = Rig::new();
    let from = Pos2::new(rig.rect.left() + 500.0, rig.rect.top() + 180.0);
    for _ in 0..6 {
        rig.drag(from, Vec2::new(-480.0, 0.0));
    }
    assert!(close(
        rig.offset(),
        -((DEFAULT_VISIBLE - MIN_BARS_AHEAD) as f64)
    ));
}

#[test]
fn a_drag_has_no_dead_zone_and_no_jump_on_release() {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.press(from);
    rig.drag_to(from, from + Vec2::new(40.0, 0.0));
    let held = rig.offset();
    rig.release(from + Vec2::new(40.0, 0.0));
    assert_eq!(rig.offset(), held, "nothing moves on release");
    let slot = rig.slot_width();
    assert!(
        close(held, f64::from(40.0 / slot)),
        "the whole 40 points count, not the distance after a threshold: {held}"
    );
}

#[test]
fn a_vertical_drag_leaves_the_prices_alone_while_autoscale_is_on() {
    let mut rig = Rig::new();
    let before = rig.range();
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(0.0, 60.0));
    assert!(
        rig.card.viewport.vertical.is_auto(),
        "a drag of the body does not turn Auto off, as in TradingView"
    );
    rig.frames(&[]);
    let after = rig.range();
    assert!(
        close(after.0, before.0) && close(after.1, before.1),
        "the automatic range follows the bars, not the pointer: {before:?} {after:?}"
    );
    assert!(
        close(rig.offset(), 0.0),
        "a straight vertical drag moves no time"
    );
}

#[test]
fn a_vertical_drag_moves_the_prices_once_autoscale_is_off() {
    let mut rig = Rig::new();
    rig.card.set_price_auto(false);
    assert!(
        !rig.card.prices_are_autoscaled(),
        "the range on screen is held"
    );
    let before = rig.range();
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(0.0, 60.0));
    assert!(
        !rig.card.viewport.vertical.is_auto(),
        "the manual range stays"
    );
    rig.frames(&[]);
    let after = rig.range();
    assert!(after.0 > before.0 && after.1 > before.1);
    assert!(
        close(after.1 - after.0, before.1 - before.0),
        "the span is kept"
    );
    // The range stays where it was put as more frames pass and the data does not move.
    rig.frames(&[]);
    assert!(close(rig.range().0, after.0));
}

#[test]
fn on_an_inverted_scale_a_drag_still_carries_the_chart_with_the_pointer() {
    let mut rig = Rig::new();
    // The chart carries a manual range, as Auto off leaves it.
    rig.card.set_price_auto(false);
    rig.card.set_scale_inverted(true);
    rig.frames(&[]);
    rig.card.toggle_price_autoscale();
    let before = rig.range();
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(0.0, 60.0));
    rig.frames(&[]);
    let after = rig.range();
    // Prices grow downward there, so the chart moving down shows lower prices, not higher.
    assert!(
        after.0 < before.0 && after.1 < before.1,
        "{before:?} {after:?}"
    );
    assert!(
        close(after.1 - after.0, before.1 - before.0),
        "the span is kept"
    );
}

#[test]
fn a_drag_of_the_plot_leaves_auto_on_however_far_it_strays_vertically() {
    let mut rig = Rig::new();
    // The vertical jitter a hand puts into a horizontal drag, under VERTICAL_ENGAGE.
    let jitter = VERTICAL_ENGAGE - 1.0;
    let from = rig.in_plot();
    rig.press(from);
    rig.drag_to(from, from + Vec2::new(120.0, jitter));
    rig.release(from + Vec2::new(120.0, jitter));
    assert!(rig.card.viewport.vertical.is_auto());
    assert!(rig.offset() > 0.0);
}

#[test]
fn a_diagonal_drag_moves_time_and_leaves_autoscale_on() {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(-60.0, -50.0));
    assert!(rig.offset() < 0.0);
    assert!(
        rig.card.viewport.vertical.is_auto(),
        "only the time moves while Auto is on"
    );
}

#[test]
fn a_diagonal_drag_moves_a_manual_range_both_ways() {
    let mut rig = Rig::new();
    rig.card.set_price_auto(false);
    let before = rig.range();
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(-60.0, -50.0));
    assert!(rig.offset() < 0.0);
    assert!(!rig.card.viewport.vertical.is_auto());
    let after = rig.range();
    assert!(
        after.0 < before.0 && after.1 < before.1,
        "a drag up shows lower prices: {before:?} {after:?}"
    );
}

#[test]
fn the_price_axis_stretches_the_scale_and_never_pans_the_time() {
    let mut rig = Rig::new();
    let before = rig.range();
    let from = rig.on_price_axis();
    rig.drag(from, Vec2::new(-40.0, -60.0));
    assert!(
        !rig.card.viewport.vertical.is_auto(),
        "dragging the axis turns Auto off"
    );
    assert_eq!(
        rig.card.viewport.vertical.zoom, 1.0,
        "the range itself stretches, not the automatic one"
    );
    rig.frames(&[]);
    let after = rig.range();
    assert!(
        after.1 - after.0 < before.1 - before.0,
        "dragging up zooms in: {before:?} {after:?}"
    );
    assert_eq!(rig.offset(), 0.0, "an axis drag does not pan sideways");
}

#[test]
fn the_time_axis_stretches_the_bars_and_leaves_the_prices() {
    let mut rig = Rig::new();
    let from = rig.on_time_axis();
    rig.drag(from, Vec2::new(80.0, 30.0));
    assert!(rig.card.viewport.horizontal.visible < DEFAULT_VISIBLE);
    assert!(rig.card.viewport.vertical.is_default());
    assert_eq!(rig.offset(), 0.0);
}

#[test]
fn double_clicking_the_price_axis_restores_autoscale() {
    let mut rig = Rig::new();
    rig.card.viewport.vertical.zoom = 3.0;
    rig.card.viewport.vertical.manual = Some(PriceRange::new(10.0, 20.0));
    rig.card.viewport.horizontal.right_offset = 9.0;
    let at = rig.on_price_axis();
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    for _ in 0..2 {
        rig.frame(vec![rig.button(at, true)]);
        rig.frame(vec![rig.button(at, false)]);
    }
    assert!(rig.card.viewport.vertical.is_default());
    assert!(
        rig.card.prices_are_autoscaled(),
        "the price-axis menu's Auto reads on after the reset"
    );
    assert_eq!(rig.offset(), 9.0, "the time position stays");
}

#[test]
fn double_clicking_the_price_axis_fits_the_candles_alone_when_indicators_are_ignored() {
    let mut rig = Rig::new();
    rig.card.set_ignore_indicator_scale(true);
    rig.card.viewport.vertical.manual = Some(PriceRange::new(10.0, 20.0));
    let at = rig.on_price_axis();
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    for _ in 0..2 {
        rig.frame(vec![rig.button(at, true)]);
        rig.frame(vec![rig.button(at, false)]);
    }
    assert!(rig.card.viewport.vertical.is_default());
    // The reset only clears the viewport: the range it falls back to is the one the card's
    // view works out, and that leaves a script far from the price off the scale.
    let (plot, high) = (rig.probe().plot, rig.probe().maximum);
    rig.card.script_extent.values = vec![1.0e6];
    let view = |rig: &Rig| {
        rig.card
            .view(
                rig.card.framing(),
                &rig.candles,
                (plot, 0.0),
                rig.scale_mode,
                ChartType::Candles,
            )
            .expect("view")
    };
    assert!(view(&rig).scale.maximum < high * 1.5);
    rig.card.set_ignore_indicator_scale(false);
    assert!(view(&rig).scale.maximum > 1.0e6);
}

#[test]
fn the_auto_toggle_pins_the_range_shown_and_a_second_one_fits_the_data_again() {
    let mut rig = Rig::new();
    assert!(rig.card.prices_fit_screen());
    let shown = (rig.probe().minimum, rig.probe().maximum);
    rig.card.toggle_price_autoscale();
    assert!(!rig.card.prices_fit_screen());
    let pinned = rig.card.viewport.vertical.manual.expect("a pinned range");
    assert_eq!(
        (pinned.minimum, pinned.maximum),
        shown,
        "the range stays as drawn"
    );
    // Scrolling no longer refits it: that is what autoscale off means.
    rig.card.viewport.horizontal.right_offset = 150.0;
    rig.frames(&[]);
    assert_eq!((rig.probe().minimum, rig.probe().maximum), shown);
    rig.card.toggle_price_autoscale();
    assert!(rig.card.prices_fit_screen());
    rig.frames(&[]);
    assert_ne!((rig.probe().minimum, rig.probe().maximum), shown);
}

#[test]
fn a_stretched_axis_counts_as_off_and_the_toggle_turns_auto_back_on() {
    let mut rig = Rig::new();
    rig.card.viewport.vertical.zoom = 2.0;
    assert!(!rig.card.prices_fit_screen());
    rig.card.toggle_price_autoscale();
    assert!(rig.card.prices_fit_screen());
    assert_eq!(rig.card.viewport.vertical.zoom, 1.0);
}

#[test]
fn double_clicking_the_time_axis_returns_to_the_newest_bars() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 90.0;
    rig.card.viewport.horizontal.visible = 40;
    rig.card.viewport.vertical.zoom = 2.0;
    let at = rig.on_time_axis();
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    for _ in 0..2 {
        rig.frame(vec![rig.button(at, true)]);
        rig.frame(vec![rig.button(at, false)]);
    }
    assert!(rig.card.viewport.horizontal == Default::default());
    assert_eq!(rig.card.viewport.vertical.zoom, 2.0, "prices stay");
}

#[test]
fn escape_puts_the_chart_back_where_the_press_found_it() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 12.0;
    let from = rig.in_plot();
    rig.press(from);
    rig.drag_to(from, from + Vec2::new(90.0, 70.0));
    assert!(rig.offset() > 12.0);
    rig.frame(vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]);
    assert_eq!(rig.offset(), 12.0);
    assert!(rig.card.viewport.vertical.is_auto());
    // The rest of the drag does nothing.
    rig.drag_to(from + Vec2::new(90.0, 70.0), from + Vec2::new(150.0, 70.0));
    assert_eq!(rig.offset(), 12.0);
    rig.release(from + Vec2::new(150.0, 70.0));
    assert!(rig.card.gesture.is_none());
}

#[test]
fn a_drag_released_outside_the_chart_ends() {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.press(from);
    rig.drag_to(from, Pos2::new(SIZE.x + 100.0, from.y));
    rig.release(Pos2::new(SIZE.x + 100.0, from.y));
    assert!(rig.card.gesture.is_none());
    let held = rig.offset();
    rig.frame(vec![egui::Event::PointerMoved(from)]);
    assert_eq!(rig.offset(), held, "no stuck drag follows the pointer back");
}

#[test]
fn a_click_without_movement_changes_nothing() {
    let mut rig = Rig::new();
    let at = rig.in_plot();
    rig.press(at);
    rig.release(at);
    assert_eq!(rig.card.viewport, ChartViewport::default());
}

#[test]
fn the_wheel_zooms_and_a_sideways_swipe_scrolls() {
    let mut rig = Rig::new();
    let at = rig.in_plot();
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    rig.frame(vec![egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(0.0, 40.0),
        phase: egui::TouchPhase::Move,
        modifiers: Modifiers::NONE,
        source: egui::MouseWheelSource::Unknown,
    }]);
    rig.frames(&[]);
    assert_ne!(rig.card.viewport.horizontal.visible, DEFAULT_VISIBLE);
    let visible = rig.card.viewport.horizontal.visible;
    rig.frame(vec![egui::Event::MouseWheel {
        unit: egui::MouseWheelUnit::Point,
        delta: Vec2::new(60.0, 3.0),
        phase: egui::TouchPhase::Move,
        modifiers: Modifiers::NONE,
        source: egui::MouseWheelSource::Unknown,
    }]);
    rig.frames(&[]);
    assert!(rig.offset() > 0.0, "swiping right shows older bars");
    assert_eq!(rig.card.viewport.horizontal.visible, visible);
}

impl Rig {
    /// The (fractional) bar index drawn at `x`.
    fn bar_at(&self, x: f32) -> f64 {
        let probe = self.probe();
        f64::from((x - probe.plot.left()) / probe.slot_width - 0.5 - probe.lead)
            + probe.start as f64
    }

    fn wheel(&mut self, delta: Vec2, modifiers: Modifiers) {
        self.wheel_frame(delta, modifiers);
        self.frames(&[]);
    }

    fn wheel_frame(&mut self, delta: Vec2, modifiers: Modifiers) {
        self.frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta,
            phase: egui::TouchPhase::Move,
            modifiers,
            source: egui::MouseWheelSource::Unknown,
        }]);
    }
}

/// One zoom input a person makes.
type Gesture = fn(&mut Rig);

fn wheel_in(rig: &mut Rig) {
    rig.wheel(Vec2::new(0.0, 60.0), Modifiers::NONE);
}

fn wheel_out(rig: &mut Rig) {
    rig.wheel(Vec2::new(0.0, -60.0), Modifiers::NONE);
}

fn command_wheel(rig: &mut Rig) {
    rig.wheel(Vec2::new(0.0, 60.0), Modifiers::COMMAND);
}

fn pinch(rig: &mut Rig) {
    rig.frames(&[egui::Event::Zoom(1.5)]);
}

/// A rig scrolled back into history, with the pointer `fraction` of the way across the plot.
fn rig_pointing_at(fraction: f32) -> (Rig, Pos2) {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 120.0;
    rig.frames(&[]);
    let probe = rig.probe();
    let at = Pos2::new(
        probe.plot.left() + probe.plot.width() * fraction,
        rig.in_plot().y,
    );
    rig.frames(&[egui::Event::PointerMoved(at)]);
    (rig, at)
}

#[test]
fn the_plain_wheel_zooms_about_the_right_edge() {
    for (name, zoom) in [("in", wheel_in as Gesture), ("out", wheel_out)] {
        for fraction in [0.1, 0.5, 0.9] {
            let (mut rig, _) = rig_pointing_at(fraction);
            let (visible, edge) = (
                rig.card.viewport.horizontal.visible,
                rig.probe().plot.right(),
            );
            let before = rig.bar_at(edge);
            zoom(&mut rig);
            assert_ne!(
                rig.card.viewport.horizontal.visible, visible,
                "wheel {name} zooms"
            );
            assert!(
                (rig.bar_at(edge) - before).abs() < 0.05,
                "wheel {name} at {fraction}: the right edge moved"
            );
            assert!(close(rig.offset(), 120.0), "the offset is left alone");
        }
    }
}

#[test]
fn ctrl_wheel_and_a_pinch_zoom_about_the_pointer() {
    for (name, zoom) in [("ctrl wheel", command_wheel as Gesture), ("pinch", pinch)] {
        for fraction in [0.1, 0.5, 0.9] {
            let (mut rig, at) = rig_pointing_at(fraction);
            let (visible, before) = (rig.card.viewport.horizontal.visible, rig.bar_at(at.x));
            zoom(&mut rig);
            assert_ne!(
                rig.card.viewport.horizontal.visible, visible,
                "{name} zooms"
            );
            let after = rig.bar_at(at.x);
            assert!(
                (after - before).abs() < 0.05,
                "{name} at {fraction}: the bar under the pointer moved from {before} to {after}"
            );
        }
    }
}

#[test]
fn the_wheel_over_the_price_axis_stretches_the_prices_as_dragging_it_does() {
    for (name, zoom) in [
        ("wheel", wheel_in as Gesture),
        ("ctrl wheel", command_wheel),
        ("pinch", pinch),
    ] {
        let mut rig = Rig::new();
        let at = rig.on_price_axis();
        rig.frames(&[egui::Event::PointerMoved(at)]);
        let before = rig.card.viewport;
        let span = rig.range();
        zoom(&mut rig);
        let after = rig.card.viewport;
        assert!(
            !after.vertical.is_auto(),
            "{name} turns Auto off, as in TradingView"
        );
        assert!(after.vertical.manual.is_some(), "{name} holds the range");
        let held = rig.range();
        assert!(
            held.1 - held.0 < span.1 - span.0,
            "{name} makes the candles taller: {span:?} {held:?}"
        );
        assert_eq!(
            after.horizontal, before.horizontal,
            "{name} leaves the time alone"
        );
    }

    let mut rig = Rig::new();
    let at = rig.on_price_axis();
    rig.frames(&[egui::Event::PointerMoved(at)]);
    let span = rig.range();
    wheel_out(&mut rig);
    let held = rig.range();
    assert!(
        held.1 - held.0 > span.1 - span.0,
        "wheeling out shrinks them: {span:?} {held:?}"
    );

    // A drag of the same axis in the same direction does the same.
    let mut dragged = Rig::new();
    let from = dragged.on_price_axis();
    dragged.drag(from, Vec2::new(0.0, -50.0));
    assert!(!dragged.card.viewport.vertical.is_auto());
    assert!(dragged.card.viewport.vertical.manual.is_some());
}

#[test]
fn the_wheel_over_the_price_axis_turns_auto_off_where_the_plot_leaves_it_on() {
    let mut on_axis = Rig::new();
    let at = on_axis.on_price_axis();
    on_axis.frames(&[egui::Event::PointerMoved(at)]);
    let shown = on_axis.range();
    wheel_in(&mut on_axis);
    assert!(
        !on_axis.card.viewport.vertical.is_auto(),
        "a wheel over the axis is the price scale's: Auto goes off"
    );
    let held = on_axis.range();
    assert!(
        held.1 - held.0 < shown.1 - shown.0,
        "the candles got taller: {shown:?} {held:?}"
    );
    assert_eq!(
        on_axis.card.viewport.vertical.zoom, 1.0,
        "the range on screen became the manual one"
    );

    let mut in_plot = Rig::new();
    let at = in_plot.in_plot();
    in_plot.frames(&[egui::Event::PointerMoved(at)]);
    wheel_in(&mut in_plot);
    assert!(
        in_plot.card.viewport.vertical.is_auto(),
        "a wheel inside the chart zooms time only and leaves Auto on"
    );
    assert_eq!(in_plot.card.viewport.vertical.zoom, 1.0);
    assert!(in_plot.card.viewport.vertical.manual.is_none());
}

#[test]
fn the_wheel_over_the_price_axis_stretches_a_manual_range_about_its_centre() {
    let mut rig = Rig::new();
    rig.card.viewport.vertical.manual = Some(PriceRange::new(100.0, 200.0));
    let at = rig.on_price_axis();
    rig.frames(&[egui::Event::PointerMoved(at)]);
    wheel_in(&mut rig);
    let range = rig.card.viewport.vertical.manual.expect("still manual");
    assert!(range.maximum - range.minimum < 100.0, "a narrower range");
    assert!(
        close((range.minimum + range.maximum) / 2.0, 150.0),
        "same centre"
    );
}

#[test]
fn a_pinch_spreading_the_fingers_shows_fewer_bars() {
    let mut rig = Rig::new();
    let at = rig.in_plot();
    rig.frames(&[egui::Event::PointerMoved(at)]);
    rig.frames(&[egui::Event::Zoom(1.25)]);
    let narrowed = rig.card.viewport.horizontal.visible;
    assert!(narrowed < DEFAULT_VISIBLE);
    rig.frames(&[egui::Event::Zoom(0.8)]);
    assert!(rig.card.viewport.horizontal.visible > narrowed);
}

#[test]
fn a_wheel_notch_changes_the_bar_spacing_by_at_most_a_tenth() {
    for (delta, visible) in [(100.0, 109), (600.0, 109), (-100.0, 133)] {
        let mut rig = Rig::new();
        let at = rig.in_plot();
        rig.frames(&[egui::Event::PointerMoved(at)]);
        rig.wheel(Vec2::new(0.0, delta), Modifiers::NONE);
        assert_eq!(rig.card.viewport.horizontal.visible, visible, "{delta}");
    }
}

#[test]
fn a_wheel_notch_eases_spacing_and_auto_fit_together_both_ways() {
    let (mut rig, _) = rig_pointing_at(0.5);
    // The low leaves the window on zoom in and returns on zoom out.
    let first = rig.probe().start;
    rig.candles[first + 2].low = 10.0;
    rig.frames(&[]);
    for delta in [100.0, -100.0] {
        let before = rig.probe();
        rig.wheel(Vec2::new(0.0, delta), Modifiers::NONE);
        let middle = rig.probe();
        let destination = rig.card.viewport;
        rig.time += 0.3;
        rig.frame(Vec::new());
        let after = rig.probe();
        assert!(rig.card.wheel_zoom.is_none());
        assert_eq!(rig.card.viewport, destination);
        assert!(destination.vertical.is_auto());
        let spacing = |p: Probe| p.slot_width / p.plot.width();
        let horizontal = (spacing(middle) - spacing(before)) / (spacing(after) - spacing(before));
        let vertical = (middle.minimum - before.minimum) / (after.minimum - before.minimum);
        assert!(horizontal > 0.0 && horizontal < 1.0);
        assert!((f64::from(horizontal) - vertical).abs() < 0.001);
    }
}

#[test]
fn reversing_the_wheel_retargets_the_moving_view_and_reset_cancels_it() {
    let (mut rig, at) = rig_pointing_at(0.3);
    let anchor = rig.bar_at(at.x);
    let start = rig.slot_width();
    command_wheel(&mut rig);
    let moving = rig.slot_width();
    assert!(moving > start);
    rig.wheel(Vec2::new(0.0, -100.0), Modifiers::COMMAND);
    assert!(rig.slot_width() < moving);
    assert!((rig.bar_at(at.x) - anchor).abs() < 0.05);
    rig.card.reset_view();
    rig.frame(Vec::new());
    assert!(rig.card.wheel_zoom.is_none());
    assert_eq!(rig.card.viewport, ChartViewport::default());
}

#[test]
fn wheel_zoom_keeps_manual_prices_and_leaves_a_pinch_direct() {
    let (mut rig, _) = rig_pointing_at(0.5);
    rig.card.place_prices_for_test(100.0, 300.0);
    rig.frames(&[]);
    wheel_in(&mut rig);
    assert_eq!((rig.probe().minimum, rig.probe().maximum), (100.0, 300.0));
    assert!(rig.card.wheel_zoom.is_some());
    pinch(&mut rig);
    assert!(rig.card.wheel_zoom.is_none());
}

#[test]
fn shortening_replay_during_a_zoom_discards_the_old_window() {
    let mut rig = Rig::new();
    rig.candles = series(1000);
    // Let the card account for the arriving bars before scrolling back.
    rig.frames(&[]);
    rig.card.viewport.horizontal.visible = 450;
    rig.card.viewport.horizontal.right_offset = 450.0;
    rig.frames(&[]);
    let plot = rig.probe().plot;
    let at = Pos2::new(plot.left() + plot.width() * 0.1, plot.center().y);
    rig.frames(&[egui::Event::PointerMoved(at)]);
    rig.wheel_frame(Vec2::new(0.0, -100.0), Modifiers::COMMAND);
    assert!(rig.card.wheel_zoom.is_some());
    // The destination still contains bars, but the moving window ends before bar zero.
    assert!(rig.offset() <= 405.1, "offset {}", rig.offset());
    rig.candles.truncate(425);
    rig.frame(Vec::new());
    assert!(rig.card.wheel_zoom.is_none());
    assert!(rig.probe().start < rig.candles.len());
}

#[test]
fn a_chart_press_holds_the_painted_projection_until_release() {
    let (mut rig, at) = rig_pointing_at(0.5);
    wheel_in(&mut rig);
    let shown = rig.probe();
    rig.frame(vec![rig.button(at, true)]);
    rig.time += 0.3;
    rig.frame(Vec::new());
    assert_eq!(rig.slot_width(), shown.slot_width);
    assert_eq!(rig.probe().minimum, shown.minimum);
    rig.release(at);
    rig.time += 0.3;
    rig.frame(Vec::new());
    assert!(rig.slot_width() > shown.slot_width);
    assert!(rig.card.wheel_zoom.is_none());
}

#[test]
fn relative_scales_follow_the_first_visible_volume_candle_during_zoom() {
    for mode in [PriceScaleMode::Percent, PriceScaleMode::IndexedTo100] {
        let (mut rig, _) = rig_pointing_at(0.5);
        rig.scale_mode = mode;
        rig.card.set_chart_type(ChartType::VolumeCandles);
        rig.card.set_market_volume(true);
        rig.frames(&[]);
        let start = rig.probe().start;
        wheel_in(&mut rig);
        let shown = rig.probe();
        assert!(rig.card.wheel_zoom.is_some());
        assert!(shown.start > start);
        assert_eq!(shown.reference, Some(rig.candles[shown.start].close));
    }
}

#[test]
fn wheel_zoom_switches_the_log_fallback_with_its_window() {
    let (mut rig, _) = rig_pointing_at(0.5);
    rig.scale_mode = PriceScaleMode::Logarithmic;
    let zero = rig.probe().start + 2;
    rig.candles[zero].low = 0.0;
    rig.frames(&[]);
    assert!(!rig.card.drawn.as_ref().unwrap().logarithmic);
    wheel_in(&mut rig);
    assert!(rig.probe().start > zero);
    assert!(rig.card.drawn.as_ref().unwrap().logarithmic);
    assert!(rig.card.wheel_zoom.is_none());
    wheel_out(&mut rig);
    assert!(rig.probe().start <= zero);
    assert!(!rig.card.drawn.as_ref().unwrap().logarithmic);
    assert!(rig.card.wheel_zoom.is_none());
}

#[test]
fn a_drag_during_a_zoom_takes_over_at_a_whole_bar_count_and_pans_at_that_scale() {
    let (mut rig, at) = rig_pointing_at(0.5);
    wheel_in(&mut rig);
    assert!(rig.card.wheel_zoom.is_some());
    rig.press(at);
    assert!(
        rig.card.wheel_zoom.is_some(),
        "a press alone only holds the view"
    );
    rig.drag_to(at, at + Vec2::new(40.0, 0.0));
    assert!(rig.card.wheel_zoom.is_none());
    let horizontal = rig.card.viewport.horizontal;
    let slots = (horizontal.visible + rig.card.reserved_slots()) as f32;
    let probe = rig.probe();
    assert!((probe.slot_width - probe.plot.width() / slots).abs() < 1e-3);
    // The pan moved by the pointer's distance in that scale, not in the moving view's.
    let panned = rig.offset() - 120.0;
    assert!(
        (panned - f64::from(40.0 / probe.slot_width)).abs() < 0.2,
        "{panned} bars for 40 points of {}",
        probe.slot_width
    );
    rig.release(at + Vec2::new(40.0, 0.0));
}

#[test]
fn a_wheel_during_a_press_keeps_the_painted_view_until_release() {
    let (mut rig, at) = rig_pointing_at(0.5);
    let shown = rig.probe();
    rig.press(at);
    rig.wheel_frame(Vec2::new(0.0, 60.0), Modifiers::NONE);
    assert!(rig.card.wheel_zoom.is_some());
    rig.time += 0.3;
    rig.frame(Vec::new());
    assert_eq!(rig.slot_width(), shown.slot_width);
    rig.release(at);
    rig.time += 0.3;
    rig.frame(Vec::new());
    assert!(rig.slot_width() > shown.slot_width);
}

#[test]
fn bars_arriving_during_a_zoom_move_its_ends_instead_of_ending_it() {
    let (mut rig, at) = rig_pointing_at(0.5);
    let anchor = rig.bar_at(at.x);
    command_wheel(&mut rig);
    let offset = rig.offset();
    rig.candles.push(kline_at(400));
    rig.frame(Vec::new());
    assert_eq!(rig.offset(), offset + 1.0, "the view holds on to its bars");
    assert!(rig.card.wheel_zoom.is_some(), "the zoom goes on");
    assert!((rig.bar_at(at.x) - anchor).abs() < 0.5);
    rig.time += 0.3;
    rig.frame(Vec::new());
    assert!(rig.card.wheel_zoom.is_none());
}

#[test]
fn the_axis_column_eases_and_a_narrow_card_takes_its_final_width() {
    let eased = Eased {
        span: 100.0,
        right_offset: 0.0,
        from_prices: PriceRange::new(1.0, 2.0),
        from_logarithmic: false,
        from_axis_width: 50.0,
        progress: 0.5,
    };
    assert_eq!(eased.axis_width(70.0, 400.0), 60.0);
    assert_eq!(eased.axis_width(70.0, 55.0), 70.0);
}

#[test]
fn logarithmic_zoom_moves_both_bounds_by_ratio() {
    let from = PriceRange::new(1.0, 100.0);
    let middle = from.interpolate(PriceRange::new(4.0, 900.0), 0.5, true);
    assert!((middle.minimum - 2.0).abs() < 1e-9);
    assert!((middle.maximum - 300.0).abs() < 1e-9);
}

#[test]
fn a_slow_scroll_adds_up_instead_of_rounding_away() {
    let mut rig = Rig::new();
    let at = rig.in_plot();
    rig.frames(&[egui::Event::PointerMoved(at)]);
    // Two points a frame is under a quarter of a bar of 120: only the sum of many frames shows.
    for _ in 0..40 {
        rig.frame(vec![egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, 2.0),
            phase: egui::TouchPhase::Move,
            modifiers: Modifiers::NONE,
            source: egui::MouseWheelSource::Unknown,
        }]);
    }
    assert!(rig.card.viewport.horizontal.visible < DEFAULT_VISIBLE - 7);
}

#[test]
fn a_pinch_is_ignored_off_the_chart_and_in_select_portion() {
    let mut rig = Rig::new();
    rig.frames(&[egui::Event::PointerMoved(Pos2::new(-50.0, -50.0))]);
    rig.frames(&[egui::Event::Zoom(1.5)]);
    assert_eq!(rig.card.viewport, ChartViewport::default());

    let at = rig.in_plot();
    rig.card.snapshot_select = true;
    rig.frames(&[egui::Event::PointerMoved(at)]);
    rig.frames(&[egui::Event::Zoom(1.5)]);
    assert_eq!(rig.card.viewport, ChartViewport::default());
}

// MARK: Drawings and data

fn trend_line() -> Drawing {
    let anchors = [
        Anchor {
            time_ms: 330 * HOUR,
            price: 250.0,
        },
        Anchor {
            time_ms: 380 * HOUR,
            price: 280.0,
        },
    ];
    Drawing::build(
        Tool::TrendLine,
        7,
        &anchors,
        Tool::TrendLine.default_style(),
    )
    .expect("builds")
}

#[test]
fn panning_never_rewrites_a_drawing_or_makes_an_undo_step() {
    let mut rig = Rig::new();
    rig.drawings = vec![trend_line()];
    let before = rig.drawings.clone();
    let candles = rig.candles.clone();
    rig.frames(&[]);
    let from = Pos2::new(rig.rect.left() + 120.0, rig.rect.top() + 60.0);
    rig.drag(from, Vec2::new(150.0, 90.0));
    rig.drag(from, Vec2::new(-210.0, -40.0));
    rig.drag(rig.on_price_axis(), Vec2::new(0.0, -50.0));
    assert_eq!(
        rig.drawings, before,
        "the anchors are financial coordinates"
    );
    assert_eq!(rig.candles, candles, "the data is the data");
    assert_eq!(rig.commands, 0, "no drawing command, so no undo entry");
}

#[test]
fn a_bar_moves_with_the_pointer_on_screen() {
    let mut rig = Rig::new();
    rig.drawings = vec![trend_line()];
    rig.frames(&[]);
    let first = rig.x_of(380);
    let from = Pos2::new(rig.rect.left() + 120.0, rig.rect.top() + 60.0);
    rig.drag(from, Vec2::new(-80.0, 0.0));
    rig.frames(&[]);
    let moved = rig.x_of(380);
    assert!(
        close(f64::from(moved - first), -80.0),
        "the bar the line ends on followed the pointer by 80 points: {first} to {moved}"
    );
}

/// The screen point of the trend line's first anchor.
fn line_start(rig: &Rig) -> Pos2 {
    Pos2::new(rig.x_of(330), rig.y_of(250.0))
}

#[test]
fn a_drag_that_takes_a_drawing_handle_edits_it_and_does_not_pan() {
    let mut rig = Rig::new();
    rig.drawings = vec![trend_line()];
    rig.selected = vec![7];
    rig.frames(&[]);
    let handle = line_start(&rig);
    rig.drag(handle, Vec2::new(-40.0, 25.0));
    assert_eq!(
        rig.card.viewport,
        ChartViewport::default(),
        "the view stayed"
    );
    assert!(rig.commands > 0, "the drawing was edited");
}

#[test]
fn a_drag_over_a_locked_drawing_pans_the_chart() {
    let mut rig = Rig::new();
    let mut line = trend_line();
    line.set_locked(true);
    rig.drawings = vec![line];
    rig.selected = vec![7];
    rig.frames(&[]);
    let handle = line_start(&rig);
    rig.drag(handle, Vec2::new(-90.0, 0.0));
    assert!(
        rig.offset() < 0.0,
        "a locked drawing does not hold the chart"
    );
    assert_eq!(rig.commands, 0, "and is not edited");
}

#[test]
fn a_drawing_tool_draws_and_never_pans() {
    let mut rig = Rig::new();
    rig.tool = Tool::TrendLine;
    rig.frames(&[]);
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(-120.0, 40.0));
    assert_eq!(rig.card.viewport, ChartViewport::default());
    assert!(rig.commands > 0, "the line was committed");
}

#[test]
fn a_saved_chart_comes_back_scrolled_and_a_template_does_not_move_it() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 33.5;
    rig.card.viewport.vertical.manual = Some(PriceRange::new(90.0, 190.0));
    let saved = rig.card.saved_viewport();

    let mut reopened = ChartCard::default();
    reopened.restore_viewport(saved.clone());
    assert_eq!(reopened.viewport.horizontal.right_offset, 33.5);
    assert_eq!(
        reopened.viewport.vertical.manual,
        Some(PriceRange::new(90.0, 190.0))
    );

    // Appearance is what a template carries: applying one leaves the position alone.
    let template = ChartCard::default().appearance();
    rig.card.set_appearance(template);
    assert_eq!(rig.card.saved_viewport(), saved);
}

// MARK: Live data and history

fn kline_at(hour: i64) -> Kline {
    series(1)
        .pop()
        .map(|bar| Kline {
            open_time: hour * HOUR,
            close_time: (hour + 1) * HOUR - 1,
            ..bar
        })
        .expect("a bar")
}

/// The x a bar is drawn at, found by its open time.
fn x_at_time(rig: &Rig, hour: i64) -> f32 {
    let index = rig
        .candles
        .iter()
        .position(|bar| bar.open_time == hour * HOUR)
        .expect("the bar is loaded");
    rig.x_of(index)
}

#[test]
fn a_new_bar_does_not_move_a_chart_scrolled_back() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 25.0;
    rig.frames(&[]);
    let before = x_at_time(&rig, 350);
    for hour in 400..403 {
        rig.candles.push(kline_at(hour));
        rig.frames(&[]);
    }
    assert_eq!(rig.offset(), 28.0, "it counts the three bars that came");
    assert!(close(f64::from(x_at_time(&rig, 350)), f64::from(before)));
}

#[test]
fn a_chart_held_on_the_newest_bar_follows_it() {
    let mut rig = Rig::new();
    rig.frames(&[]);
    rig.candles.push(kline_at(400));
    rig.frames(&[]);
    assert_eq!(rig.offset(), 0.0);
    assert!(rig.card.viewport.horizontal.follows_latest());
}

#[test]
fn a_chart_scrolled_into_empty_space_slides_left_with_a_new_bar() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = -10.0;
    rig.frames(&[]);
    let newest = x_at_time(&rig, 399);
    let older = x_at_time(&rig, 390);
    rig.candles.push(kline_at(400));
    rig.frames(&[]);
    assert_eq!(rig.offset(), -10.0, "the space it left is kept");
    assert!(
        close(f64::from(x_at_time(&rig, 400)), f64::from(newest)),
        "the new bar takes the newest bar's place"
    );
    assert!(x_at_time(&rig, 390) < older, "the rest moved left");
}

#[test]
fn a_chart_scrolled_back_with_its_newest_bar_on_screen_slides_left_with_a_new_bar() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 4.0;
    rig.frames(&[]);
    let newest = x_at_time(&rig, 399);
    for hour in 400..403 {
        rig.candles.push(kline_at(hour));
        rig.frames(&[]);
    }
    assert_eq!(rig.offset(), 4.0, "the new bars never leave the plot");
    assert!(close(f64::from(x_at_time(&rig, 402)), f64::from(newest)));
}

#[test]
fn a_chart_whose_newest_bar_is_off_screen_stays_put_until_it_is_scrolled_back_to_it() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 11.0;
    rig.frames(&[]);
    rig.candles.push(kline_at(400));
    rig.frames(&[]);
    assert_eq!(
        rig.offset(),
        12.0,
        "the default margin of 10 slots hides it past 10.5"
    );
    rig.card.viewport.horizontal.right_offset = 9.0;
    rig.frames(&[]);
    rig.candles.push(kline_at(401));
    rig.frames(&[]);
    assert_eq!(rig.offset(), 9.0, "in view again, it follows the bars");
}

#[test]
fn older_bars_loading_do_not_move_the_view() {
    let mut rig = Rig::new();
    rig.candles = series(400).split_off(100);
    rig.card.viewport.horizontal.right_offset = 150.0;
    rig.frames(&[]);
    let before = x_at_time(&rig, 200);
    let mut older: Vec<Kline> = (0..100).map(kline_at).collect();
    older.append(&mut rig.candles);
    rig.candles = older;
    rig.frames(&[]);
    assert_eq!(rig.offset(), 150.0);
    assert!(
        close(f64::from(x_at_time(&rig, 200)), f64::from(before)),
        "the same bar stays where it was"
    );
}

#[test]
fn a_new_bar_during_a_drag_does_not_make_the_chart_jump() {
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 20.0;
    rig.frames(&[]);
    let from = rig.in_plot();
    rig.press(from);
    rig.drag_to(from, from + Vec2::new(60.0, 0.0));
    let before = rig.offset();
    rig.candles.push(kline_at(400));
    rig.frame(vec![egui::Event::PointerMoved(from + Vec2::new(60.0, 0.0))]);
    assert_eq!(rig.offset(), before + 1.0);
    rig.release(from + Vec2::new(60.0, 0.0));
}

// MARK: Scripts

const PLAIN_SCRIPT: &str = "//@version=6\nindicator(\"Plain\", overlay = true)\nplot(close)\n";
const RANGE_SCRIPT: &str =
    "//@version=6\nindicator(\"Range\", overlay = true)\nplot(chart.left_visible_bar_time)\n";

fn wait_for_script(rig: &mut Rig, id: u64) {
    wait_until(&format!("Pine script {id} did not finish"), || {
        rig.frame(Vec::new());
        rig.card.pine_status(id).is_some()
    });
}

fn generation(rig: &Rig, id: u64) -> u64 {
    rig.card
        .pine
        .generation_for_tests(id)
        .expect("the script ran")
}

#[test]
fn panning_runs_a_script_again_only_if_it_reads_the_visible_range() {
    let mut rig = Rig::new();
    let plain = rig.card.add_pine_instance(None, "Plain", PLAIN_SCRIPT);
    let ranged = rig.card.add_pine_instance(None, "Range", RANGE_SCRIPT);
    wait_for_script(&mut rig, plain);
    wait_for_script(&mut rig, ranged);
    let (plain_before, ranged_before) = (generation(&rig, plain), generation(&rig, ranged));
    let paused_at = std::time::Instant::now();
    rig.card.pine.set_test_now(Some(paused_at));

    let from = rig.in_plot();
    rig.drag(from, Vec2::new(200.0, 40.0));
    rig.frames(&[]);

    assert_eq!(generation(&rig, plain), plain_before, "no rerun for a pan");
    assert_eq!(
        generation(&rig, ranged),
        ranged_before,
        "a pan alone waits for the debounce before the range script runs"
    );
    // Once the pan pauses, the range script follows the view once.
    rig.card.pine.set_test_now(Some(
        paused_at + crate::host::pine::chart::VISIBLE_RANGE_DEBOUNCE,
    ));
    rig.frames(&[]);
    assert!(
        generation(&rig, ranged) > ranged_before,
        "a script that reads chart.left_visible_bar_time follows the view after the pause"
    );
    rig.card.pine.set_test_now(None);
}

#[test]
fn the_chart_says_when_the_view_is_near_the_oldest_bar() {
    let mut rig = Rig::new();
    rig.frames(&[]);
    assert!(
        !rig.card.near_oldest_bar(),
        "400 bars held, the newest 120 shown"
    );
    rig.card.viewport.horizontal.right_offset = 400.0 - 120.0 - 10.0;
    rig.frames(&[]);
    assert!(rig.card.near_oldest_bar());
}

#[test]
fn the_cursor_is_a_crosshair_over_the_plot_and_a_hand_while_dragging() {
    let mut rig = Rig::new();
    let cursor = |rig: &Rig| rig.cursor;
    let from = rig.in_plot();
    rig.frame(vec![egui::Event::PointerMoved(from)]);
    rig.frame(Vec::new());
    assert_eq!(cursor(&rig), egui::CursorIcon::Crosshair);
    rig.press(from);
    rig.drag_to(from, from + Vec2::new(60.0, 0.0));
    assert_eq!(cursor(&rig), egui::CursorIcon::Grabbing);
    rig.release(from + Vec2::new(60.0, 0.0));
    assert_eq!(cursor(&rig), egui::CursorIcon::Crosshair);
}

#[test]
fn each_cursor_shows_its_own_pointer_over_the_plot_and_the_axes_keep_theirs() {
    use crate::model::CursorMode;
    for (mode, over_plot) in [
        (CursorMode::Cross, egui::CursorIcon::Crosshair),
        (CursorMode::Dot, egui::CursorIcon::None),
        (CursorMode::Arrow, egui::CursorIcon::Default),
    ] {
        let mut rig = Rig::new();
        rig.card.set_cursor_mode(mode);
        let plot = rig.in_plot();
        rig.frame(vec![egui::Event::PointerMoved(plot)]);
        rig.frame(Vec::new());
        assert_eq!(rig.cursor, over_plot, "{mode:?} over the plot");
        assert_eq!(rig.card.dot_shown, mode == CursorMode::Dot);
        let price_axis = rig.on_price_axis();
        rig.frame(vec![egui::Event::PointerMoved(price_axis)]);
        rig.frame(Vec::new());
        assert_eq!(rig.cursor, egui::CursorIcon::ResizeVertical, "{mode:?}");
        assert!(!rig.card.dot_shown, "the dot stays on the plot");
        let time_axis = rig.on_time_axis();
        rig.frame(vec![egui::Event::PointerMoved(time_axis)]);
        rig.frame(Vec::new());
        assert_eq!(rig.cursor, egui::CursorIcon::ResizeHorizontal, "{mode:?}");
    }
}

#[test]
fn every_cursor_that_leaves_the_drag_alone_pans_with_it() {
    use crate::model::CursorMode;
    for mode in CursorMode::ALL.into_iter().filter(|mode| mode.caps().pans) {
        let mut rig = Rig::new();
        rig.card.set_cursor_mode(mode);
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(100.0, 0.0));
        assert!(rig.offset() > 0.0, "{mode:?} pans: {}", rig.offset());
        assert!(
            rig.card.viewport.vertical.is_auto(),
            "{mode:?} left the price scale alone"
        );
    }
}

#[test]
fn the_eraser_holds_the_drag_so_the_chart_never_pans_but_the_axes_and_wheel_still_work() {
    use crate::model::CursorMode;
    let mut rig = Rig::new();
    rig.cursor_mode = CursorMode::Eraser;
    rig.card.set_cursor_mode(CursorMode::Eraser);
    rig.frames(&[]);
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(120.0, 0.0));
    assert_eq!(rig.offset(), 0.0, "no pan under the Eraser");
    assert_eq!(rig.cursor, egui::CursorIcon::Crosshair);
    // The price axis still stretches the scale and the wheel still zooms.
    let axis = rig.on_price_axis();
    rig.drag(axis, Vec2::new(-40.0, -60.0));
    assert!(
        !rig.card.viewport.vertical.is_auto(),
        "the price axis answers"
    );
    let before = rig.card.viewport.horizontal.visible;
    rig.frame(vec![
        egui::Event::PointerMoved(from),
        egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::new(0.0, 60.0),
            modifiers: Modifiers::NONE,
            phase: egui::TouchPhase::Move,
            source: egui::MouseWheelSource::Unknown,
        },
    ]);
    rig.frames(&[]);
    assert!(
        rig.card.viewport.horizontal.visible != before,
        "the wheel zooms"
    );
}

/// A rig on the Demonstration cursor.
fn demonstrating() -> Rig {
    use crate::model::CursorMode;
    let mut rig = Rig::new();
    rig.cursor_mode = CursorMode::Demonstration;
    rig.card.set_cursor_mode(CursorMode::Demonstration);
    rig.frames(&[]);
    rig
}

fn strokes(rig: &Rig) -> Vec<usize> {
    use crate::model::cursor::demo::MarkShape;
    rig.card
        .demo
        .marks()
        .iter()
        .map(|mark| match &mark.shape {
            MarkShape::Stroke(points) => points.len(),
            MarkShape::Dot(_) => 0,
        })
        .collect()
}

/// How far (ms of chart time) the single stroke on the card reaches from where it began.
fn stroke_reach(rig: &Rig) -> i64 {
    use crate::model::cursor::demo::MarkShape;
    match &rig.card.demo.marks()[0].shape {
        MarkShape::Stroke(points) => {
            points.last().expect("a point").time_ms - points.first().expect("a point").time_ms
        }
        MarkShape::Dot(_) => 0,
    }
}

#[test]
fn a_quick_stroke_reaches_where_the_button_was_let_go() {
    let mut rig = demonstrating();
    let from = rig.in_plot();
    let far = from + Vec2::new(150.0, 0.0);
    // The press, one move past the drag threshold, then the last of the move arrives with the
    // release in one frame: the stroke must take that position, not stop at the move before it.
    rig.press(from);
    rig.frame(vec![egui::Event::PointerMoved(from + Vec2::new(12.0, 0.0))]);
    rig.frame(vec![egui::Event::PointerMoved(far), rig.button(far, false)]);
    let wanted = (130.0 / rig.slot_width()) as i64 * HOUR;
    assert!(
        stroke_reach(&rig) >= wanted,
        "the stroke reaches {} ms, the hand went {wanted}+ ms",
        stroke_reach(&rig)
    );
    assert!(!rig.card.demonstration_claims_drag(), "and it is finished");
}

#[test]
fn a_drag_under_demonstration_draws_a_stroke_and_never_pans() {
    let mut rig = demonstrating();
    let from = rig.in_plot();
    rig.press(from);
    rig.drag_to(from, from + Vec2::new(90.0, 40.0));
    assert!(
        rig.card.demonstration_claims_drag(),
        "held while it is drawn"
    );
    rig.release(from + Vec2::new(90.0, 40.0));
    assert_eq!(rig.offset(), 0.0, "the chart stayed");
    assert!(rig.card.viewport.vertical.is_auto());
    let lengths = strokes(&rig);
    assert_eq!(lengths.len(), 1);
    assert!(lengths[0] >= 4, "a point for each move: {lengths:?}");
    assert!(
        !rig.card.demonstration_claims_drag(),
        "let go with the button"
    );
    assert_eq!(rig.cursor, egui::CursorIcon::Default, "the plain arrow");
}

#[test]
fn alt_click_puts_a_dot_and_a_plain_click_leaves_nothing() {
    let mut rig = demonstrating();
    let at = rig.in_plot();
    rig.press(at);
    rig.release(at);
    assert!(
        rig.card.demo.marks().is_empty(),
        "a plain click marks nothing"
    );
    rig.modifiers = Modifiers::ALT;
    rig.frames(&[]);
    rig.press(at);
    rig.release(at);
    assert_eq!(strokes(&rig), vec![0], "one dot");
}

#[test]
fn the_marks_fade_away_by_the_clock_not_by_the_frames() {
    use crate::model::cursor::demo::{FADE_SECS, HOLD_SECS};
    let mut rig = demonstrating();
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(60.0, 0.0));
    assert_eq!(rig.card.demo.marks().len(), 1);
    // Frames close together change nothing; one a while later finds it gone.
    for _ in 0..30 {
        rig.frame(Vec::new());
    }
    assert_eq!(rig.card.demo.marks().len(), 1, "still held");
    rig.time += HOLD_SECS + FADE_SECS + 1.0;
    rig.frame(Vec::new());
    assert!(rig.card.demo.marks().is_empty());
}

#[test]
fn another_cursor_or_another_market_drops_the_marks_and_nothing_is_a_drawing() {
    use crate::model::CursorMode;
    let mut rig = demonstrating();
    let from = rig.in_plot();
    rig.drag(from, Vec2::new(60.0, 0.0));
    assert_eq!(rig.commands, 0, "a mark is never a drawing command");
    assert_eq!(rig.card.demo.marks().len(), 1);
    rig.card.abort_drawing();
    assert!(rig.card.demo.marks().is_empty(), "another market");
    rig.drag(from, Vec2::new(60.0, 0.0));
    assert_eq!(rig.card.demo.marks().len(), 1);
    rig.card.set_cursor_mode(CursorMode::Cross);
    assert!(rig.card.demo.marks().is_empty(), "another cursor");
}

#[test]
fn demonstration_leaves_the_drawings_alone_and_the_axes_working() {
    let mut rig = demonstrating();
    rig.drawings.push(Drawing::Ruler {
        id: 1,
        a: Anchor {
            time_ms: 380 * HOUR,
            price: 120.0,
        },
        b: Anchor {
            time_ms: 390 * HOUR,
            price: 140.0,
        },
    });
    let axis = rig.on_price_axis();
    rig.drag(axis, Vec2::new(-40.0, -60.0));
    assert!(
        !rig.card.viewport.vertical.is_auto(),
        "the price axis answers"
    );
    assert_eq!(rig.commands, 0);
    assert_eq!(rig.drawings.len(), 1);
}

#[test]
fn once_the_values_tooltip_shows_the_press_is_its_and_the_chart_does_not_pan() {
    let mut rig = Rig::new();
    let from = rig.in_plot();
    rig.press(from);
    rig.time += 0.6;
    rig.frame(Vec::new());
    assert!(rig.card.shows_values_tooltip());
    rig.drag_to(from, from + Vec2::new(120.0, 0.0));
    assert_eq!(rig.offset(), 0.0, "held for the tooltip, not panned");
    rig.release(from + Vec2::new(120.0, 0.0));
    // The next press, moved at once, is an ordinary pan.
    rig.drag(from, Vec2::new(100.0, 0.0));
    assert!(rig.offset() > 0.0);
}

#[test]
fn a_long_touch_is_only_the_tooltips_while_the_tooltip_has_the_press() {
    let mut rig = Rig::new();
    let at = rig.in_plot();
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    assert!(
        !rig.long_press_values,
        "before any press the menu is the long touch's"
    );
    rig.press(at);
    assert!(!rig.long_press_values, "still waiting for the hold");
    rig.time += 0.6;
    rig.frame(Vec::new());
    rig.frame(Vec::new());
    assert!(rig.card.shows_values_tooltip());
    assert!(rig.long_press_values, "the tooltip has the press");
    // The long touch arrives with the release: the frame that sees it still has the tooltip's press.
    rig.frame(vec![rig.button(at, false)]);
    assert!(rig.long_press_values);
    rig.frame(Vec::new());
    assert!(
        !rig.long_press_values,
        "and the next press starts from nothing"
    );
}

#[test]
fn a_press_the_tooltip_never_took_keeps_its_long_touch_menu() {
    use crate::model::CursorMode;
    // On a drawing the press is the drawing's, so there is no tooltip and the menu is not taken.
    let mut rig = Rig::new();
    let covering = Drawing::build(
        Tool::Rectangle,
        1,
        &[
            Anchor {
                time_ms: 0,
                price: 0.0,
            },
            Anchor {
                time_ms: 400 * HOUR,
                price: 10_000.0,
            },
        ],
        Tool::Rectangle.default_style(),
    )
    .expect("a rectangle");
    rig.drawings.push(covering);
    // Selected, so that its inside is a place to press it.
    rig.selected = vec![1];
    rig.frames(&[]);
    let at = rig.in_plot();
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    rig.press(at);
    rig.time += 0.6;
    rig.frame(Vec::new());
    rig.frame(Vec::new());
    assert!(!rig.card.shows_values_tooltip());
    assert!(
        !rig.long_press_values,
        "a drawing, locked or not, keeps its long-touch menu"
    );
    rig.release(at);

    // The option off, and the cursors that use the press themselves.
    for (on, mode) in [
        (false, CursorMode::Cross),
        (true, CursorMode::Demonstration),
        (true, CursorMode::Eraser),
    ] {
        let mut rig = Rig::new();
        rig.card.set_values_tooltip(on);
        rig.cursor_mode = mode;
        rig.card.set_cursor_mode(mode);
        let at = rig.in_plot();
        rig.frame(vec![egui::Event::PointerMoved(at)]);
        rig.press(at);
        rig.time += 0.6;
        rig.frame(Vec::new());
        rig.frame(Vec::new());
        assert!(!rig.long_press_values, "{mode:?} with the option {on}");
    }
}

#[test]
fn an_armed_drawing_tool_never_has_its_press_taken_by_the_tooltip() {
    let mut rig = Rig::new();
    rig.tool = Tool::TrendLine;
    rig.frames(&[]);
    let from = rig.in_plot();
    let to = from + Vec2::new(120.0, 40.0);
    rig.press(from);
    // Held still well past the long press, then dragged: the drag draws the line.
    rig.time += 0.6;
    rig.frame(Vec::new());
    rig.frame(Vec::new());
    assert!(
        !rig.card.shows_values_tooltip(),
        "a tool is armed: no tooltip"
    );
    assert!(!rig.long_press_values);
    rig.drag_to(from, to);
    rig.release(to);
    assert!(rig.commands >= 1, "the drag placed its line");
}

#[test]
fn a_cursor_change_moves_nothing_on_the_chart() {
    use crate::model::CursorMode;
    let mut rig = Rig::new();
    rig.card.viewport.horizontal.right_offset = 37.5;
    rig.frames(&[]);
    let (offset, range) = (rig.offset(), rig.range());
    for mode in CursorMode::ALL {
        rig.card.set_cursor_mode(mode);
        rig.frames(&[]);
        assert_eq!(rig.offset(), offset, "{mode:?} kept the view");
        assert_eq!(rig.range(), range, "{mode:?} kept the price range");
    }
}

// MARK: Cost

/// Prints what a frame of a drag costs over long histories. Run with
/// `cargo test --release --lib drag_frame_cost -- --ignored --nocapture`.
#[test]
#[ignore = "a measurement, not a check"]
fn drag_frame_cost_report() {
    for count in [100, 10_000, 100_000] {
        let mut rig = Rig::new();
        rig.candles = series(count);
        rig.drawings = (0..200)
            .map(|index| {
                let anchors = [
                    Anchor {
                        time_ms: (count as i64 - 60 + index % 40) * HOUR,
                        price: 100.0 + index as f64,
                    },
                    Anchor {
                        time_ms: (count as i64 - 10) * HOUR,
                        price: 120.0 + index as f64,
                    },
                ];
                Drawing::build(
                    Tool::TrendLine,
                    index as u64 + 1,
                    &anchors,
                    Tool::TrendLine.default_style(),
                )
                .expect("builds")
            })
            .collect();
        rig.frames(&[]);
        let from = rig.in_plot();
        rig.press(from);
        let frames = 60;
        let started = std::time::Instant::now();
        for step in 1..=frames {
            let at = from + Vec2::new(step as f32 * 3.0, step as f32 * 0.5);
            rig.frame(vec![egui::Event::PointerMoved(at)]);
        }
        let per_frame = started.elapsed() / frames;
        println!("{count:>7} candles, 200 drawings: {per_frame:?} per drag frame");
        rig.release(from);
    }
}

// MARK: The price axis fits its labels

fn level(count: usize, base: f64) -> Vec<Kline> {
    (0..count)
        .map(|index| {
            let close = base * (1.0 + (index as f64 * 0.3).sin() * 0.05);
            Kline {
                open_time: index as i64 * HOUR,
                close_time: (index as i64 + 1) * HOUR - 1,
                open: close,
                high: close * 1.01,
                low: close * 0.99,
                close,
                volume: 1.0,
            }
        })
        .collect()
}

/// The axis of a chart of `candles`, with no countdown to reserve room for: what is measured is
/// the price labels alone (the countdown's room is in `countdown_tests`).
fn axis_width_of(candles: Vec<Kline>) -> f32 {
    let mut rig = Rig::new();
    rig.card.appearance_mut().canvas.bar_countdown = false;
    rig.candles = candles;
    rig.frames(&[]);
    rig.rect.right() - rig.probe().plot.right()
}

#[test]
fn a_price_out_of_view_does_not_widen_the_axis() {
    let plain = axis_width_of(level(400, 150.0));
    let mut spiked = level(400, 150.0);
    spiked[0].high = 98_765_432.0;
    // The spike is the oldest bar, far outside the 100 or so the plot shows.
    assert_eq!(axis_width_of(spiked), plain);
}

#[test]
fn a_drag_over_bars_picks_them_in_order_and_does_not_pan() {
    for backwards in [false, true] {
        let mut rig = Rig::new();
        rig.card.set_pick_kind(PickKind::LogsRange);
        rig.selecting = true;
        rig.frames(&[]);
        let start = rig.probe().start;
        let (a, b) = (start + 10, start + 20);
        let (from, to) = (rig.x_of(a), rig.x_of(b));
        let y = rig.in_plot().y;
        let before = rig.offset();
        if backwards {
            rig.press(Pos2::new(to, y));
            rig.drag_to(Pos2::new(to, y), Pos2::new(from, y));
            rig.release(Pos2::new(from, y));
        } else {
            rig.press(Pos2::new(from, y));
            rig.drag_to(Pos2::new(from, y), Pos2::new(to, y));
            rig.release(Pos2::new(to, y));
        }
        let candles = &rig.candles;
        assert_eq!(
            rig.picked_range,
            Some((candles[a].open_time, candles[b].open_time)),
            "backwards: {backwards}"
        );
        assert_eq!(rig.offset(), before, "the drag is not a pan");
    }
}

#[test]
fn a_click_on_a_bar_picks_that_bar_alone() {
    let mut rig = Rig::new();
    rig.card.set_pick_kind(PickKind::LogsRange);
    rig.selecting = true;
    rig.frames(&[]);
    let index = rig.probe().start + 15;
    let at = Pos2::new(rig.x_of(index), rig.in_plot().y);
    rig.press(at);
    rig.release(at);
    let time = rig.candles[index].open_time;
    assert_eq!(rig.picked_range, Some((time, time)));
}

#[test]
fn a_range_picker_has_the_drag_to_itself_under_demonstration() {
    use crate::model::CursorMode;
    let mut rig = Rig::new();
    rig.cursor_mode = CursorMode::Demonstration;
    rig.card.set_cursor_mode(CursorMode::Demonstration);
    rig.card.set_pick_kind(PickKind::LogsRange);
    rig.selecting = true;
    rig.frames(&[]);
    let probe = rig.probe();
    let first = probe.start + 30;
    let y = rig.in_plot().y;
    let from = Pos2::new(rig.x_of(first), y);
    let to = Pos2::new(rig.x_of(first + 20), y);
    rig.press(from);
    rig.drag_to(from, to);
    assert!(
        rig.card.demo.marks().is_empty() && !rig.card.demonstration_claims_drag(),
        "no stroke is drawn over the bars being picked"
    );
    rig.release(to);
    assert!(
        rig.picked_range.is_some(),
        "the picker still gets its range"
    );
    assert!(rig.card.demo.marks().is_empty());
}

#[test]
fn a_drag_past_the_plot_ends_on_the_last_bar_shown() {
    let mut rig = Rig::new();
    rig.card.set_pick_kind(PickKind::LogsRange);
    rig.selecting = true;
    rig.frames(&[]);
    let probe = rig.probe();
    let first = probe.start + 30;
    let y = rig.in_plot().y;
    rig.press(Pos2::new(rig.x_of(first), y));
    rig.drag_to(
        Pos2::new(rig.x_of(first), y),
        Pos2::new(rig.rect.right() + 200.0, y),
    );
    rig.release(Pos2::new(rig.rect.right() + 200.0, y));
    let (from, to) = rig.picked_range.expect("picked");
    assert_eq!(from, rig.candles[first].open_time);
    assert!(to >= from && to <= rig.candles.last().unwrap().open_time);
    assert!(to > from, "the end is a later bar");
}

#[test]
fn nothing_is_picked_and_the_chart_still_pans_when_the_mode_is_off() {
    let mut rig = Rig::new();
    rig.card.set_pick_kind(PickKind::LogsRange);
    let before = rig.offset();
    rig.drag(rig.in_plot(), Vec2::new(-120.0, 0.0));
    assert_eq!(rig.picked_range, None);
    assert_ne!(rig.offset(), before, "the drag panned");
}

#[test]
fn the_band_over_the_listed_bars_draws_without_moving_the_view() {
    let mut rig = Rig::new();
    let start = rig.probe().start;
    let (a, b) = (
        rig.candles[start + 5].open_time,
        rig.candles[start + 25].open_time,
    );
    let before = rig.offset();
    rig.card.set_logs_range(Some((a, b)));
    rig.frames(&[]);
    assert_eq!(rig.card.logs_range(), Some((a, b)));
    assert_eq!(rig.offset(), before);
    // Out of view on the left: nothing to draw, and no panic.
    rig.card.set_logs_range(Some((-10 * HOUR, -5 * HOUR)));
    rig.frames(&[]);
}

/// The drag over bars, and the band it leaves, as pictures. Run by hand with `DEGENVIEW_GALLERY_DIR`.
#[test]
#[ignore = "writes images for a person to look at"]
fn gallery_of_the_bar_range() {
    use crate::ui::render_tests::{Screen, gallery_dir};
    use crate::ui::theme::{self, AppTheme};
    if gallery_dir().is_none() {
        return;
    }
    let candles = series(400);
    for (name, appearance) in [("dark", AppTheme::Dark), ("light", AppTheme::Light)] {
        let mut screen = Screen::new(SIZE);
        theme::apply(&screen.ctx, appearance);
        let mut card = ChartCard::default();
        card.set_timeframe(Timeframe::HOUR_1);
        let mut selecting = true;
        card.set_pick_kind(PickKind::LogsRange);
        let picked = std::cell::Cell::new(None);
        let frame = |screen: &mut Screen,
                     card: &mut ChartCard,
                     selecting: bool,
                     events: Vec<egui::Event>| {
            theme::sync(&screen.ctx);
            screen.run(events, |ui| {
                let drawings: Vec<Drawing> = Vec::new();
                let mut frame = DrawingFrame::new(&drawings, Tool::Cursor, None, 100);
                let mut replay = ReplayChartFrame {
                    selecting,
                    active: false,
                    picked_ms: None,
                    picked_range: None,
                };
                card.body(
                    ui,
                    "BTCUSDT",
                    &candles,
                    None,
                    None,
                    PriceScaleMode::Regular,
                    DataSource::Binance,
                    &IndicatorConfig::default(),
                    None,
                    1,
                    &mut frame,
                    &mut replay,
                );
                picked.set(picked.get().or(replay.picked_range));
            })
        };
        for _ in 0..3 {
            frame(&mut screen, &mut card, selecting, Vec::new());
        }
        let probe = card.probe.expect("drawn");
        let x = |index: usize| {
            probe.plot.left()
                + probe.slot_width * (index as f32 - probe.start as f32 + 0.5 + probe.lead)
        };
        let y = probe.plot.top() + 200.0;
        let (a, b) = (probe.start + 40, probe.start + 70);
        let button = |at: Pos2, pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        // Armed, the pointer over a bar.
        let output = frame(
            &mut screen,
            &mut card,
            selecting,
            vec![egui::Event::PointerMoved(Pos2::new(x(a), y))],
        );
        screen.save(&format!("bar-range-hover-{name}"), output);
        frame(
            &mut screen,
            &mut card,
            selecting,
            vec![button(Pos2::new(x(a), y), true)],
        );
        let mut last = None;
        for step in 1..=6 {
            let at = Pos2::new(x(a) + (x(b) - x(a)) * step as f32 / 6.0, y);
            last = Some(frame(
                &mut screen,
                &mut card,
                selecting,
                vec![egui::Event::PointerMoved(at)],
            ));
        }
        screen.save(&format!("bar-range-drag-{name}"), last.expect("a frame"));
        frame(
            &mut screen,
            &mut card,
            selecting,
            vec![button(Pos2::new(x(b), y), false)],
        );
        let (from, to) = picked.get().expect("picked");
        selecting = false;
        card.set_pick_kind(PickKind::default());
        card.set_logs_range(Some((from, to)));
        let mut last = None;
        for _ in 0..3 {
            last = Some(frame(&mut screen, &mut card, selecting, Vec::new()));
        }
        screen.save(&format!("bar-range-set-{name}"), last.expect("a frame"));
    }
}

// MARK: Select portion

mod select_portion {
    use super::*;

    fn selecting() -> Rig {
        let mut rig = Rig::new();
        rig.card.set_snapshot_select(true);
        rig.frames(&[]);
        rig
    }

    #[test]
    fn a_drag_does_not_pan_and_leaves_drawings_alone() {
        let mut rig = selecting();
        rig.drawings = vec![trend_line()];
        let before = (rig.drawings.clone(), rig.card.viewport);
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(120.0, 60.0));
        // Start it on the line itself, too.
        let on_line = Pos2::new(rig.x_of(340), rig.y_of(255.0));
        rig.drag(on_line, Vec2::new(-90.0, 40.0));
        assert_eq!((rig.drawings.clone(), rig.card.viewport), before);
        assert_eq!(rig.commands, 0, "no drawing, no undo step");
    }

    #[test]
    fn the_axes_do_not_scale_either() {
        let mut rig = selecting();
        let viewport = rig.card.viewport;
        let axis = rig.on_price_axis();
        rig.drag(axis, Vec2::new(0.0, -80.0));
        let axis = rig.on_time_axis();
        rig.drag(axis, Vec2::new(80.0, 0.0));
        assert_eq!(rig.card.viewport, viewport);
    }

    #[test]
    fn the_wheel_and_a_swipe_do_nothing() {
        let mut rig = selecting();
        let viewport = rig.card.viewport;
        let at = rig.in_plot();
        rig.frame(vec![egui::Event::PointerMoved(at)]);
        for delta in [Vec2::new(0.0, 40.0), Vec2::new(60.0, 3.0)] {
            rig.frame(vec![egui::Event::MouseWheel {
                unit: egui::MouseWheelUnit::Point,
                delta,
                phase: egui::TouchPhase::Move,
                modifiers: Modifiers::NONE,
                source: egui::MouseWheelSource::Unknown,
            }]);
            rig.frames(&[]);
        }
        assert_eq!(rig.card.viewport, viewport);
    }

    #[test]
    fn the_card_does_not_ask_for_a_cursor_of_its_own() {
        let mut rig = selecting();
        for at in [rig.in_plot(), rig.on_price_axis(), rig.on_time_axis()] {
            rig.frame(vec![egui::Event::PointerMoved(at)]);
            assert_eq!(rig.cursor, egui::CursorIcon::Default, "{at:?}");
        }
    }

    #[test]
    fn it_ends_when_the_workspace_says_so() {
        let mut rig = selecting();
        rig.card.set_snapshot_select(false);
        rig.frames(&[]);
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(100.0, 0.0));
        assert!(rig.offset() > 1.0, "the chart pans again");
    }
}

// MARK: Zoom In

mod zoom_in {
    use super::*;

    fn armed() -> Rig {
        let mut rig = Rig::new();
        rig.card.set_zoom_armed(true);
        rig.frames(&[]);
        rig
    }

    fn escape() -> egui::Event {
        egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    /// The price drawn at `y`, on the scale the chart has now.
    fn price_at(rig: &Rig, y: f32) -> f64 {
        let probe = rig.probe();
        probe.maximum
            - f64::from((y - probe.plot.top()) / probe.plot.height())
                * (probe.maximum - probe.minimum)
    }

    /// The (fractional) bar index under `x`.
    fn bar_at(rig: &Rig, x: f32) -> f64 {
        let probe = rig.probe();
        f64::from((x - probe.plot.left()) / probe.slot_width - probe.lead - 0.5)
            + probe.start as f64
    }

    #[test]
    fn a_drag_zooms_both_axes_to_the_rectangle() {
        let mut rig = armed();
        let from = rig.in_plot();
        let to = from + Vec2::new(200.0, 120.0);
        let (first, last) = (bar_at(&rig, from.x), bar_at(&rig, to.x));
        let (top, bottom) = (price_at(&rig, from.y), price_at(&rig, to.y));
        let before = rig.card.viewport.horizontal.visible;
        let original = rig.card.viewport;
        rig.press(from);
        rig.drag_to(from, to);
        rig.release(to);
        let was = rig
            .card
            .take_zoomed()
            .expect("the workspace is told to put the tool down");
        assert_eq!(
            was.viewport, original,
            "and which view the zoom started from"
        );
        assert!(rig.card.viewport.horizontal.visible < before);
        let slot = f64::from(rig.slot_width());
        let plot = rig.probe().plot;
        // The bars under the rectangle's sides are now at the plot's sides, within half a bar.
        let left = f64::from(plot.left())
            + slot * (first - rig.probe().start as f64 + 0.5 + f64::from(rig.probe().lead));
        assert!(
            (left - f64::from(plot.left())).abs() <= slot * 1.01,
            "left {left}"
        );
        let right_bar = bar_at(&rig, plot.right());
        assert!(
            (right_bar - last).abs() <= 1.01,
            "right {right_bar} vs {last}"
        );
        // The price range is the rectangle's, and autoscale is off.
        let (low, high) = rig.range();
        assert!(close(high, top), "top {high} vs {top}");
        assert!(close(low, bottom), "bottom {low} vs {bottom}");
        assert!(!rig.card.viewport.vertical.is_auto());
        assert_eq!(rig.commands, 0, "no drawing, no undo step");
    }

    #[test]
    fn every_drag_direction_gives_the_same_view() {
        let start = Pos2::new(0.0, 0.0);
        let _ = start;
        let mut views = Vec::new();
        for flip in [(1.0, 1.0), (-1.0, 1.0), (1.0, -1.0), (-1.0, -1.0)] {
            let mut rig = armed();
            let centre = rig.in_plot();
            let (a, b) = (
                centre - Vec2::new(90.0 * flip.0, 60.0 * flip.1),
                centre + Vec2::new(90.0 * flip.0, 60.0 * flip.1),
            );
            rig.press(a);
            rig.drag_to(a, b);
            rig.release(b);
            assert!(rig.card.take_zoomed().is_some());
            views.push((
                rig.card.viewport.horizontal.visible,
                rig.card.viewport.horizontal.right_offset,
                rig.range(),
            ));
        }
        for view in &views[1..] {
            assert_eq!(view.0, views[0].0);
            assert!(close(view.1, views[0].1), "{} vs {}", view.1, views[0].1);
            assert!(close(view.2.0, views[0].2.0) && close(view.2.1, views[0].2.1));
        }
    }

    #[test]
    fn the_pointer_shows_the_zoom_cursor_over_the_plot_only() {
        let mut rig = armed();
        let at = rig.in_plot();
        rig.frame(vec![egui::Event::PointerMoved(at)]);
        assert_eq!(rig.cursor, egui::CursorIcon::ZoomIn);
        let axis = rig.on_price_axis();
        rig.frame(vec![egui::Event::PointerMoved(axis)]);
        assert_eq!(rig.cursor, egui::CursorIcon::ResizeVertical);
        // Not armed: the usual crosshair.
        let mut plain = Rig::new();
        let at = plain.in_plot();
        plain.frame(vec![egui::Event::PointerMoved(at)]);
        assert_ne!(plain.cursor, egui::CursorIcon::ZoomIn);
    }

    #[test]
    fn a_drag_never_pans_and_leaves_drawings_alone() {
        let mut rig = armed();
        rig.drawings = vec![trend_line()];
        let before = rig.drawings.clone();
        // Start the rectangle on the line itself.
        let from = Pos2::new(rig.x_of(340), rig.y_of(255.0));
        rig.drag(from, Vec2::new(-120.0, 80.0));
        assert_eq!(rig.drawings, before);
        assert_eq!(rig.commands, 0);
        assert!(
            rig.card.take_zoomed().is_some(),
            "it zoomed instead of moving the line or panning"
        );
    }

    #[test]
    fn an_unarmed_drag_still_pans() {
        let mut rig = Rig::new();
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(100.0, 0.0));
        assert!(rig.offset() > 1.0);
        assert!(rig.card.take_zoomed().is_none());
        assert!(!rig.card.can_zoom_out());
    }

    #[test]
    fn escape_cancels_the_rectangle_and_the_release_does_nothing() {
        let mut rig = armed();
        let (from, to) = (rig.in_plot(), rig.in_plot() + Vec2::new(180.0, 100.0));
        let viewport = rig.card.viewport;
        rig.press(from);
        rig.drag_to(from, to);
        rig.escape_consumed = false;
        rig.frame(vec![escape()]);
        assert!(
            rig.escape_consumed,
            "the first Escape is spent on the rectangle"
        );
        rig.drag_to(to, to + Vec2::new(20.0, 20.0));
        rig.release(to);
        assert_eq!(rig.card.viewport, viewport);
        assert!(rig.card.take_zoomed().is_none());
        assert!(!rig.card.zoom_claims_drag());
        // Idle, an Escape is not the card's: the workspace disarms the tool with it.
        rig.escape_consumed = false;
        rig.frame(vec![escape()]);
        assert!(!rig.escape_consumed);
    }

    #[test]
    fn a_second_button_cancels_the_rectangle() {
        let mut rig = armed();
        let (from, to) = (rig.in_plot(), rig.in_plot() + Vec2::new(180.0, 100.0));
        let viewport = rig.card.viewport;
        rig.press(from);
        rig.drag_to(from, to);
        rig.frame(vec![egui::Event::PointerButton {
            pos: to,
            button: egui::PointerButton::Secondary,
            pressed: true,
            modifiers: Modifiers::NONE,
        }]);
        rig.release(to);
        assert_eq!(rig.card.viewport, viewport);
        assert!(rig.card.take_zoomed().is_none());
    }

    #[test]
    fn losing_the_window_or_the_tool_drops_the_rectangle() {
        for how in 0..3 {
            let mut rig = armed();
            let (from, to) = (rig.in_plot(), rig.in_plot() + Vec2::new(180.0, 100.0));
            let viewport = rig.card.viewport;
            rig.press(from);
            rig.drag_to(from, to);
            assert!(rig.card.zoom_claims_drag());
            match how {
                0 => {
                    rig.focused = false;
                    rig.frame(Vec::new());
                    rig.focused = true;
                }
                1 => {
                    rig.card.set_zoom_armed(false);
                    rig.frame(Vec::new());
                }
                _ => {
                    // The card goes unseen for a frame (another tab), then comes back.
                    for _ in 0..2 {
                        rig.time += 0.016;
                        let input = egui::RawInput {
                            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, SIZE)),
                            time: Some(rig.time),
                            ..Default::default()
                        };
                        let _ = rig.ctx.run_ui(input, |_| {});
                    }
                    rig.frame(Vec::new());
                }
            }
            assert!(!rig.card.zoom_claims_drag(), "case {how}");
            rig.release(to);
            assert_eq!(rig.card.viewport, viewport, "case {how}");
            assert!(rig.card.take_zoomed().is_none(), "case {how}");
        }
    }

    #[test]
    fn a_tiny_drag_zooms_nothing_and_leaves_the_tool_armed() {
        let mut rig = armed();
        let from = rig.in_plot();
        let viewport = rig.card.viewport;
        // Past egui's drag threshold, under the minimum selection.
        rig.drag(from, Vec2::new(7.0, 7.0));
        assert_eq!(rig.card.viewport, viewport);
        assert!(rig.card.take_zoomed().is_none());
        assert!(rig.card.zoom_is_live(true, false));
        // A plain click does nothing either.
        rig.press(from);
        rig.release(from);
        assert_eq!(rig.card.viewport, viewport);
    }

    #[test]
    fn a_flat_rectangle_zooms_time_only() {
        let mut rig = armed();
        let from = rig.in_plot();
        let before = rig.card.viewport.horizontal.visible;
        rig.drag(from, Vec2::new(200.0, 3.0));
        assert!(rig.card.take_zoomed().is_some());
        assert!(rig.card.viewport.horizontal.visible < before);
        assert!(
            rig.card.viewport.vertical.is_auto(),
            "the price axis is left alone"
        );
    }

    #[test]
    fn a_zoom_into_old_history_stays_in_old_history() {
        let mut rig = armed();
        rig.card.viewport.horizontal.right_offset = 200.0;
        rig.frames(&[]);
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(150.0, 100.0));
        assert!(rig.card.take_zoomed().is_some());
        assert!(
            rig.offset() > 150.0,
            "not thrown to the newest bar: {}",
            rig.offset()
        );
        assert!(!rig.card.viewport.horizontal.follows_latest());
    }

    #[test]
    fn the_result_is_always_a_view_the_chart_can_draw() {
        // Whatever is dragged, from anywhere, to anywhere, even off the plot.
        let corners = [(-400.0, -400.0), (900.0, 900.0), (3.0, 500.0), (700.0, 5.0)];
        for &(dx, dy) in &corners {
            let mut rig = armed();
            let from = rig.in_plot();
            rig.drag(from, Vec2::new(dx, dy));
            let h = rig.card.viewport.horizontal;
            let (low, high) = rig
                .card
                .viewport
                .horizontal
                .offset_limits(rig.candles.len());
            assert!(h.right_offset.is_finite() && h.right_offset >= low && h.right_offset <= high);
            assert!(h.visible >= MIN_VISIBLE);
            if let Some(range) = rig.card.viewport.vertical.manual {
                assert!(range.is_valid(false));
            }
        }
    }

    #[test]
    fn a_logarithmic_range_is_ratio_correct() {
        let mut rig = armed();
        rig.scale_mode = PriceScaleMode::Logarithmic;
        rig.frames(&[]);
        let probe = rig.probe();
        let (min, max, top, height) = (
            probe.minimum,
            probe.maximum,
            probe.plot.top(),
            probe.plot.height(),
        );
        let from = rig.in_plot();
        let to = from + Vec2::new(160.0, 100.0);
        rig.press(from);
        rig.drag_to(from, to);
        rig.release(to);
        assert!(rig.card.take_zoomed().is_some());
        let range = rig.card.viewport.vertical.manual.expect("manual range");
        // Prices read through the log map, not linearly.
        let at =
            |y: f32| (min.ln() + (max.ln() - min.ln()) * f64::from(1.0 - (y - top) / height)).exp();
        assert!(
            close(range.maximum, at(from.y)),
            "{} vs {}",
            range.maximum,
            at(from.y)
        );
        assert!(
            close(range.minimum, at(to.y)),
            "{} vs {}",
            range.minimum,
            at(to.y)
        );
        assert!(range.minimum > 0.0);
    }

    #[test]
    fn the_axes_and_panes_keep_their_own_drags_while_armed() {
        let mut rig = armed();
        let axis = rig.on_price_axis();
        rig.drag(axis, Vec2::new(0.0, -60.0));
        assert!(
            !rig.card.viewport.vertical.is_auto(),
            "the price axis still stretches"
        );
        assert!(rig.card.take_zoomed().is_none());
        let visible = rig.card.viewport.horizontal.visible;
        let axis = rig.on_time_axis();
        rig.drag(axis, Vec2::new(-80.0, 0.0));
        assert!(
            rig.card.viewport.horizontal.visible != visible,
            "the time axis still stretches"
        );
        assert!(rig.card.take_zoomed().is_none());
    }

    #[test]
    fn the_replay_start_picker_wins_the_pointer() {
        let mut rig = armed();
        rig.selecting = true;
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(160.0, 90.0));
        assert!(rig.card.take_zoomed().is_none(), "the picker is not a zoom");
        assert!(!rig.card.can_zoom_out());
    }

    #[test]
    fn zoom_out_goes_back_to_the_exact_views_in_turn() {
        let mut rig = armed();
        assert!(!rig.card.can_zoom_out());
        let first = rig.card.viewport;
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(250.0, 150.0));
        assert!(rig.card.take_zoomed().is_some());
        let second = rig.card.viewport;
        assert!(rig.card.can_zoom_out());
        rig.card.set_zoom_armed(true);
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(120.0, 80.0));
        assert!(rig.card.take_zoomed().is_some());
        rig.card.zoom_out();
        assert_eq!(rig.card.viewport, second);
        rig.card.zoom_out();
        assert_eq!(rig.card.viewport, first);
        assert!(!rig.card.can_zoom_out());
        rig.card.zoom_out();
        assert_eq!(rig.card.viewport, first, "nothing left is not an error");
    }

    #[test]
    fn undoing_and_redoing_a_zoom_keeps_zoom_outs_history_in_step() {
        let mut rig = armed();
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(250.0, 150.0));
        let before = rig.card.take_zoomed().expect("zoomed");
        let zoomed = rig.card.viewport;
        // Undo: the view the zoom left goes back, and there is nothing to zoom out of.
        let undone = rig
            .card
            .apply_view(before, ViewMove::Back)
            .expect("applies");
        assert_eq!(undone.viewport, zoomed);
        assert_eq!(rig.card.viewport, before.viewport);
        assert!(!rig.card.can_zoom_out());
        // Redo: the zoomed view is back, with the view it came from to return to.
        let redone = rig
            .card
            .apply_view(undone, ViewMove::Forward)
            .expect("applies");
        assert_eq!(redone.viewport, before.viewport);
        assert_eq!(rig.card.viewport, zoomed);
        assert!(rig.card.can_zoom_out());
        assert_eq!(rig.card.zoom_out().map(|left| left.viewport), Some(zoomed));
        assert_eq!(rig.card.viewport, before.viewport);
    }

    /// The bars the chart shows first, as (index, fractional lead): which bars are on screen.
    fn first_bar(rig: &Rig) -> (usize, f32) {
        let probe = rig.probe();
        (probe.start, probe.lead)
    }

    #[test]
    fn a_stored_view_comes_back_on_the_same_bars_after_new_bars_arrive() {
        let mut rig = armed();
        rig.card.viewport.horizontal.right_offset = 200.0;
        rig.frames(&[]);
        let shown = first_bar(&rig);
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(200.0, 100.0));
        assert!(rig.card.can_zoom_out());
        // Bars arrive in two bursts while the view is on old history, then Zoom out.
        for total in [410, 425] {
            rig.candles = series(total);
            rig.frames(&[]);
        }
        rig.card.zoom_out().expect("a view to go back to");
        rig.frames(&[]);
        let now = first_bar(&rig);
        assert_eq!(now.0, shown.0, "the same bars, not 25 newer");
        assert!((now.1 - shown.1).abs() < 1e-3);
    }

    #[test]
    fn a_view_that_showed_the_newest_bar_still_follows_it() {
        let mut rig = armed();
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(200.0, 100.0));
        rig.candles = series(430);
        rig.frames(&[]);
        rig.card.zoom_out().expect("a view to go back to");
        rig.frames(&[]);
        assert_eq!(
            rig.offset(),
            0.0,
            "newest bar kept where the margin puts it"
        );
        assert_eq!(rig.card.viewport.horizontal.visible, DEFAULT_VISIBLE);
    }

    #[test]
    fn redo_of_a_zoom_is_put_on_the_same_bars_after_new_bars_arrive() {
        let mut rig = armed();
        rig.card.viewport.horizontal.right_offset = 200.0;
        rig.frames(&[]);
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(200.0, 100.0));
        rig.frames(&[]);
        let zoomed_at = first_bar(&rig);
        let before = rig.card.take_zoomed().expect("zoomed");
        // Undo, then bars arrive, then redo.
        let undone = rig
            .card
            .apply_view(before, ViewMove::Back)
            .expect("applies");
        rig.candles = series(430);
        rig.frames(&[]);
        rig.card
            .apply_view(undone, ViewMove::Forward)
            .expect("applies");
        rig.frames(&[]);
        let now = first_bar(&rig);
        assert_eq!(now.0, zoomed_at.0);
        assert!((now.1 - zoomed_at.1).abs() < 1e-3);
    }

    #[test]
    fn a_view_of_another_series_is_never_put_back() {
        // Candles to a price-based type, and one price-based type to another.
        for (from_type, to_type) in [
            (ChartType::Candles, ChartType::Renko),
            (ChartType::Renko, ChartType::Kagi),
        ] {
            let mut rig = armed();
            rig.card.set_chart_type(from_type);
            rig.frames(&[]);
            rig.card.zoom_to_for_test(40, 30.0);
            let step = rig.card.take_zoomed().expect("zoomed");
            rig.card.set_chart_type(to_type);
            let viewport = rig.card.viewport;
            assert!(!rig.card.can_zoom_out(), "{from_type:?} to {to_type:?}");
            assert!(rig.card.zoom_out().is_none());
            assert!(rig.card.apply_view(step, ViewMove::Back).is_none());
            assert_eq!(rig.card.viewport, viewport, "nothing was restored");
        }
    }

    #[test]
    fn editing_a_construction_makes_earlier_views_stale_too() {
        use crate::model::chart::kind::{SizeMethod, SizeRule};
        let rule = |amount| SizeRule {
            method: SizeMethod::Traditional,
            amount,
            ..Default::default()
        };
        let mut rig = armed();
        rig.card.set_chart_type(ChartType::Renko);
        rig.card.chart_style_mut().renko.size = rule(1.0);
        rig.frames(&[]);
        rig.card.zoom_to_for_test(40, 30.0);
        let step = rig.card.take_zoomed().expect("zoomed");
        assert!(rig.card.can_zoom_out());
        // Same type, other brick size: other bricks.
        rig.card.chart_style_mut().renko.size = rule(5.0);
        rig.frames(&[]);
        assert!(!rig.card.can_zoom_out());
        assert!(rig.card.apply_view(step, ViewMove::Back).is_none());
        // Restyling that does not change the bricks leaves a new zoom alone.
        rig.card.zoom_to_for_test(30, 20.0);
        rig.frames(&[]);
        assert!(rig.card.can_zoom_out());
    }

    #[test]
    fn resetting_the_view_forgets_the_zooms() {
        let mut rig = armed();
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(250.0, 150.0));
        assert!(rig.card.can_zoom_out());
        rig.card.reset_view();
        assert!(!rig.card.can_zoom_out());
    }

    #[test]
    fn the_history_is_bounded() {
        let mut rig = armed();
        for _ in 0..12 {
            rig.card.set_zoom_armed(true);
            rig.card.viewport.horizontal.visible = 300;
            rig.card.viewport.vertical.manual = None;
            let from = rig.in_plot();
            rig.drag(from, Vec2::new(200.0, 120.0));
            rig.card.take_zoomed();
        }
        let mut steps = 0;
        while rig.card.can_zoom_out() {
            rig.card.zoom_out();
            steps += 1;
        }
        assert_eq!(steps, crate::model::chart::viewport::zoom::MAX_BACK);
    }

    #[test]
    fn a_zoom_on_a_replay_cut_series_never_goes_past_its_bars() {
        let mut rig = armed();
        rig.candles.truncate(150);
        rig.frames(&[]);
        let from = rig.in_plot();
        rig.drag(from, Vec2::new(300.0, 100.0));
        let h = rig.card.viewport.horizontal;
        let (low, high) = h.offset_limits(150);
        assert!(h.right_offset >= low && h.right_offset <= high);
        assert_eq!(rig.candles.len(), 150);
    }
}

/// The Zoom In rectangle while it is dragged, and the chart after the zoom, as pictures. Run by
/// hand with `DEGENVIEW_GALLERY_DIR`.
#[test]
#[ignore = "writes images for a person to look at"]
fn gallery_of_zoom_in() {
    use crate::ui::render_tests::{Screen, gallery_dir};
    use crate::ui::theme::{self, AppTheme};
    if gallery_dir().is_none() {
        return;
    }
    let candles = series(400);
    for (name, appearance) in [("dark", AppTheme::Dark), ("light", AppTheme::Light)] {
        let mut screen = Screen::new(SIZE);
        theme::apply(&screen.ctx, appearance);
        let mut card = ChartCard::default();
        card.set_timeframe(Timeframe::HOUR_1);
        card.set_zoom_armed(true);
        let frame = |screen: &mut Screen, card: &mut ChartCard, events: Vec<egui::Event>| {
            theme::sync(&screen.ctx);
            screen.run(events, |ui| {
                let drawings: Vec<Drawing> = Vec::new();
                let mut frame = DrawingFrame::new(&drawings, Tool::Cursor, None, 100);
                let mut replay = ReplayChartFrame {
                    selecting: false,
                    active: false,
                    picked_ms: None,
                    picked_range: None,
                };
                card.body(
                    ui,
                    "BTCUSDT",
                    &candles,
                    None,
                    None,
                    PriceScaleMode::Regular,
                    DataSource::Binance,
                    &IndicatorConfig::default(),
                    None,
                    1,
                    &mut frame,
                    &mut replay,
                );
            })
        };
        for _ in 0..3 {
            frame(&mut screen, &mut card, Vec::new());
        }
        let plot = card.probe.expect("drawn").plot;
        let (from, to) = (
            Pos2::new(plot.left() + 300.0, plot.top() + 60.0),
            Pos2::new(plot.left() + 470.0, plot.top() + 200.0),
        );
        let button = |at: Pos2, pressed| egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let output = frame(
            &mut screen,
            &mut card,
            vec![egui::Event::PointerMoved(from)],
        );
        screen.save(&format!("zoom-in-hover-{name}"), output);
        frame(&mut screen, &mut card, vec![button(from, true)]);
        let mut last = None;
        for step in 1..=6 {
            let at = from + (to - from) * (step as f32 / 6.0);
            last = Some(frame(
                &mut screen,
                &mut card,
                vec![egui::Event::PointerMoved(at)],
            ));
        }
        screen.save(&format!("zoom-in-drag-{name}"), last.expect("a frame"));
        frame(&mut screen, &mut card, vec![button(to, false)]);
        let mut last = None;
        for _ in 0..3 {
            last = Some(frame(&mut screen, &mut card, Vec::new()));
        }
        screen.save(&format!("zoom-in-done-{name}"), last.expect("a frame"));
    }
}

/// A right-click with a tool in hand puts it down; the menu is the next click's.
mod right_click {
    use super::*;
    use crate::model::chart::context::Target;

    /// The target of the menu a right-click at `at` asked for, over the frames it took, if any.
    fn answer(rig: &mut Rig, at: Pos2) -> Option<Target> {
        rig.menu = None;
        rig.frame(vec![egui::Event::PointerMoved(at)]);
        let mut menu = None;
        for pressed in [true, false] {
            rig.frame(vec![egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Secondary,
                pressed,
                modifiers: Modifiers::NONE,
            }]);
            menu = menu.or(rig.menu.take());
        }
        rig.frame(Vec::new());
        menu = menu.or(rig.menu.take());
        menu.map(|request| request.target)
    }

    #[test]
    fn the_cursor_opens_the_menu_on_the_first_right_click() {
        let mut rig = Rig::new();
        let at = rig.in_plot();
        assert_eq!(answer(&mut rig, at), Some(Target::Background));
        assert_eq!(rig.put_downs, 0);
    }

    #[test]
    fn a_drawing_tool_is_put_down_by_the_first_right_click_and_the_second_opens_the_menu() {
        for keep_drawing in [true, false] {
            let mut rig = Rig::new();
            rig.keep_drawing = keep_drawing;
            rig.tool = Tool::Rectangle;
            let at = rig.in_plot();
            assert_eq!(answer(&mut rig, at), None, "keep drawing {keep_drawing}");
            assert_eq!(rig.put_downs, 1);
            assert_eq!(rig.tool, Tool::Cursor);
            assert_eq!(answer(&mut rig, at), Some(Target::Background));
            assert_eq!(rig.put_downs, 1, "the second click puts nothing down");
        }
    }

    #[test]
    fn zoom_in_is_put_down_the_same_way() {
        let mut rig = Rig::new();
        rig.card.set_zoom_armed(true);
        let at = rig.in_plot();
        assert_eq!(answer(&mut rig, at), None);
        assert_eq!(rig.put_downs, 1);
        assert!(!rig.card.is_zoom_armed());
        assert_eq!(answer(&mut rig, at), Some(Target::Background));
    }

    #[test]
    fn the_axes_open_their_menu_at_once_and_keep_the_tool() {
        let mut rig = Rig::new();
        rig.tool = Tool::TrendLine;
        let axis = rig.on_price_axis();
        assert_eq!(answer(&mut rig, axis), Some(Target::PriceAxis));
        let time = rig.on_time_axis();
        assert_eq!(answer(&mut rig, time), Some(Target::TimeAxis));
        assert_eq!(rig.put_downs, 0);
        assert_eq!(rig.tool, Tool::TrendLine);
    }

    #[test]
    fn a_half_placed_drawing_is_abandoned_and_the_tool_put_down_by_one_click() {
        let mut rig = Rig::new();
        rig.tool = Tool::ThreeDrivesPattern;
        let plot = rig.in_plot();
        for step in 0..3 {
            let at = plot + Vec2::new(30.0 * step as f32, 20.0 * step as f32);
            rig.frame(vec![egui::Event::PointerMoved(at)]);
            rig.frame(vec![rig.button(at, true)]);
            rig.frame(vec![rig.button(at, false)]);
        }
        assert_eq!(answer(&mut rig, plot), None);
        assert_eq!(rig.tool, Tool::Cursor);
        assert_eq!(rig.commands, 0, "nothing was drawn");
        assert_eq!(answer(&mut rig, plot), Some(Target::Background));
    }

    const PANE_SCRIPT: &str = "//@version=6\nindicator(\"Pane\")\nplot(close)\n";

    /// A chart with one script pane, and a point inside that pane.
    fn with_pane() -> (Rig, Pos2) {
        let mut rig = Rig::new();
        let id = rig.card.add_pine_instance(None, "Pane", PANE_SCRIPT);
        wait_for_script(&mut rig, id);
        rig.frames(&[]);
        assert_eq!(rig.card.pane_count(), 1, "the script has a pane of its own");
        // The panes sit below the time axis. Away from the middle, where the navigation buttons
        // stand at the lowest pane's foot.
        let pane = Pos2::new(rig.rect.center().x + 200.0, rig.rect.bottom() - 20.0);
        (rig, pane)
    }

    fn click_plot(rig: &mut Rig, at: Pos2) {
        rig.frame(vec![egui::Event::PointerMoved(at)]);
        rig.frame(vec![rig.button(at, true)]);
        rig.frame(vec![rig.button(at, false)]);
    }

    #[test]
    fn an_open_shape_is_finished_by_the_right_click_that_puts_its_tool_down_on_the_plot_or_a_pane()
    {
        for tool in [Tool::Polyline, Tool::Path] {
            for keep_drawing in [true, false] {
                for in_pane in [false, true] {
                    let (mut rig, pane) = with_pane();
                    rig.keep_drawing = keep_drawing;
                    rig.tool = tool;
                    let plot = rig.in_plot();
                    click_plot(&mut rig, plot);
                    click_plot(&mut rig, plot + Vec2::new(80.0, 30.0));
                    assert_eq!(rig.commands, 0, "still being drawn");
                    let at = if in_pane { pane } else { plot };
                    let case = format!("{tool:?}, keep drawing {keep_drawing}, pane {in_pane}");
                    assert_eq!(answer(&mut rig, at), None, "{case}");
                    assert_eq!(rig.put_downs, 1, "{case}");
                    assert_eq!(rig.tool, Tool::Cursor, "{case}");
                    assert_eq!(rig.commands, 1, "the shape was committed: {case}");
                    let next = answer(&mut rig, at);
                    if in_pane {
                        assert!(matches!(next, Some(Target::Pane { .. })), "{case}");
                    } else {
                        assert_eq!(next, Some(Target::Background), "{case}");
                    }
                }
            }
        }
    }

    /// How far the pane's resolved range is stretched from the range its script fits (`1.0` is
    /// its natural scale). Measured from our `PaneViewport`, the one state the axis writes.
    fn pane_zoom(rig: &Rig) -> f64 {
        let id = rig.card.pine_instances()[0].id;
        let auto = *rig.card.pane_auto_ranges.get(&id).expect("fitted on draw");
        let shown = rig.card.pane_viewport(id).resolve(auto);
        pane_span(auto) / pane_span(shown)
    }

    #[test]
    fn dragging_a_pane_axis_stretches_that_pane_alone() {
        let (mut rig, pane) = with_pane();
        let axis = Pos2::new(rig.rect.right() - 20.0, pane.y);
        let (price, offset) = (rig.card.viewport.vertical, rig.offset());

        rig.frame(vec![egui::Event::PointerMoved(axis)]);
        rig.frame(Vec::new());
        assert_eq!(rig.cursor, egui::CursorIcon::ResizeVertical);
        rig.drag(axis, Vec2::new(30.0, -60.0));
        let taller = pane_zoom(&rig);
        assert!(taller > 1.0, "up makes the values taller: {taller}");
        assert_eq!(
            rig.card.pine_instances()[0].pane.zoom,
            None,
            "the legacy zoom field is not written beside the placed range"
        );
        assert_eq!(rig.card.viewport.vertical, price, "the price scale stays");
        assert_eq!(rig.offset(), offset, "no sideways pan");

        rig.drag(axis, Vec2::new(0.0, 60.0));
        assert!((pane_zoom(&rig) - 1.0).abs() < 1e-6, "and back down");

        rig.press(axis);
        rig.drag_to(axis, axis - Vec2::new(0.0, 40.0));
        rig.frame(vec![egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        }]);
        rig.release(axis - Vec2::new(0.0, 40.0));
        assert!((pane_zoom(&rig) - 1.0).abs() < 1e-6, "Escape puts it back");
    }

    #[test]
    fn a_pane_axis_takes_the_wheel_and_double_click_and_reset_put_it_back() {
        let (mut rig, pane) = with_pane();
        let id = rig.card.pine_instances()[0].id;
        let axis = Pos2::new(rig.rect.right() - 20.0, pane.y);
        let visible = rig.card.viewport.horizontal.visible;

        rig.frame(vec![egui::Event::PointerMoved(axis)]);
        rig.wheel(Vec2::new(0.0, 100.0), Modifiers::NONE);
        assert!(pane_zoom(&rig) > 1.0);
        assert_eq!(
            rig.card.pine_instances()[0].pane.zoom,
            None,
            "the placed range is the only zoom state written"
        );
        assert_eq!(rig.card.viewport.horizontal.visible, visible);
        assert!(rig.card.viewport.vertical.is_default());

        let wheeled = pane_zoom(&rig);
        rig.frame(vec![egui::Event::Zoom(1.25)]);
        assert!(pane_zoom(&rig) > wheeled, "spreading the fingers too");
        assert_eq!(rig.card.viewport.horizontal.visible, visible);

        // Past the time of one double click, so the next two are a pair of their own.
        rig.time += 1.0;
        for _ in 0..2 {
            rig.frame(vec![rig.button(axis, true)]);
            rig.frame(vec![rig.button(axis, false)]);
        }
        assert!(rig.card.pane_viewport(id).is_auto(), "double click: Auto");
        assert_eq!(rig.card.pine_instances()[0].pane.zoom, None);

        rig.drag(axis, Vec2::new(0.0, -60.0));
        assert!(!rig.card.pane_viewport(id).is_auto());
        rig.card.reset_view();
        assert!(rig.card.pane_viewport(id).is_auto(), "reset: Auto");
        assert_eq!(rig.card.pine_instances()[0].pane.zoom, None);
    }

    #[test]
    fn a_pane_right_click_abandons_a_half_placed_drawing_as_the_plot_does() {
        let (mut rig, pane) = with_pane();
        rig.tool = Tool::ThreeDrivesPattern;
        let plot = rig.in_plot();
        for step in 0..3 {
            click_plot(
                &mut rig,
                plot + Vec2::new(30.0 * step as f32, 20.0 * step as f32),
            );
        }
        assert_eq!(answer(&mut rig, pane), None);
        assert_eq!(rig.tool, Tool::Cursor);
        assert_eq!(rig.commands, 0, "nothing was drawn");
    }
}

// MARK: Script pane value scales

fn pane_span(manual: PriceRange) -> f64 {
    manual.maximum - manual.minimum
}

#[test]
fn a_pane_value_axis_is_classified_before_the_pane_body() {
    use super::navigation::{PaneAxisRegion, PaneRegion, Region, Regions};
    let plot = Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(440.0, 300.0));
    let pane = Rect::from_min_max(Pos2::new(0.0, 320.0), Pos2::new(500.0, 420.0));
    let axis = PaneAxisRegion {
        plot: Rect::from_min_max(Pos2::new(0.0, 326.0), Pos2::new(440.0, 414.0)),
        shown: PriceRange::new(1.0, 2.0),
    };
    let regions = |axis| Regions {
        plot,
        main: Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(500.0, 320.0)),
        chart: Rect::from_min_max(Pos2::new(0.0, 0.0), Pos2::new(500.0, 420.0)),
        panes: vec![PaneRegion {
            id: 7,
            rect: pane,
            axis,
        }],
    };
    let live = regions(Some(axis));
    assert_eq!(live.of(Pos2::new(100.0, 370.0)), Region::Pane);
    assert_eq!(live.of(Pos2::new(460.0, 370.0)), Region::PaneAxis(7));
    // A folded or empty pane has no axis: its right column is the pane body.
    let silent = regions(None);
    assert_eq!(silent.of(Pos2::new(460.0, 370.0)), Region::Pane);
}

#[test]
fn dragging_a_pane_value_axis_stretches_only_that_pane() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    let auto = *rig.card.pane_auto_ranges.get(&id).expect("fitted on draw");
    let viewport = rig.card.viewport;
    let at = rig.pane_axis(0);
    assert_eq!(
        rig.cursor_at(at),
        egui::CursorIcon::ResizeVertical,
        "the pane's axis shows the resize pointer"
    );
    rig.drag(at, Vec2::new(90.0, -60.0));
    assert!(!rig.card.pane_fits_screen(id), "the drag turns Auto off");
    let manual = rig.card.pane_viewport(id).manual.expect("a placed range");
    assert!(pane_span(manual) < pane_span(auto), "dragging up zooms in");
    assert!(
        ((manual.minimum + manual.maximum) / 2.0 - (auto.minimum + auto.maximum) / 2.0).abs()
            < 1e-6,
        "the range stays about its centre"
    );
    assert_eq!(
        rig.card.viewport, viewport,
        "the main price and the time are untouched"
    );
    assert_eq!(rig.offset(), 0.0, "the axis never pans sideways");

    // Once placed, a later stretch scales the manual range, measured from the drag.
    let before = rig.card.pane_viewport(id);
    rig.drag(rig.pane_axis(0), Vec2::new(0.0, 60.0));
    let after = rig.card.pane_viewport(id).manual.expect("still placed");
    assert!(
        pane_span(after) > pane_span(before.manual.expect("placed")),
        "dragging down zooms out"
    );
    assert_eq!(rig.card.viewport, viewport);
}

impl Rig {
    fn cursor_at(&mut self, at: Pos2) -> egui::CursorIcon {
        self.frames(&[egui::Event::PointerMoved(at)]);
        self.cursor
    }
}

#[test]
fn wheel_and_pinch_over_a_pane_value_axis_stretch_its_range_only() {
    for (name, gesture) in [
        ("wheel", wheel_in as Gesture),
        ("ctrl wheel", command_wheel),
        ("pinch", pinch),
    ] {
        let mut rig = Rig::new();
        let id = rig.with_pane();
        let auto = *rig.card.pane_auto_ranges.get(&id).expect("fitted");
        let viewport = rig.card.viewport;
        let at = rig.pane_axis(0);
        rig.frames(&[egui::Event::PointerMoved(at)]);
        gesture(&mut rig);
        assert!(!rig.card.pane_fits_screen(id), "{name} turns Auto off");
        let manual = rig.card.pane_viewport(id).manual.expect("held range");
        assert!(
            pane_span(manual) < pane_span(auto),
            "{name} makes the pane taller: {auto:?} {manual:?}"
        );
        assert_eq!(
            rig.card.viewport, viewport,
            "{name} leaves the main price and the time alone"
        );
    }

    let mut rig = Rig::new();
    let id = rig.with_pane();
    let auto = *rig.card.pane_auto_ranges.get(&id).expect("fitted");
    let at = rig.pane_axis(0);
    rig.frames(&[egui::Event::PointerMoved(at)]);
    wheel_out(&mut rig);
    let manual = rig.card.pane_viewport(id).manual.expect("held range");
    assert!(
        pane_span(manual) > pane_span(auto),
        "wheeling out shrinks the pane values"
    );
}

#[test]
fn double_clicking_a_pane_value_axis_returns_that_pane_to_auto() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    let at = rig.pane_axis(0);
    rig.drag(at, Vec2::new(0.0, -60.0));
    assert!(!rig.card.pane_fits_screen(id));
    rig.card.viewport.vertical.manual = Some(PriceRange::new(10.0, 20.0));
    rig.card.viewport.horizontal.right_offset = 9.0;
    let viewport = rig.card.viewport;
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    for _ in 0..2 {
        rig.frame(vec![rig.button(at, true)]);
        rig.frame(vec![rig.button(at, false)]);
    }
    assert!(rig.card.pane_fits_screen(id), "the pane is back to Auto");
    assert!(rig.card.pane_viewport(id).is_auto());
    assert_eq!(
        rig.card.viewport, viewport,
        "the main scale and time stay as they were"
    );
}

#[test]
fn escape_during_a_pane_axis_drag_puts_the_pane_back() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    let before = rig.card.pane_viewport(id);
    let at = rig.pane_axis(0);
    rig.press(at);
    rig.drag_to(at, at + Vec2::new(0.0, -60.0));
    assert!(!rig.card.pane_fits_screen(id));
    rig.frame(vec![egui::Event::Key {
        key: egui::Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]);
    assert_eq!(rig.card.pane_viewport(id), before);
    assert!(rig.card.pane_fits_screen(id));
    rig.drag_to(at + Vec2::new(0.0, -60.0), at + Vec2::new(0.0, -120.0));
    assert_eq!(rig.card.pane_viewport(id), before);
    rig.release(at + Vec2::new(0.0, -120.0));
}

#[test]
fn the_body_of_a_pane_still_pans_time_and_wheel_zooms_time_only() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    let viewport = rig.card.viewport;
    let body = rig.pane_body(0);
    rig.drag(body, Vec2::new(120.0, 60.0));
    assert!(rig.offset() > 0.0, "dragging right reveals older bars");
    assert_eq!(
        rig.card.viewport.vertical, viewport.vertical,
        "the vertical part of a pane body drag changes no scale"
    );
    assert!(rig.card.pane_fits_screen(id), "the pane stays on Auto");

    let visible = rig.card.viewport.horizontal.visible;
    rig.frames(&[egui::Event::PointerMoved(body)]);
    wheel_in(&mut rig);
    assert_ne!(rig.card.viewport.horizontal.visible, visible);
    assert_eq!(rig.card.viewport.vertical, viewport.vertical);
    assert!(rig.card.pane_fits_screen(id));
}

#[test]
fn a_folded_pane_keeps_no_axis_gesture() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    rig.card
        .apply_pane_action(id, crate::ui::chart::buttons::PaneAction::ToggleCollapse);
    rig.frames(&[]);
    assert!(
        !rig.card.pane_auto_ranges.contains_key(&id),
        "a folded pane keeps no stale auto range"
    );
    let probe = rig.probe();
    let pane = rig.pane_rects()[0];
    let at = Pos2::new(
        probe.plot.right() + (pane.right() - probe.plot.right()) / 2.0,
        pane.center().y,
    );
    assert_ne!(rig.cursor_at(at), egui::CursorIcon::ResizeVertical);
    rig.drag(at, Vec2::new(0.0, -50.0));
    assert!(rig.card.pane_fits_screen(id));
    assert_eq!(rig.card.viewport, ChartViewport::default());
    // The pane menu's Auto cannot pin a stale range of a folded pane.
    rig.card.toggle_pane_autoscale(id);
    assert!(rig.card.pane_fits_screen(id));
    assert!(rig.card.pane_viewport(id).is_auto());
}

#[test]
fn an_empty_pane_without_values_ignores_the_axis_and_never_pins_a_placeholder() {
    let mut rig = Rig::new();
    let id = rig.card.add_pine_instance(None, "Empty", EMPTY_PANE_SCRIPT);
    wait_for_script(&mut rig, id);
    rig.frames(&[]);
    assert_eq!(rig.card.pane_count(), 1, "the script still has its pane");
    assert!(
        !rig.card.pane_auto_ranges.contains_key(&id),
        "a pane with no values has no auto range"
    );
    let probe = rig.probe();
    let pane = rig.pane_rects()[0];
    let at = Pos2::new(
        probe.plot.right() + (pane.right() - probe.plot.right()) / 2.0,
        pane.center().y,
    );
    assert_ne!(rig.cursor_at(at), egui::CursorIcon::ResizeVertical);
    rig.drag(at, Vec2::new(0.0, -50.0));
    assert!(rig.card.pane_fits_screen(id));
    assert!(rig.card.pane_viewport(id).is_auto());
    assert_eq!(rig.card.viewport, ChartViewport::default());
    rig.card.toggle_pane_autoscale(id);
    assert!(rig.card.pane_fits_screen(id), "Auto does not pin (0, 1)");
    assert!(rig.card.pane_viewport(id).is_auto());
    assert!(rig.card.saved_viewport().pane_ranges.is_empty());
}

#[test]
fn scaling_or_resetting_one_pane_touches_no_neighbour() {
    let mut rig = Rig::new();
    let (first, second) = rig.with_two_panes();
    let first_auto = *rig.card.pane_auto_ranges.get(&first).expect("first scale");
    let second_auto = *rig
        .card
        .pane_auto_ranges
        .get(&second)
        .expect("second scale");
    assert_ne!(
        first_auto, second_auto,
        "different scripts, different scales"
    );
    let viewport = rig.card.viewport;

    // Stretch the lower pane only.
    rig.drag(rig.pane_axis(1), Vec2::new(0.0, -50.0));
    assert!(
        rig.card.pane_viewport(first).is_auto(),
        "neighbour untouched"
    );
    assert!(!rig.card.pane_fits_screen(second));
    let second_manual = rig.card.pane_viewport(second).manual.expect("placed");
    assert!(pane_span(second_manual) < pane_span(second_auto));
    assert_eq!(rig.card.pane_auto_ranges.get(&first), Some(&first_auto));
    assert_eq!(rig.card.viewport, viewport);

    // Stretch the upper pane; the lower one keeps its placed range.
    rig.drag(rig.pane_axis(0), Vec2::new(0.0, -50.0));
    assert!(!rig.card.pane_fits_screen(first));
    let first_manual = rig.card.pane_viewport(first).manual.expect("placed");
    assert!(pane_span(first_manual) < pane_span(first_auto));
    assert_eq!(
        rig.card.pane_viewport(second).manual,
        Some(second_manual),
        "the lower pane holds its range"
    );
    assert_eq!(rig.card.viewport, viewport);

    // Double-click the lower pane's axis: only it goes back to Auto.
    let at = rig.pane_axis(1);
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    for _ in 0..2 {
        rig.frame(vec![rig.button(at, true)]);
        rig.frame(vec![rig.button(at, false)]);
    }
    assert!(rig.card.pane_fits_screen(second));
    assert!(rig.card.pane_viewport(second).is_auto());
    assert_eq!(
        rig.card.pane_viewport(first).manual,
        Some(first_manual),
        "the upper pane stays placed"
    );
    assert_eq!(rig.card.viewport, viewport);
}

#[test]
fn a_maximized_pane_keeps_its_axis_working_without_breaking_the_layout() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    rig.card
        .apply_pane_action(id, crate::ui::chart::buttons::PaneAction::ToggleMaximize);
    rig.frames(&[]);
    assert_eq!(rig.card.maximized_pane, Some(id));
    let auto = *rig
        .card
        .pane_auto_ranges
        .get(&id)
        .expect("the maximized pane has its scale");
    let viewport = rig.card.viewport;
    let at = rig.pane_axis(0);
    rig.drag(at, Vec2::new(0.0, -50.0));
    assert!(!rig.card.pane_fits_screen(id));
    let manual = rig.card.pane_viewport(id).manual.expect("placed");
    assert!(pane_span(manual) < pane_span(auto));
    assert_eq!(rig.card.maximized_pane, Some(id));
    assert_eq!(rig.card.pane_count(), 1);
    assert_eq!(rig.card.viewport, viewport);

    let at = rig.pane_axis(0);
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    for _ in 0..2 {
        rig.frame(vec![rig.button(at, true)]);
        rig.frame(vec![rig.button(at, false)]);
    }
    assert!(rig.card.pane_fits_screen(id));
    assert_eq!(rig.card.maximized_pane, Some(id));
    assert_eq!(rig.card.viewport, viewport);
}

#[test]
fn a_pane_value_axis_keeps_working_with_a_tool_or_a_half_placed_drawing() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    rig.tool = Tool::TrendLine;
    rig.frames(&[]);
    let at = rig.pane_axis(0);
    rig.drag(at, Vec2::new(0.0, -50.0));
    assert!(!rig.card.pane_fits_screen(id), "armed: the pane axis moves");
    assert_eq!(rig.commands, 0, "no drawing on the axis");
    assert_eq!(rig.put_downs, 0, "the tool stays armed");

    let mut rig = Rig::new();
    let id = rig.with_pane();
    rig.tool = Tool::ThreeDrivesPattern;
    let plot = rig.in_plot();
    for step in 0..3 {
        let point = plot + Vec2::new(30.0 * step as f32, 20.0 * step as f32);
        rig.frame(vec![egui::Event::PointerMoved(point)]);
        rig.frame(vec![rig.button(point, true)]);
        rig.frame(vec![rig.button(point, false)]);
    }
    rig.frames(&[]);
    let at = rig.pane_axis(0);
    rig.drag(at, Vec2::new(0.0, -50.0));
    assert!(
        !rig.card.pane_fits_screen(id),
        "a half placed drawing leaves the pane axis to drag"
    );
    assert_eq!(rig.commands, 0);
}

#[test]
fn a_pane_auto_toggle_pins_the_range_shown_and_a_second_one_fits_the_data_again() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    let shown = *rig.card.pane_auto_ranges.get(&id).expect("fitted");
    assert!(rig.card.pane_fits_screen(id));
    rig.card.toggle_pane_autoscale(id);
    assert!(!rig.card.pane_fits_screen(id));
    assert_eq!(rig.card.pane_viewport(id).manual, Some(shown));
    rig.card.toggle_pane_autoscale(id);
    assert!(rig.card.pane_fits_screen(id));
    assert!(rig.card.pane_viewport(id).is_auto());
}

#[test]
fn a_saved_chart_keeps_its_script_pane_scales_and_removing_the_script_drops_them() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    rig.drag(rig.pane_axis(0), Vec2::new(0.0, -60.0));
    let placed = rig.card.pane_viewport(id);
    let saved = rig.card.saved_viewport();
    assert_eq!(saved.pane_ranges.get(&id), placed.manual.as_ref());

    let mut reopened = ChartCard::default();
    reopened.set_pine_instances(rig.card.pine_instances().to_vec());
    reopened.restore_viewport(saved.clone());
    assert_eq!(reopened.pane_viewport(id), placed);
    assert!(!reopened.pane_fits_screen(id));

    reopened.remove_pine_instance(id);
    assert!(reopened.pane_viewport(id).is_auto());
    assert!(reopened.pane_fits_screen(id));
}

#[test]
fn pane_scales_keep_on_timeframe_and_clear_on_reset() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    rig.drag(rig.pane_axis(0), Vec2::new(0.0, -60.0));
    let placed = rig.card.pane_viewport(id);

    // Another timeframe of the same market keeps the placed range.
    rig.card.reset_view_for_timeframe();
    assert_eq!(rig.card.pane_viewport(id), placed);

    // Reset clears it for good.
    rig.card.reset_view();
    assert!(rig.card.pane_viewport(id).is_auto());
    assert!(rig.card.pane_fits_screen(id));
    assert!(rig.card.saved_viewport().pane_ranges.is_empty());
}

/// Candles of a different market: prices far from the old ones, so an old range or a `(0, 1)`
/// placeholder cannot pass for the new market's range.
fn another_market(count: usize) -> Vec<Kline> {
    (0..count)
        .map(|index| {
            let close = 2_000.0 + index as f64 * 5.0 + (index as f64 * 0.3).sin() * 20.0;
            Kline {
                open_time: index as i64 * HOUR,
                close_time: (index as i64 + 1) * HOUR - 1,
                open: close - 2.0,
                high: close + 3.0,
                low: close - 4.0,
                close,
                volume: 100.0 + index as f64,
            }
        })
        .collect()
}

/// The pane's own fitted range of a plain `plot(close)` script over `candles`, computed from
/// their closes alone: the 0.5% inset of `PANE_VALUE_PADDING`, with no markers or labels to
/// widen it. Independent of the card's range bookkeeping.
fn expected_close_pane_range(candles: &[Kline]) -> (PriceRange, f64, f64) {
    let (low, high) = candles
        .iter()
        .map(|bar| bar.close)
        .fold((f64::INFINITY, f64::NEG_INFINITY), |(low, high), close| {
            (low.min(close), high.max(close))
        });
    let inset = (high - low) * 0.005;
    (PriceRange::new(low - inset, high + inset), low, high)
}

#[test]
fn a_real_market_change_waits_for_the_new_scripts_range_and_pins_it() {
    use super::canvas_tests::{Harness, series as canvas_series};
    let mut h = Harness::new(crate::model::ChartCanvas::default());
    h.card.set_timeframe(Timeframe::HOUR_1);
    h.candles = canvas_series(120);
    let (old_expected, old_low, old_high) = expected_close_pane_range(&h.candles);
    let id = h.card.add_pine_instance(None, "Pane", PANE_PLOT_SCRIPT);
    wait_until("the pane did not draw on the old market", || {
        h.frame();
        h.card.pane_auto_ranges.contains_key(&id)
    });
    h.frame();
    let old_auto = *h
        .card
        .pane_auto_ranges
        .get(&id)
        .expect("the old market's fitted range");
    assert!(
        (old_auto.minimum - old_expected.minimum).abs() < 1e-6 * old_high,
        "old market range {old_auto:?} vs {old_expected:?}"
    );
    assert!(
        old_auto.minimum < old_low && old_auto.maximum > old_high,
        "the old range frames the old closes"
    );
    // The user placed the pane's range on the old market (Auto off).
    h.card.set_pane_viewport(
        id,
        PaneViewport {
            manual: Some(old_auto),
        },
    );
    assert!(!h.card.pane_fits_screen(id));

    // A real market change: another source, symbol and set of candles.
    h.card.reset_view_for_market();
    h.source = DataSource::Alpaca;
    h.symbol = "AAPL";
    h.candles = another_market(120);
    let (new_expected, new_low, new_high) = expected_close_pane_range(&h.candles);
    assert!(new_low > old_high * 5.0, "the new market is far away");
    assert!(
        h.card.pane_viewport(id).is_auto(),
        "the old range is dropped"
    );
    assert_eq!(h.card.saved_viewport().pane_ranges.get(&id), None);
    assert!(h.card.saved_viewport().pane_pins.contains(&id));
    assert!(!h.card.pane_fits_screen(id), "Auto stays off meanwhile");

    // The first frame of the new market has no output for its script yet (an empty
    // placeholder): the pin must wait instead of holding a `(0, 1)` range.
    h.frame();
    assert!(
        h.card.pane_viewport(id).is_auto(),
        "the empty placeholder is not pinned as 0..1"
    );
    assert!(
        h.card.saved_viewport().pane_pins.contains(&id),
        "the pane still waits for the new market's script output"
    );
    assert!(
        !h.card.pane_auto_ranges.contains_key(&id),
        "a placeholder leaves no stale auto range"
    );
    assert_eq!(h.card.saved_viewport().pane_ranges.get(&id), None);

    wait_until("the new market's pane range was not pinned", || {
        h.frame();
        !h.card.saved_viewport().pane_pins.contains(&id)
            && h.card.pane_auto_ranges.contains_key(&id)
    });
    h.frame();
    let pinned = h
        .card
        .pane_viewport(id)
        .manual
        .expect("the new market's first real output pins the pane");
    assert!(
        (pinned.minimum - new_expected.minimum).abs() < 1e-6 * new_high,
        "pinned minimum {pinned:?} vs independent {new_expected:?}"
    );
    assert!(
        (pinned.maximum - new_expected.maximum).abs() < 1e-6 * new_high,
        "pinned maximum {pinned:?} vs independent {new_expected:?}"
    );
    assert!(
        pinned.minimum <= new_low && pinned.maximum >= new_high,
        "the pinned range frames the new market's closes {new_low}..{new_high}: {pinned:?}"
    );
    assert!(
        pinned.minimum > old_high * 5.0,
        "the new range is the new market's, not the old one {old_auto:?}"
    );
    assert_ne!(pinned, old_auto);
    assert_ne!(pinned, PriceRange::new(0.0, 1.0));
    assert_eq!(h.card.saved_viewport().pane_ranges.get(&id), Some(&pinned));
    assert!(!h.card.pane_fits_screen(id), "Auto stays off after the pin");
}

#[test]
fn the_pane_divider_above_the_axis_still_wins_the_pointer() {
    let mut rig = Rig::new();
    let id = rig.with_pane();
    let probe = rig.probe();
    let pane = rig.pane_rects()[0];
    let divider = Pos2::new(
        probe.plot.right() + (pane.right() - probe.plot.right()) / 2.0,
        pane.top(),
    );
    let rect_before = pane;
    rig.drag(divider, Vec2::new(0.0, -40.0));
    let share = rig
        .card
        .instances
        .iter()
        .find(|instance| instance.id == id)
        .and_then(|instance| instance.pane.share);
    assert!(share.is_some(), "the divider resized the pane");
    assert_ne!(rig.pane_rects()[0], rect_before, "the pane's height moved");
    assert!(rig.card.pane_fits_screen(id), "not the pane's value axis");
}

// MARK: Uneven slots (Volume Candles)

#[test]
fn a_real_drag_over_volume_sized_slots_reaches_the_oldest_bar_and_comes_back() {
    let mut rig = Rig::new();
    // The oldest 200 trade a hundred times what the newest 200 do: far wider slots.
    for (index, bar) in rig.candles.iter_mut().enumerate() {
        bar.volume = if index < 200 { 1000.0 } else { 10.0 };
    }
    rig.card.set_chart_type(ChartType::VolumeCandles);
    rig.card.set_market_volume(true);
    rig.frames(&[]);

    let from = rig.in_plot();
    for _ in 0..40 {
        rig.drag(from - Vec2::new(250.0, 0.0), Vec2::new(500.0, 0.0));
    }
    rig.frames(&[]);
    let oldest = rig.offset();
    assert_eq!(rig.probe().start, 0, "the first bar is on screen");
    assert!(oldest > 300.0, "{oldest}");

    for _ in 0..80 {
        rig.drag(from + Vec2::new(250.0, 0.0), Vec2::new(-500.0, 0.0));
    }
    rig.frames(&[]);
    assert!(rig.offset() < 0.0, "on into empty space: {}", rig.offset());
}

// MARK: Drawings in script panes

/// A click through real pointer events at `at`.
fn click_at(rig: &mut Rig, at: Pos2) {
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    rig.frame(vec![rig.button(at, true)]);
    rig.frame(vec![rig.button(at, false)]);
}

/// A right-click through real pointer events at `at`.
fn right_click_at(rig: &mut Rig, at: Pos2) {
    rig.frame(vec![egui::Event::PointerMoved(at)]);
    for pressed in [true, false] {
        rig.frame(vec![egui::Event::PointerButton {
            pos: at,
            button: egui::PointerButton::Secondary,
            pressed,
            modifiers: Modifiers::NONE,
        }]);
    }
}

/// The part of pane `index` its script and drawings are painted in.
fn pane_plot(rig: &Rig, index: usize) -> Rect {
    super::scripts::pane_plot(rig.probe().plot, rig.pane_rects()[index])
}

/// Where `value` sits in pane `id` of `index`, using the pane's resolved (manual, else auto)
/// value range.
fn pane_point(rig: &Rig, id: u64, index: usize, bar: usize, value: f64) -> Pos2 {
    let plot = pane_plot(rig, index);
    let auto = *rig
        .card
        .pane_auto_ranges
        .get(&id)
        .expect("the pane's auto range");
    let range = rig.card.pane_viewport(id).resolve(auto);
    let scale = PriceScale::linear(range.minimum, range.maximum, plot.top(), plot.height());
    let probe = rig.probe();
    let x =
        probe.plot.left() + probe.slot_width * (bar as f32 - probe.start as f32 + 0.5 + probe.lead);
    Pos2::new(x, scale.y(value))
}

/// A trend line on pane `id` between two visible bars, at values inside its auto range.
fn pane_line(rig: &Rig, id: u64, index: usize, drawing_id: u64) -> (Drawing, Pos2, Pos2) {
    let auto = *rig
        .card
        .pane_auto_ranges
        .get(&id)
        .expect("the pane's auto range");
    let mid = (auto.minimum + auto.maximum) / 2.0;
    let step = (auto.maximum - auto.minimum) * 0.15;
    let visible = rig.card.viewport.horizontal.visible;
    let (first, second) = (
        rig.probe().start + visible / 4,
        rig.probe().start + visible / 2,
    );
    let a = Anchor {
        time_ms: rig.candles[first].open_time,
        price: mid - step,
    };
    let b = Anchor {
        time_ms: rig.candles[second].open_time,
        price: mid + step,
    };
    let mut drawing = Drawing::build(
        Tool::TrendLine,
        drawing_id,
        &[a, b],
        Tool::TrendLine.default_style(),
    )
    .expect("a trend line");
    drawing.set_pane(Some(id));
    let from = pane_point(rig, id, index, first, a.price);
    let to = pane_point(rig, id, index, second, b.price);
    (drawing, from, to)
}

/// The shapes painted per clip rectangle, as the drawing layer clips to its surface's plot.
fn shapes_per_clip(shapes: &[egui::epaint::ClippedShape]) -> Vec<(Rect, usize)> {
    let mut counts: Vec<(Rect, usize)> = Vec::new();
    for shape in shapes {
        match counts.iter_mut().find(|(rect, _)| *rect == shape.clip_rect) {
            Some((_, count)) => *count += 1,
            None => counts.push((shape.clip_rect, 1)),
        }
    }
    counts
}

fn gained_clips(
    without: &[egui::epaint::ClippedShape],
    with: &[egui::epaint::ClippedShape],
) -> Vec<Rect> {
    let before = shapes_per_clip(without);
    shapes_per_clip(with)
        .into_iter()
        .filter(|(rect, count)| {
            before
                .iter()
                .find(|(other, _)| other == rect)
                .is_none_or(|(_, was)| count > was)
        })
        .map(|(rect, _)| rect)
        .collect()
}

#[test]
fn a_trend_line_level_and_ray_are_drawn_in_a_script_pane_on_its_own_values() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane 2", PANE_PLOT_SCRIPT_2);
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let auto = *rig.card.pane_auto_ranges.get(&id).expect("pane range");
    let p1 = Pos2::new(plot.left() + plot.width() * 0.35, plot.center().y - 10.0);
    let p2 = Pos2::new(plot.left() + plot.width() * 0.65, plot.center().y + 12.0);

    rig.tool = Tool::TrendLine;
    rig.frames(&[]);
    rig.added.clear();
    click_at(&mut rig, p1);
    click_at(&mut rig, p2);
    assert_eq!(rig.added.len(), 1, "the trend line was committed");
    let line = &rig.added[0];
    assert_eq!(line.tool(), Some(Tool::TrendLine));
    assert_eq!(line.pane(), Some(id), "pinned to the pane it was drawn in");
    for anchor in line.anchors() {
        assert!(
            anchor.price >= auto.minimum - auto.maximum.abs() * 0.01
                && anchor.price <= auto.maximum + auto.maximum.abs() * 0.01,
            "the anchor stores the pane value, not the main price: {anchor:?} in {auto:?}"
        );
    }

    for tool in [Tool::HorizontalLine, Tool::Ray] {
        rig.tool = tool;
        rig.frames(&[]);
        rig.added.clear();
        click_at(&mut rig, p1);
        if tool != Tool::HorizontalLine {
            click_at(&mut rig, p2);
        }
        assert_eq!(rig.added.len(), 1, "{tool:?} was committed");
        assert_eq!(rig.added[0].pane(), Some(id), "{tool:?}");
    }
}

#[test]
fn dragging_a_tool_in_a_pane_draws_there_and_does_not_pan_the_chart() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let from = Pos2::new(plot.left() + plot.width() * 0.3, plot.center().y - 15.0);
    let to = Pos2::new(plot.left() + plot.width() * 0.6, plot.center().y + 18.0);
    rig.tool = Tool::TrendLine;
    rig.frames(&[]);
    rig.added.clear();
    let offset = rig.offset();
    let viewport = rig.card.viewport;
    rig.press(from);
    rig.drag_to(from, to);
    rig.release(to);
    assert_eq!(rig.added.len(), 1, "the drag placed a trend line");
    assert_eq!(rig.added[0].pane(), Some(id));
    assert_eq!(rig.added[0].anchors().len(), 2);
    assert_eq!(rig.offset(), offset, "drawing claimed the pane drag");
    assert_eq!(rig.card.viewport, viewport);
}

#[test]
fn a_pane_drawing_is_selected_moved_reshaped_and_erased_on_its_pane_only() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let (drawing, from, to) = pane_line(&rig, id, 0, 77);
    rig.drawings = vec![drawing.clone()];
    rig.frames(&[]);

    // A click on its body selects it.
    let body = from.lerp(to, 0.5);
    click_at(&mut rig, body);
    assert_eq!(rig.selected, vec![77], "selected by clicking the pane line");

    // Dragging its body moves it and keeps the pane; the pane does not pan.
    rig.replaced.clear();
    let offset = rig.offset();
    let viewport = rig.card.viewport;
    rig.drag(body, Vec2::new(50.0, 14.0));
    assert_eq!(rig.replaced.len(), 1, "a move command");
    assert_eq!(rig.replaced[0].pane(), Some(id));
    assert_ne!(rig.replaced[0].anchors(), drawing.anchors());
    assert_eq!(
        rig.offset(),
        offset,
        "the pane did not pan on the body drag"
    );
    assert_eq!(rig.card.viewport, viewport, "nor the main scale/time");

    // Dragging an end handle reshapes it and keeps the pane.
    rig.replaced.clear();
    let viewport = rig.card.viewport;
    rig.drag(from, Vec2::new(30.0, -20.0));
    assert_eq!(rig.replaced.len(), 1, "a resize command");
    assert_eq!(rig.replaced[0].pane(), Some(id));
    assert_ne!(rig.replaced[0].anchors(), drawing.anchors());
    assert_eq!(rig.card.viewport, viewport, "a handle drag never pans");

    // The Eraser removes it in its pane.
    rig.cursor_mode = crate::model::CursorMode::Eraser;
    rig.selected.clear();
    rig.frames(&[]);
    rig.removed.clear();
    click_at(&mut rig, body);
    assert_eq!(rig.removed, vec![77], "erased on its pane");
}

#[test]
fn hit_testing_a_pane_ignores_a_main_drawing_that_would_project_there() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let auto = *rig.card.pane_auto_ranges.get(&id).expect("pane range");
    let visible = rig.card.viewport.horizontal.visible;
    let first = rig.probe().start + visible / 4;
    let second = rig.probe().start + visible / 2;
    // A main drawing with the same time anchors and a "price" that lands under the pane click
    // if the pane hit test wrongly used its own projection for main drawings.
    let a = Anchor {
        time_ms: rig.candles[first].open_time,
        price: (auto.minimum + auto.maximum) / 2.0,
    };
    let b = Anchor {
        time_ms: rig.candles[second].open_time,
        price: (auto.minimum + auto.maximum) / 2.0,
    };
    let mut main_line = Drawing::build(
        Tool::TrendLine,
        78,
        &[a, b],
        Tool::TrendLine.default_style(),
    )
    .unwrap();
    main_line.set_pane(None);
    rig.drawings = vec![main_line];
    rig.frames(&[]);
    let at = pane_point(&rig, id, 0, first, a.price);
    click_at(&mut rig, at);
    assert!(
        rig.selected.is_empty(),
        "a main drawing is not picked in a pane"
    );
    let second_at = pane_point(&rig, id, 0, second, b.price);
    click_at(&mut rig, second_at);
    assert!(rig.selected.is_empty(), "nor clicked again there");
}

#[test]
fn a_pane_drawing_with_no_such_pane_is_kept_but_never_painted_or_picked() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let (drawing, _, _) = pane_line(&rig, id, 0, 88);
    // With its pane present it paints in the pane.
    rig.drawings = vec![drawing.clone()];
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let with_pane = {
        rig.drawings.clear();
        rig.frames(&[]);
        let base = rig.shapes.clone();
        rig.drawings = vec![drawing.clone()];
        rig.frames(&[]);
        gained_clips(&base, &rig.shapes)
    };
    assert!(
        with_pane.contains(&plot),
        "the pane drawing paints on its pane plot: {with_pane:?}"
    );
    // Removing its pane leaves the drawing in the data, hidden and out of reach.
    rig.card.remove_pine_instance(id);
    rig.drawings.clear();
    rig.frames(&[]);
    let base = rig.shapes.clone();
    rig.drawings = vec![drawing.clone()];
    rig.frames(&[]);
    let gained = gained_clips(&base, &rig.shapes);
    assert!(
        gained.is_empty(),
        "the orphaned pane drawing paints nothing: {gained:?}"
    );
    assert_eq!(rig.drawings.len(), 1, "the drawing stays in the data");
    assert_eq!(
        rig.drawings[0].pane(),
        Some(id),
        "it keeps its pane binding"
    );
    // It is not picked on the main chart even if its value would sit under the pointer.
    let plot = rig.probe().plot;
    let at = Pos2::new(
        plot.left() + plot.width() * 0.4,
        plot.top() + plot.height() * 0.5,
    );
    click_at(&mut rig, at);
    assert!(rig.selected.is_empty());
}

#[test]
fn a_draft_begun_in_a_pane_accepts_points_only_there_and_finishes_on_right_click() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let p1 = Pos2::new(plot.left() + plot.width() * 0.3, plot.center().y - 12.0);
    let p2 = Pos2::new(plot.left() + plot.width() * 0.5, plot.center().y + 10.0);
    rig.tool = Tool::TrendLine;
    rig.frames(&[]);
    rig.added.clear();
    click_at(&mut rig, p1);
    // A click on the main plot belongs to no part of the pane draft.
    let main_plot = rig.in_plot();
    click_at(&mut rig, main_plot);
    assert!(rig.added.is_empty(), "no point from the main plot");
    click_at(&mut rig, p2);
    assert_eq!(rig.added.len(), 1, "the second pane click completed it");
    assert_eq!(rig.added[0].pane(), Some(id));
    assert_eq!(rig.added[0].anchors().len(), 2);

    // An open shape begun in a pane is finished by a right-click elsewhere too.
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let p1 = Pos2::new(plot.left() + plot.width() * 0.3, plot.center().y - 12.0);
    let p2 = Pos2::new(plot.left() + plot.width() * 0.5, plot.center().y + 10.0);
    rig.tool = Tool::Polyline;
    rig.frames(&[]);
    rig.added.clear();
    click_at(&mut rig, p1);
    click_at(&mut rig, p2);
    assert!(rig.added.is_empty(), "still open");
    rig.menu = None;
    let main_plot = rig.in_plot();
    right_click_at(&mut rig, main_plot);
    assert_eq!(rig.put_downs, 1);
    assert_eq!(rig.added.len(), 1, "the open pane shape was committed");
    assert_eq!(rig.added[0].pane(), Some(id));
    assert!(
        rig.menu.is_none(),
        "an armed tool's right-click opens no menu"
    );
}

#[test]
fn data_driven_tools_place_nothing_in_a_pane() {
    for tool in [
        Tool::Cursor,
        Tool::RegressionTrend,
        Tool::BarsPattern,
        Tool::PositionForecast,
        Tool::LongPosition,
        Tool::ShortPosition,
        Tool::GhostFeed,
        Tool::Sector,
        Tool::AnchoredVwap,
        Tool::FixedRangeVolumeProfile,
        Tool::AnchoredVolumeProfile,
        Tool::Table,
        Tool::Image,
        Tool::Post,
        Tool::Ruler,
    ] {
        assert!(!tool.allowed_in_pane(), "{tool:?} is main-only");
        let mut rig = Rig::new();
        let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
        rig.frames(&[]);
        let plot = pane_plot(&rig, 0);
        let p1 = Pos2::new(plot.left() + plot.width() * 0.3, plot.center().y);
        let p2 = Pos2::new(plot.left() + plot.width() * 0.6, plot.center().y + 12.0);
        rig.tool = tool;
        rig.frames(&[]);
        rig.added.clear();
        click_at(&mut rig, p1);
        click_at(&mut rig, p2);
        let offset = rig.offset();
        rig.drag(p1, p2 - p1);
        assert!(rig.added.is_empty(), "{tool:?} placed a drawing in a pane");
        assert!(
            rig.offset() > offset,
            "{tool:?} drag in a pane must still pan the pane"
        );
        assert!(
            !rig.card.layer.is_measuring(),
            "{tool:?} started something in a pane"
        );
        let _ = id;
    }
}

#[test]
fn a_pane_right_click_opens_the_drawing_menu_and_a_miss_opens_the_pane_menu() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let (drawing, from, to) = pane_line(&rig, id, 0, 91);
    rig.drawings = vec![drawing];
    rig.frames(&[]);
    let body = from.lerp(to, 0.5);
    rig.menu = None;
    right_click_at(&mut rig, body);
    assert!(
        rig.card.layer.menu_open(),
        "the pane drawing's own menu opened"
    );
    assert!(rig.menu.is_none(), "not the pane's menu");
    // Choosing its first row ("Settings…") actually opens the pane drawing's properties.
    rig.frame(Vec::new());
    let rect = rig
        .ctx
        .memory(|memory| memory.area_rect(egui::Id::unique("drawing-menu")))
        .expect("the drawing menu is on screen");
    let item = Pos2::new(rect.left() + 40.0, rect.top() + 18.0);
    click_at(&mut rig, item);
    assert_eq!(rig.opened, Some(91));

    // A fresh chart with the same drawing: a right-click away from it opens the pane menu.
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let (drawing, _, _) = pane_line(&rig, id, 0, 92);
    rig.drawings = vec![drawing];
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let empty = Pos2::new(plot.left() + 10.0, plot.bottom() - 10.0);
    rig.menu = None;
    right_click_at(&mut rig, empty);
    assert!(
        matches!(rig.menu.as_ref().map(|request| &request.target), Some(crate::model::chart::context::Target::Pane { instance }) if *instance == id),
        "the pane's menu: {:?}",
        rig.menu
    );
}

#[test]
fn a_pane_drawing_follows_the_resolved_pane_scale_and_a_maximized_pane_still_shows_it() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let auto = *rig.card.pane_auto_ranges.get(&id).expect("auto range");
    let span = auto.maximum - auto.minimum;
    let value = auto.minimum + span * 0.3;
    let visible = rig.card.viewport.horizontal.visible;
    let bar = rig.probe().start + visible / 2;
    let at = Anchor {
        time_ms: rig.candles[bar].open_time,
        price: value,
    };
    let mut line = Drawing::build(
        Tool::HorizontalLine,
        93,
        &[at],
        Tool::HorizontalLine.default_style(),
    )
    .unwrap();
    line.set_pane(Some(id));

    let line_y = |rig: &Rig, plot: Rect| -> Option<f32> {
        rig.shapes
            .iter()
            .filter(|shape| shape.clip_rect == plot)
            .find_map(|shape| match &shape.shape {
                egui::epaint::Shape::Path(path)
                    if path.points.len() == 2
                        && (path.points[0].y - path.points[1].y).abs() < 0.5
                        && (path.points[0].x - path.points[1].x).abs() > plot.width() * 0.8 =>
                {
                    Some(path.points[0].y)
                }
                _ => None,
            })
    };

    // Auto: the line sits at the midpoint of the auto range.
    rig.drawings = vec![line.clone()];
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let y_auto = line_y(&rig, plot).expect("the pane horizontal line painted on the pane plot");
    let auto_expected =
        PriceScale::linear(auto.minimum, auto.maximum, plot.top(), plot.height()).y(value);
    assert!(
        (y_auto - auto_expected).abs() < 1.0,
        "the auto pane scale places the value: {y_auto} vs {auto_expected}"
    );

    // A manual pane scale: the same stored value moves to the manual scale's position.
    let manual = PriceRange::new(auto.minimum, auto.minimum + span * 0.6);
    rig.card.set_pane_viewport(
        id,
        PaneViewport {
            manual: Some(manual),
        },
    );
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let y_manual = line_y(&rig, plot).expect("the pane line still paints on the manual scale");
    let expected =
        PriceScale::linear(manual.minimum, manual.maximum, plot.top(), plot.height()).y(value);
    assert!(
        (y_manual - expected).abs() < 1.0,
        "the line followed the resolved pane scale: {y_manual} vs {expected}"
    );
    assert!((y_manual - y_auto).abs() > 5.0, "the manual scale moved it");

    // Maximized: the main chart is gone, the pane and its drawing show.
    rig.card
        .apply_pane_action(id, crate::ui::chart::buttons::PaneAction::ToggleMaximize);
    rig.frames(&[]);
    assert_eq!(rig.card.maximized_pane, Some(id));
    let plot = pane_plot(&rig, 0);
    assert!(
        line_y(&rig, plot).is_some(),
        "the drawing is painted in the maximized pane"
    );
}

#[test]
fn a_pane_drawings_price_tag_stays_on_the_panes_own_scale() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let auto = *rig.card.pane_auto_ranges.get(&id).expect("auto range");
    let span = auto.maximum - auto.minimum;
    let value = auto.minimum + span * 0.25;
    let visible = rig.card.viewport.horizontal.visible;
    let bar = rig.probe().start + visible / 2;
    let at = Anchor {
        time_ms: rig.candles[bar].open_time,
        price: value,
    };
    let mut line = Drawing::build(
        Tool::HorizontalLine,
        94,
        &[at],
        Tool::HorizontalLine.default_style(),
    )
    .unwrap();
    line.set_pane(Some(id));
    let fill = series::color(line.style().expect("style").stroke.color).to_opaque();
    rig.drawings = vec![line];
    rig.selected = vec![94];
    rig.frames(&[]);

    let plot = pane_plot(&rig, 0);
    let expected_y = pane_point(&rig, id, 0, bar, value).y;
    assert!(
        plot.y_range().contains(expected_y),
        "the line is inside the pane plot: {expected_y} in {plot:?}"
    );
    let drawn = super::canvas_tests::gather(&rig.shapes);
    let tag = drawn
        .rects
        .iter()
        .filter(|(_, color)| *color == fill)
        .map(|(rect, _)| *rect)
        .find(|rect| rect.center().x > plot.right())
        .expect("the line's price is tagged on the pane's axis");
    assert!(
        (tag.center().y - expected_y).abs() < 1.0,
        "the pane tag sits at the line's pane value {expected_y}, not clamped into the main plot: {tag:?}"
    );
    assert!(
        plot.y_range().contains(tag.center().y),
        "the pane tag stays within the pane's plot: {tag:?} vs {plot:?}"
    );
}

#[test]
fn tool_spec_marks_exactly_the_main_only_tools() {
    let main_only = [
        Tool::RegressionTrend,
        Tool::LongPosition,
        Tool::ShortPosition,
        Tool::PositionForecast,
        Tool::BarsPattern,
        Tool::GhostFeed,
        Tool::Sector,
        Tool::AnchoredVwap,
        Tool::FixedRangeVolumeProfile,
        Tool::AnchoredVolumeProfile,
        Tool::Table,
        Tool::Image,
        Tool::Post,
    ];
    for tool in Tool::GROUPED {
        assert_eq!(
            !tool.allowed_in_pane(),
            main_only.contains(&tool),
            "{tool:?} pane flag"
        );
    }
    assert!(!Tool::Cursor.allowed_in_pane());
    assert!(!Tool::Ruler.allowed_in_pane());
    assert!(Tool::TrendLine.allowed_in_pane());
    assert!(Tool::Brush.allowed_in_pane());
    assert!(Tool::FibRetracement.allowed_in_pane());
}

#[test]
fn brush_and_highlighter_strokes_are_drawn_in_a_pane_and_kept_there() {
    for tool in [Tool::Brush, Tool::Highlighter] {
        let mut rig = Rig::new();
        let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
        rig.frames(&[]);
        let plot = pane_plot(&rig, 0);
        let from = Pos2::new(plot.left() + plot.width() * 0.25, plot.center().y - 10.0);
        let to = Pos2::new(plot.left() + plot.width() * 0.6, plot.center().y + 12.0);
        rig.tool = tool;
        rig.frames(&[]);
        rig.added.clear();
        rig.press(from);
        rig.drag_to(from, to);
        rig.release(to);
        assert_eq!(rig.added.len(), 1, "{tool:?} was committed");
        assert_eq!(rig.added[0].tool(), Some(tool));
        assert_eq!(rig.added[0].pane(), Some(id));
        assert!(rig.added[0].anchors().len() >= 2);
    }
}

#[test]
fn a_text_drawing_placed_in_a_pane_opens_its_editor_there_and_keeps_the_pane() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let at = Pos2::new(plot.left() + plot.width() * 0.4, plot.center().y);
    rig.tool = Tool::Text;
    rig.frames(&[]);
    rig.added.clear();
    click_at(&mut rig, at);
    assert!(rig.added.is_empty(), "a text waits for its words");
    rig.frames(&[]);
    rig.frame(vec![egui::Event::Text("pane note".to_owned())]);
    rig.frames(&[]);
    rig.frame(vec![egui::Event::Key {
        key: egui::Key::Enter,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]);
    rig.frames(&[]);
    let text = rig
        .added
        .iter()
        .find(|drawing| drawing.tool() == Some(Tool::Text))
        .expect("the text drawing was committed");
    assert_eq!(text.pane(), Some(id));
    assert_eq!(text.text(), "pane note");
}

#[test]
fn command_clicking_another_surface_replaces_the_selection_instead_of_mixing_it() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let (pane_line, pane_from, pane_to) = pane_line(&rig, id, 0, 77);
    let main_line = trend_line_id(78);
    rig.drawings = vec![main_line, pane_line];
    rig.frames(&[]);
    let main_from = Pos2::new(rig.x_of(330), rig.y_of(250.0));
    let main_to = Pos2::new(rig.x_of(380), rig.y_of(280.0));
    let main_body = main_from.lerp(main_to, 0.5);
    click_at(&mut rig, main_body);
    assert_eq!(rig.selected, vec![78], "the main drawing is selected");
    rig.modifiers = Modifiers {
        command: true,
        ..Modifiers::NONE
    };
    click_at(&mut rig, pane_from.lerp(pane_to, 0.5));
    assert_eq!(
        rig.selected,
        vec![77],
        "Command-clicking a pane drawing starts a pane selection, never a mixed one"
    );
    click_at(&mut rig, main_body);
    assert_eq!(
        rig.selected,
        vec![78],
        "and Command-clicking back on main starts a main selection"
    );
    rig.modifiers = Modifiers::NONE;
}

fn trend_line_id(id: u64) -> Drawing {
    let anchors = [
        Anchor {
            time_ms: 330 * HOUR,
            price: 250.0,
        },
        Anchor {
            time_ms: 380 * HOUR,
            price: 280.0,
        },
    ];
    Drawing::build(
        Tool::TrendLine,
        id,
        &anchors,
        Tool::TrendLine.default_style(),
    )
    .expect("builds")
}

#[test]
fn shift_measurement_starts_and_stays_on_main_and_pane_events_work_normally() {
    let mut rig = Rig::new();
    rig.with_pane();
    rig.frames(&[]);
    let plot = pane_plot(&rig, 0);
    let pane_at = Pos2::new(plot.left() + plot.width() * 0.4, plot.center().y);
    rig.modifiers = Modifiers::SHIFT;

    // Shift+click in a pane starts nothing.
    click_at(&mut rig, pane_at);
    assert!(!rig.card.layer.is_measuring());

    // Shift+drag in a pane still pans time and starts no measure.
    let offset = rig.offset();
    let viewport = rig.card.viewport;
    rig.drag(pane_at, Vec2::new(80.0, 20.0));
    assert!(!rig.card.layer.is_measuring());
    assert!(rig.offset() > offset, "the pane drag panned time");
    assert_eq!(rig.card.viewport.vertical, viewport.vertical);

    // Start a measurement on the main plot, then click and drag in the pane: it neither follows
    // nor finishes there.
    let main_at = rig.in_plot();
    click_at(&mut rig, main_at);
    assert!(rig.card.layer.is_measuring(), "started on main");
    let before = rig.card.measure_drawing().map(|drawing| drawing.anchors());
    click_at(&mut rig, pane_at);
    assert!(rig.card.layer.is_measuring());
    assert_eq!(
        rig.card.measure_drawing().map(|drawing| drawing.anchors()),
        before
    );
    let offset = rig.offset();
    rig.drag(pane_at, Vec2::new(60.0, 0.0));
    assert!(
        rig.offset() > offset,
        "the pane drag pans while a main measure waits"
    );
    assert!(rig.card.layer.is_measuring());
    assert_eq!(
        rig.card.measure_drawing().map(|drawing| drawing.anchors()),
        before
    );

    // A Shift+click on the main plot finishes the measurement as usual.
    let main_at = rig.in_plot();
    click_at(&mut rig, main_at);
    assert!(!rig.card.layer.is_measuring(), "finished on main");
    rig.modifiers = Modifiers::NONE;
}

/// The platform's primary modifier for keyboard shortcuts.
fn primary_key() -> Modifiers {
    if cfg!(target_os = "macos") {
        Modifiers {
            mac_cmd: true,
            command: true,
            ..Modifiers::default()
        }
    } else {
        Modifiers::CTRL
    }
}

/// A trend line pinned to pane 99, which is not on the rig's chart.
fn dangling_pane_line(rig: &Rig, id: u64) -> Drawing {
    let anchors = [
        Anchor {
            time_ms: rig.candles[300].open_time,
            price: -1.5,
        },
        Anchor {
            time_ms: rig.candles[310].open_time,
            price: 0.0,
        },
    ];
    let mut drawing = Drawing::build(
        Tool::TrendLine,
        id,
        &anchors,
        Tool::TrendLine.default_style(),
    )
    .expect("a trend line");
    drawing.set_pane(Some(99));
    drawing
}

/// Sends one shortcut chord (`Key` + primary modifier) through real key events.
fn press_shortcut(rig: &mut Rig, key: egui::Key) {
    let modifiers = primary_key();
    rig.modifiers = modifiers;
    let event = |pressed| egui::Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers,
    };
    rig.frame(vec![event(true)]);
    rig.frame(vec![event(false)]);
    rig.modifiers = Modifiers::NONE;
    rig.frames(&[]);
}

#[test]
fn duplicating_a_mixed_main_and_pane_selection_copies_each_on_its_own_surface() {
    let mut rig = Rig::new();
    let id = rig.add_scaled_pane("Pane", PANE_PLOT_SCRIPT);
    rig.frames(&[]);
    let (pane_line, _, _) = pane_line(&rig, id, 0, 77);
    let main_line = trend_line_id(78);
    rig.drawings = vec![main_line.clone(), pane_line.clone()];
    rig.frames(&[]);
    rig.added.clear();
    rig.card.clone_drawings(vec![78, 77]);
    rig.frames(&[]);
    assert_eq!(rig.added.len(), 2, "both surfaces' drawings are copied");
    let main_copy = rig
        .added
        .iter()
        .find(|drawing| drawing.pane().is_none())
        .expect("a main copy");
    let pane_copy = rig
        .added
        .iter()
        .find(|drawing| drawing.pane() == Some(id))
        .expect("a pane copy");
    assert_ne!(main_copy.anchors(), main_line.anchors(), "main copy offset");
    assert_ne!(pane_copy.anchors(), pane_line.anchors(), "pane copy offset");
    assert_eq!(rig.selected.len(), 2, "both copies are selected");
}

#[test]
fn duplicating_a_main_and_dangling_pane_selection_keeps_both_copies() {
    let mut rig = Rig::new();
    let main_line = trend_line_id(78);
    let dangling = dangling_pane_line(&rig, 77);
    rig.drawings = vec![main_line.clone(), dangling.clone()];
    rig.frames(&[]);
    rig.added.clear();
    rig.card.clone_drawings(vec![78, 77]);
    rig.frames(&[]);
    assert_eq!(rig.added.len(), 2);
    let main_copy = rig
        .added
        .iter()
        .find(|drawing| drawing.pane().is_none())
        .expect("the main copy was not lost");
    assert_ne!(main_copy.anchors(), main_line.anchors());
    let dangling_copy = rig
        .added
        .iter()
        .find(|drawing| drawing.pane() == Some(99))
        .expect("the dangling pane copy");
    assert_eq!(dangling_copy.anchors(), dangling.anchors());
    assert_eq!(rig.selected.len(), 2);
}

#[test]
fn the_duplicate_shortcut_copies_a_dangling_pane_drawing_as_a_hidden_copy() {
    let mut rig = Rig::new();
    let dangling = dangling_pane_line(&rig, 77);
    rig.drawings = vec![dangling.clone()];
    rig.selected = vec![77];
    rig.frames(&[]);
    rig.added.clear();
    press_shortcut(&mut rig, egui::Key::D);
    assert_eq!(rig.added.len(), 1, "the shortcut copied the hidden drawing");
    assert_eq!(rig.added[0].pane(), Some(99));
    assert_eq!(rig.added[0].anchors(), dangling.anchors());
    assert_ne!(rig.added[0].id(), 77);
    assert_eq!(rig.selected, vec![rig.added[0].id()]);
}

// MARK: Performance counters

fn perf_shape_count(shape: &egui::Shape) -> usize {
    match shape {
        egui::Shape::Vec(shapes) => 1 + shapes.iter().map(perf_shape_count).sum::<usize>(),
        _ => 1,
    }
}

fn perf_shape_counts(shapes: &[egui::epaint::ClippedShape]) -> (usize, usize) {
    let total = shapes
        .iter()
        .map(|clipped| perf_shape_count(&clipped.shape))
        .sum();
    (shapes.len(), total)
}

fn perf_stats_us(durations: &[f64]) -> (f64, f64, f64) {
    if durations.is_empty() {
        return (0.0, 0.0, 0.0);
    }
    let mut sorted = durations.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let middle = sorted.len() / 2;
    let median = if sorted.len().is_multiple_of(2) {
        (sorted[middle - 1] + sorted[middle]) / 2.0
    } else {
        sorted[middle]
    };
    (median, sorted[0], sorted[sorted.len() - 1])
}

fn perf_counter(snapshot: &[(&'static str, u64)], name: &str) -> u64 {
    snapshot
        .iter()
        .find(|(key, _)| *key == name)
        .map_or(0, |(_, value)| *value)
}

#[allow(clippy::too_many_arguments)]
fn perf_print_drag(
    scenario: &str,
    bars: usize,
    frames: usize,
    durations_us: &[f64],
    shapes: (usize, usize),
    snapshot: &[(&'static str, u64)],
) {
    let (med, min, max) = perf_stats_us(durations_us);
    let total = |name| perf_counter(snapshot, name);
    let per_frame = |name| perf_counter(snapshot, name) as f64 / frames.max(1) as f64;
    let per_us = |name| per_frame(name) / 1_000.0;
    let view_with_total = total("view_with");
    let view_with = per_frame("view_with");
    let view_bars = per_frame("view_bars");
    let overlay_frame = per_frame("overlay_frame");
    let axis_ticks = per_frame("axis_ticks");
    let pane_domain = per_frame("pane_domain");
    let time_labels = per_frame("time_labels");
    let visible_open_range = per_frame("visible_open_range");
    let ind_series_calls = per_frame("ind_series_calls");
    let ind_compare_bars = per_frame("ind_compare_bars");
    let ind_window_calls = per_frame("ind_window_calls");
    let ind_window_values = per_frame("ind_window_values");
    let ind_revision_hits = per_frame("ind_revision_hits");
    let ind_tail_updates = per_frame("ind_tail_updates");
    let ind_tail_values = per_frame("ind_tail_values");
    let publish_same_revision = per_frame("publish_same_revision");
    let handed_revision_hits = per_frame("handed_revision_hits");
    let handed_tail_calls = per_frame("handed_tail_calls");
    let handed_tail_bars = per_frame("handed_tail_bars");
    let run_tail_requests = per_frame("run_tail_requests");
    let constructed_check = per_frame("constructed_check");
    let run_worker_requests_total = total("run_worker_requests");
    let run_visible_range_requests_total = total("run_visible_range_requests");
    let run_stale_results_total = total("run_stale_results");
    let worker_requests_total = total("worker_requests");
    let worker_pending_replaced_total = total("worker_pending_replaced");
    let run_worker_requests = per_frame("run_worker_requests");
    let run_visible_range_requests = per_frame("run_visible_range_requests");
    let run_stale_results = per_frame("run_stale_results");
    let worker_requests = per_frame("worker_requests");
    let worker_pending_replaced = per_frame("worker_pending_replaced");
    let body_us = per_us("body.ns");
    let pine_outputs_us = per_us("pine_outputs.ns");
    let extent_us = per_us("extent.ns");
    let layout_us = per_us("layout.ns");
    let input_us = per_us("input.ns");
    let paint_us = per_us("paint.ns");
    let (shapes, shapes_total) = shapes;
    println!(
        "PERF drag scenario={scenario} bars={bars} frames={frames} frame_us_med={med:.1} frame_us_min={min:.1} frame_us_max={max:.1} shapes={shapes} shapes_total={shapes_total} calls: view_with_total={view_with_total} per_frame={view_with:.2} view_with={view_with:.2} view_bars={view_bars:.2} overlay_frame={overlay_frame:.2} axis_ticks={axis_ticks:.2} pane_domain={pane_domain:.2} time_labels={time_labels:.2} visible_open_range={visible_open_range:.2} ind_series_calls={ind_series_calls:.2} ind_compare_bars={ind_compare_bars:.2} ind_window_calls={ind_window_calls:.2} ind_window_values={ind_window_values:.2} ind_revision_hits={ind_revision_hits:.2} ind_tail_updates={ind_tail_updates:.2} ind_tail_values={ind_tail_values:.2} publish_same_revision={publish_same_revision:.2} handed_revision_hits={handed_revision_hits:.2} handed_tail_calls={handed_tail_calls:.2} handed_tail_bars={handed_tail_bars:.2} run_tail_requests={run_tail_requests:.2} constructed_check={constructed_check:.2} run_worker_requests_total={run_worker_requests_total} run_worker_requests={run_worker_requests:.2} run_visible_range_requests_total={run_visible_range_requests_total} run_visible_range_requests={run_visible_range_requests:.2} run_stale_results_total={run_stale_results_total} run_stale_results={run_stale_results:.2} worker_requests_total={worker_requests_total} worker_requests={worker_requests:.2} worker_pending_replaced_total={worker_pending_replaced_total} worker_pending_replaced={worker_pending_replaced:.2} body_us={body_us:.1} pine_outputs_us={pine_outputs_us:.1} extent_us={extent_us:.1} layout_us={layout_us:.1} input_us={input_us:.1} paint_us={paint_us:.1}"
    );
}

fn perf_drag_scenario(scenario: &str, bars: usize, with_range_script: bool) {
    crate::perf::enable_for_tests();
    let mut rig = Rig::new();
    rig.candles = series(bars);
    if with_range_script {
        let id = rig.card.add_pine_instance(None, "Range", RANGE_SCRIPT);
        wait_for_script(&mut rig, id);
    }
    rig.frames(&[]);
    let from = rig.in_plot();
    rig.press(from);
    for step in 1..=5 {
        rig.frame(vec![egui::Event::PointerMoved(
            from + Vec2::new(step as f32 * 3.0, step as f32 * 0.5),
        )]);
    }
    crate::perf::reset();
    let frames = 60;
    let mut durations = Vec::with_capacity(frames);
    let mut last = from;
    for step in 0..frames {
        let n = step + 6;
        last = from + Vec2::new(n as f32 * 3.0, n as f32 * 0.5);
        let started = std::time::Instant::now();
        rig.frame(vec![egui::Event::PointerMoved(last)]);
        durations.push(started.elapsed().as_secs_f64() * 1_000_000.0);
    }
    let shapes = perf_shape_counts(&rig.shapes);
    let snapshot = crate::perf::snapshot();
    perf_print_drag(scenario, bars, frames, &durations, shapes, &snapshot);
    rig.release(last);
    crate::perf::reset();
}

/// Prints counters and frame times of drag pans. Counters are process-global, so run with
/// `cargo test --release --lib perf_card_drag_calls -- --ignored --nocapture --test-threads=1`.
#[test]
#[ignore = "a measurement, not a check"]
fn perf_card_drag_calls() {
    perf_drag_scenario("drag_400", 400, false);
    perf_drag_scenario("drag_5000", 5000, false);
    perf_drag_scenario("drag_5000_range_script", 5000, true);
}
