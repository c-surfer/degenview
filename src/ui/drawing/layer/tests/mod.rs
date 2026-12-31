//! The drawing layer driven the way the app drives it: pointer and key events through a real egui
//! context into `DrawingLayer::update` and `paint`, with the workspace's side (applying commands,
//! counting undo steps) played by a small rig.

use super::*;
use crate::model::drawings::selection_bar::SelectionBarPrefs;
use crate::model::{CursorMode, DrawingStyle, Visibility, VisibilityRow};
use degenview_market_core::Kline;
use eframe::egui::{Color32, Event, Key, Modifiers, RawInput, Sense, Vec2, pos2, vec2};
use menu::Action;

mod card_tests;
mod erase_tests;
mod image_tests;
mod inert_tests;
mod measure_tests;
mod middle_click_tests;
mod note_tests;
mod nudge_tests;
mod pointer_tests;
mod selection_bar_tests;
mod table_tests;

const PLOT: Rect = Rect::from_min_max(pos2(0.0, 0.0), pos2(1000.0, 400.0));

fn candles() -> Vec<Kline> {
    (0..10)
        .map(|index| Kline {
            open_time: index * 60_000,
            close_time: index * 60_000 + 59_999,
            open: 100.0,
            high: 110.0,
            low: 90.0,
            close: 105.0,
            volume: 1.0,
        })
        .collect()
}

fn scale(logarithmic: bool) -> PriceScale {
    PriceScale {
        logarithmic,
        ..PriceScale::linear(80.0, 120.0, 0.0, 400.0)
    }
}

fn projection<'a>(data: &'a [Kline], scale: &'a PriceScale) -> Projection<'a> {
    projection_in(PLOT, data, scale)
}

fn projection_in<'a>(plot: Rect, data: &'a [Kline], scale: &'a PriceScale) -> Projection<'a> {
    Projection {
        plot,
        header_bottom: scale.top,
        pixels_per_point: 2.0,
        format: PriceFormat::AUTO,
        scale,
        times: TimeIndex::new(data, None),
        market: data,
        market_clock: None,
        start: 0,
        slot_width: 100.0,
        widths: None,
        lead: 0.0,
        measure: super::TextMeasure::for_tests(),
        pane: None,
        pane_format: None,
        point_value: 1.0,
    }
}

fn anchor(time_ms: i64, price: f64) -> Anchor {
    Anchor { time_ms, price }
}

/// Seven well-separated points inside the plot: the longest tool takes seven, and the first four
/// are what the tools of three or four points have always been placed with. Each stands in the
/// middle of a bar's 100 px slot, where a point placed there lands.
const POINTS: [Pos2; 7] = [
    pos2(250.0, 200.0),
    pos2(450.0, 110.0),
    pos2(650.0, 270.0),
    pos2(550.0, 340.0),
    pos2(750.0, 150.0),
    pos2(850.0, 300.0),
    pos2(950.0, 120.0),
];

// MARK: Projection and editing

#[test]
fn an_armed_tool_shows_the_crosshair_over_the_plot_but_not_under_a_floating_panel() {
    let mut rig = Rig::with_tool(Tool::TrendLine);
    let (open, covered) = (pos2(700.0, 200.0), pos2(120.0, 200.0));
    rig.move_to(open);
    rig.settle();
    assert_eq!(rig.icon, egui::CursorIcon::Crosshair);

    rig.cover = Some(Rect::from_min_size(pos2(60.0, 100.0), vec2(200.0, 200.0)));
    rig.settle();
    rig.move_to(covered);
    rig.settle();
    assert_ne!(rig.icon, egui::CursorIcon::Crosshair, "the panel owns it");

    rig.move_to(open);
    rig.settle();
    assert_eq!(rig.icon, egui::CursorIcon::Crosshair, "beside the panel");
}

#[test]
fn anchors_round_trip_through_the_screen() {
    let data = candles();
    for logarithmic in [false, true] {
        let scale = scale(logarithmic);
        let proj = projection(&data, &scale);
        let a = anchor(150_000, 97.5);
        let back = proj.anchor(proj.exact_point(a));
        assert!((back.time_ms - a.time_ms).abs() <= 1, "{back:?}");
        // Screen coordinates are f32, so the price comes back to pixel precision.
        assert!((back.price - a.price).abs() < 1e-3, "{back:?}");
    }
}

#[test]
fn candle_centres_land_mid_slot_and_a_lead_shifts_right() {
    let data = candles();
    let scale = scale(false);
    let mut proj = projection(&data, &scale);
    assert_eq!(proj.x(0), 50.0);
    assert_eq!(proj.x(60_000), 150.0);
    proj.lead = 2.0;
    assert_eq!(proj.x(0), 250.0);
    proj.lead = 0.0;
    proj.start = 3;
    assert_eq!(proj.x(3 * 60_000), 50.0);
}

/// Issue #1790: an arrow and a line set on the Saturday that made the low of a daily chart, seen
/// on the weekly one, where they stood between that week's bar and the next.
#[test]
fn a_point_set_on_a_daily_bar_is_on_the_weekly_bar_that_holds_it() {
    const DAY: i64 = 86_400_000;
    let bars = |days: i64, count: i64| -> Vec<Kline> {
        candles()
            .into_iter()
            .zip(0..count)
            .map(|(bar, index)| Kline {
                open_time: index * days * DAY,
                close_time: (index + 1) * days * DAY - 1,
                ..bar
            })
            .collect()
    };
    let (daily, weekly, scale) = (bars(1, 10), bars(7, 4), scale(false));
    let (low, end) = (anchor(5 * DAY, 90.0), anchor(16 * DAY, 90.0));
    let style = Tool::TrendLine.default_style();
    let line = Drawing::build(Tool::TrendLine, 1, &[low, end], style).expect("a line");
    let drawn = |data: &[Kline]| {
        let proj = projection(data, &scale);
        let screen = shape::build(&line, &proj).expect("a shape");
        let ends: Vec<Pos2> = screen.handles.iter().map(|handle| handle.pos).collect();
        (proj.point(low), ends)
    };
    let (arrow, ends) = drawn(&weekly);
    assert_eq!(arrow, pos2(50.0, 300.0), "the first week's bar, at its low");
    assert_eq!(ends, [pos2(50.0, 300.0), pos2(250.0, 300.0)]);
    // Back on the daily chart, nothing has moved.
    let (arrow, ends) = drawn(&daily);
    assert_eq!(arrow, pos2(550.0, 300.0));
    assert_eq!(ends, [pos2(550.0, 300.0), pos2(1650.0, 300.0)]);
}

/// Measured on TradingView (27 December 2026): on a weekly chart a point whose bar changes takes
/// the open of its new bar, and one whose bar stays keeps the day it was set on.
#[test]
fn a_selected_drawing_names_its_points_after_the_bars_they_are_drawn_on() {
    let (data, scale) = (candles(), scale(false));
    let proj = projection(&data, &scale);
    let time_tags = |drawing: &Drawing| {
        let mut layer = DrawingLayer::default();
        layer.mark_axes(&proj, drawing);
        layer
            .tags
            .iter()
            .filter_map(|seen| match &seen.tag {
                super::shape::Tag::Time { x, time_ms, .. } => Some((x.round(), *time_ms)),
                super::shape::Tag::Price { .. } => None,
            })
            .collect::<Vec<_>>()
    };
    // Both ends set on a shorter timeframe, inside one bar here.
    let line = Drawing::build(
        Tool::TrendLine,
        1,
        &[anchor(160_000, 100.0), anchor(170_000, 110.0)],
        DrawingStyle::trend_line(),
    )
    .expect("a line");
    assert_eq!(time_tags(&line), [(250.0, 120_000)]);
    // A picture's corner stands on no bar.
    let picture = Drawing::build_with(
        Tool::Image,
        2,
        &[anchor(170_000, 100.0)],
        DrawingStyle::default(),
        &sample_picture(),
    )
    .expect("a picture");
    assert_eq!(time_tags(&picture), [(333.0, 170_000)]);
}

#[test]
fn a_point_keeps_its_time_until_its_bar_changes() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    // Inside bars 2 and 5.
    let set = [anchor(140_000, 100.0), anchor(350_000, 110.0)];
    let build = |tool: Tool| Drawing::build(tool, 1, &set, tool.default_style()).expect("built");
    let times = |tool: Tool, part: Part, by: egui::Vec2| {
        let original = build(tool);
        let press = pos2(550.0, 100.0);
        let now = press + by;
        let (target, _) = proj.bar_anchor(now, MagnetMode::Off);
        let edited = edit::edited(&original, part, press, now, target, &proj, false);
        let anchors = edited.anchors();
        (anchors[0].time_ms, anchors[1].time_ms)
    };
    let (up, across) = (vec2(10.0, -30.0), vec2(100.0, 0.0));
    let line = Tool::TrendLine;
    assert_eq!(times(line, Part::Body, up), (140_000, 350_000));
    assert_eq!(times(line, Part::Body, across), (180_000, 360_000));
    assert_eq!(times(line, Part::Anchor(1), up), (140_000, 350_000));
    assert_eq!(times(line, Part::Anchor(1), across), (140_000, 360_000));
    let right = Part::Box(edit::BoxHandle::Right);
    assert_eq!(times(Tool::Rectangle, right, up), (140_000, 350_000));
    assert_eq!(times(Tool::Rectangle, right, across), (140_000, 360_000));
}

/// Measured on TradingView (27 December 2026): a brush stroke inside one weekly bar, moved across
/// on that chart, has the new bar's open for all of its points, on a shorter timeframe too.
#[test]
fn a_stroke_inside_one_bar_is_flat_once_it_is_moved_to_another() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let points = [(125_000, 100.0), (140_000, 104.0), (170_000, 98.0)]
        .map(|(time_ms, price)| anchor(time_ms, price));
    let mut stroke =
        Drawing::build(Tool::Brush, 1, &points, Tool::Brush.default_style()).expect("a stroke");
    stroke.smooth_stroke();
    edit::translate(&mut stroke, vec2(0.0, 20.0), &proj);
    let times = |stroke: &Drawing| {
        stroke
            .anchors()
            .iter()
            .map(|a| a.time_ms)
            .collect::<Vec<_>>()
    };
    assert_eq!(times(&stroke), [125_000, 140_000, 170_000], "only lowered");
    edit::translate(&mut stroke, vec2(100.0, 0.0), &proj);
    assert_eq!(times(&stroke), [180_000; 3]);
}

/// A stroke saved before `smooth` was thinned between bars: it keeps its shape. A new one stands
/// on bars.
#[test]
fn only_a_stroke_from_before_the_curve_keeps_its_places_between_bars() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let points = [anchor(90_000, 100.0), anchor(330_000, 100.0)];
    let mut stroke =
        Drawing::build(Tool::Brush, 1, &points, Tool::Brush.default_style()).expect("a stroke");
    let ends = |stroke: &Drawing| {
        let screen = shape::build(stroke, &proj).expect("a shape");
        let path = &screen.lines[0];
        (path[0].x, path[path.len() - 1].x)
    };
    assert_eq!(ends(&stroke), (200.0, 600.0));
    let mut moved = stroke.clone();
    edit::translate(&mut moved, vec2(100.0, 0.0), &proj);
    assert_eq!(ends(&moved), (300.0, 700.0));
    stroke.smooth_stroke();
    assert_eq!(ends(&stroke).1, 550.0, "on the bar that holds it");
}

/// A trend line from `a` to `b` in `style`.
fn line_in(id: u64, a: Anchor, b: Anchor, style: DrawingStyle, locked: bool) -> Drawing {
    let mut line = Drawing::build(Tool::TrendLine, id, &[a, b], style).expect("a trend line");
    line.set_locked(locked);
    line
}

fn trend_line(id: u64, locked: bool) -> Drawing {
    line_in(
        id,
        anchor(60_000, 90.0),
        anchor(180_000, 110.0),
        Tool::TrendLine.default_style(),
        locked,
    )
}

#[test]
fn completing_a_drag_paints_the_committed_position_in_the_release_frame() {
    for tool in [
        Tool::LongPosition,
        Tool::ShortPosition,
        Tool::Rectangle,
        Tool::TrendLine,
    ] {
        let data = candles();
        let scale = scale(false);
        let proj = projection(&data, &scale);
        let anchors = [
            anchor(120_000, 100.0),
            anchor(300_000, 110.0),
            anchor(300_000, 95.0),
        ];
        let count = if matches!(tool, Tool::LongPosition | Tool::ShortPosition) {
            3
        } else {
            2
        };
        let original = Drawing::build(tool, 7, &anchors[..count], tool.default_style()).unwrap();
        let moved = edit::edited(
            &original,
            Part::Body,
            pos2(300.0, 220.0),
            pos2(360.0, 240.0),
            anchor(0, 0.0),
            &proj,
            false,
        );
        let stored = vec![original.clone()];
        let mut frame = DrawingFrame::new(&stored, Tool::Cursor, None, 8);
        let mut layer = DrawingLayer {
            gesture: Some(Gesture::Edit(Edit {
                originals: vec![original],
                currents: vec![moved.clone()],
                part: Part::Body,
                press: pos2(300.0, 220.0),
                copies: false,
            })),
            ..Default::default()
        };
        layer.finish_drag(None, Modifiers::NONE, &mut frame, &proj);
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(RawInput::default(), |ui| {
            layer.paint(ui.painter(), &proj, &frame);
        });
        output.textures_delta.clear();
        assert_eq!(
            layer.cache[&7].drawing, moved,
            "{tool:?} must not flash back to the original"
        );
        let commands = std::mem::take(&mut frame.commands);
        drop(frame);
        let mut committed = stored;
        crate::model::drawings::apply_commands(&mut committed, commands);
        assert_eq!(committed, vec![moved]);
    }
}

#[test]
fn dragging_a_body_uses_the_pointer_position_on_release() {
    let mut rig = Rig::new();
    rig.drawings = vec![trend_line(7, false)];
    rig.selected = vec![7];
    rig.settle();
    let from = rig.body(7);
    let original = rig.drawings[0].clone();
    let to = from + vec2(80.0, 35.0);
    rig.move_to(from);
    rig.press(from);
    rig.move_to(from + vec2(30.0, 10.0));
    rig.frame(vec![
        Event::PointerMoved(to),
        rig.button(to, false, PointerButton::Primary),
    ]);
    let expected = edit::edited(
        &original,
        Part::Body,
        from,
        to,
        anchor(0, 0.0),
        &rig.proj(),
        false,
    );
    assert_eq!(rig.drawings[0], expected);
    assert_eq!(rig.undo_steps, 1);
}

/// Shift through the real pointer events, as measured on TradingView (2026-12-09): the second
/// point of a line or a channel goes level and a channel's third is free, while a pitchfork is
/// placed as it is without Shift.
#[test]
fn shift_places_lines_and_channels_level_and_leaves_pitchforks_alone() {
    let clicks = [pos2(250.0, 200.0), pos2(550.0, 215.0), pos2(400.0, 300.0)];
    let place = |tool: Tool, shift: [bool; 3]| {
        let mut rig = Rig::with_tool(tool);
        for (point, shift) in clicks.iter().zip(shift) {
            rig.modifiers = if shift {
                Modifiers::SHIFT
            } else {
                Modifiers::NONE
            };
            rig.click(*point);
        }
        rig.last().anchors().to_vec()
    };
    for tool in [
        Tool::TrendLine,
        Tool::ParallelChannel,
        Tool::FlatChannel,
        Tool::DisjointChannel,
    ] {
        let held = place(tool, [false, true, false]);
        assert_eq!(held[1].price, held[0].price, "{tool:?} level under Shift");
        let free = place(tool, [false, false, false]);
        assert_ne!(
            free[1].price, free[0].price,
            "{tool:?} is not level without"
        );
    }
    // The width point is the same with or without Shift once the baseline is.
    let with = place(Tool::ParallelChannel, [false, true, true]);
    let without = place(Tool::ParallelChannel, [false, true, false]);
    assert_eq!(with[2], without[2], "a channel's third point is free");
    for tool in [
        Tool::Pitchfork,
        Tool::SchiffPitchfork,
        Tool::ModifiedSchiffPitchfork,
        Tool::InsidePitchfork,
    ] {
        assert_eq!(
            place(tool, [false, true, true]),
            place(tool, [false, false, false]),
            "{tool:?} is placed as it is under Shift"
        );
    }
}

/// Dragging an end of a placed line under Shift takes it level, and the body moves along the axis
/// of the pointer's travel, taken again with every move.
#[test]
fn shift_drags_a_line_end_level_and_its_body_along_one_axis() {
    let placed = || {
        let mut rig = Rig::with_tool(Tool::TrendLine);
        rig.click(pos2(250.0, 200.0));
        rig.click(pos2(550.0, 260.0));
        rig.tool = Tool::Cursor;
        rig.selected = vec![rig.last().id()];
        rig.settle();
        rig
    };
    // Shift is down from the press, as on TradingView, which holds a selected drawing's end or
    // body this way.
    let shift_drag = |rig: &mut Rig, path: &[Pos2]| {
        rig.modifiers = Modifiers::SHIFT;
        rig.drag_path(path);
        rig.modifiers = Modifiers::NONE;
    };
    let mut rig = placed();
    let before = rig.last().anchors().to_vec();
    let end = rig.px(before[1]);
    shift_drag(&mut rig, &[end, pos2(600.0, 265.0), pos2(650.0, 270.0)]);
    let after = rig.last().anchors().to_vec();
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1].price, before[0].price, "the end went level");
    assert_eq!(rig.undo_steps, 2, "the placing, then one drag");

    // A body drag that goes across, then swings down past the diagonal: down only.
    let mut rig = placed();
    let before = rig.last().anchors().to_vec();
    let from = rig.body(rig.last().id());
    shift_drag(
        &mut rig,
        &[
            from,
            from + vec2(40.0, 10.0),
            from + vec2(70.0, 30.0),
            from + vec2(80.0, 110.0),
        ],
    );
    let after = rig.last().anchors().to_vec();
    assert_eq!(after[0].time_ms, before[0].time_ms);
    assert_eq!(after[1].time_ms, before[1].time_ms);
    assert_ne!(after[0].price, before[0].price);
    // A drawing outside the selection is not dragged by a Shift press: that is the selection's
    // and the measurement's.
    let mut rig = placed();
    rig.selected.clear();
    rig.settle();
    let before = rig.last().anchors().to_vec();
    let from = rig.body(rig.last().id());
    rig.modifiers = Modifiers::SHIFT;
    rig.move_to(from);
    rig.press(from);
    rig.move_to(from + vec2(40.0, 10.0));
    rig.move_to(from + vec2(80.0, 110.0));
    assert!(
        rig.layer.is_measuring(),
        "as on TradingView, the drag measures instead"
    );
    rig.release(from + vec2(80.0, 110.0));
    rig.modifiers = Modifiers::NONE;
    assert_eq!(rig.last().anchors(), before);
    // The same drag without Shift moves it across too.
    let mut rig = placed();
    let from = rig.body(rig.last().id());
    rig.drag_path(&[from, from + vec2(70.0, 30.0), from + vec2(80.0, 110.0)]);
    assert_ne!(rig.last().anchors()[0].time_ms, before[0].time_ms);
}

#[test]
fn dragging_the_body_moves_every_anchor_and_keeps_the_id() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let moved = edit::edited(
        &trend_line(7, false),
        Part::Body,
        pos2(300.0, 200.0),
        pos2(400.0, 200.0),
        anchor(0, 0.0),
        &proj,
        false,
    );
    assert_eq!(moved.tool(), Some(Tool::TrendLine), "still a trend line");
    assert_eq!(moved.id(), 7);
    let (a, b) = (moved.anchors()[0], moved.anchors()[1]);
    assert_eq!(a.time_ms, 120_000);
    assert_eq!(b.time_ms, 240_000);
    assert!((a.price - 90.0).abs() < 1e-3 && (b.price - 110.0).abs() < 1e-3);
}

#[test]
fn shift_holds_a_dragged_trend_line_end_level_with_the_other() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let original = trend_line(1, false);
    // The line runs from bar 1 at 90 to bar 3 at 110. Its end is dragged far right, 20 px off
    // level with the start (y 300): Shift holds it level, on the bar under the pointer.
    let now = pos2(650.0, 280.0);
    let shift = true;
    let held = edit::edited(
        &original,
        Part::Anchor(1),
        pos2(350.0, 100.0),
        now,
        proj.anchor(now),
        &proj,
        shift,
    );
    assert_eq!(held.anchors()[0], original.anchors()[0]);
    assert!((held.anchors()[1].price - 90.0).abs() < 1e-3, "{held:?}");
    assert_eq!(held.anchors()[1].time_ms, 360_000);
    let free = edit::edited(
        &original,
        Part::Anchor(1),
        pos2(350.0, 100.0),
        now,
        proj.anchor(now),
        &proj,
        false,
    );
    assert!(free.anchors()[1].price > 90.0, "without Shift it is free");
}

#[test]
fn shift_holds_a_dragged_body_to_the_axis_the_pointer_goes_further_along() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let original = trend_line(1, false);
    let press = pos2(300.0, 200.0);
    let drag = |now: Pos2, shift| {
        edit::edited(
            &original,
            Part::Body,
            press,
            now,
            proj.anchor(now),
            &proj,
            shift,
        )
    };
    // Mostly across: one bar over, the prices where they were.
    let across = drag(pos2(400.0, 260.0), true);
    assert_eq!(across.anchors()[0].time_ms, 120_000);
    assert_eq!(across.anchors()[0].price, original.anchors()[0].price);
    // Mostly down: the bars where they were, 60 px lower. TradingView takes the axis afresh with
    // every move, so the same drag swinging past the diagonal changes axis.
    let down = drag(pos2(330.0, 260.0), true);
    assert_eq!(down.anchors()[0].time_ms, original.anchors()[0].time_ms);
    assert!((down.anchors()[0].price - 84.0).abs() < 1e-3, "{down:?}");
    // Without Shift it goes both ways.
    let free = drag(pos2(400.0, 260.0), false);
    assert_eq!(free.anchors()[0].time_ms, 120_000);
    assert!((free.anchors()[0].price - 84.0).abs() < 1e-3, "{free:?}");
}

#[test]
fn only_the_second_anchor_is_held_at_an_angle() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let (a, b) = (anchor(0, 100.0), anchor(60_000, 100.0));
    assert!(baseline(&[a], &proj).is_some());
    // A channel's width or a pitchfork's third point is placed where the pointer is.
    assert_eq!(baseline(&[a, b], &proj), None);
    assert_eq!(baseline(&[], &proj), None);
    assert!(snaps_angle(Tool::ParallelChannel));
    // Measured on TradingView (2026-12-09): Shift holds the lines and the three channels, and
    // neither a pitchfork of any kind nor a regression trend (whose angle is the bars').
    for tool in [
        Tool::Pitchfork,
        Tool::SchiffPitchfork,
        Tool::ModifiedSchiffPitchfork,
        Tool::InsidePitchfork,
        Tool::RegressionTrend,
    ] {
        assert!(!snaps_angle(tool), "{tool:?}");
    }
}

#[test]
fn dragging_a_handle_moves_only_that_anchor() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let original = trend_line(1, false);
    let target = proj.anchor(pos2(550.0, 200.0));
    let moved = edit::edited(
        &original,
        Part::Anchor(1),
        Pos2::ZERO,
        pos2(550.0, 200.0),
        target,
        &proj,
        false,
    );
    let (before, after) = (original.anchors(), moved.anchors());
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1].time_ms, 300_000);
    assert!((after[1].price - 100.0).abs() < 1e-3);
}

#[test]
fn box_handles_resize_one_edge_and_flip_past_the_opposite_one() {
    let (a, b) = (anchor(100, 20.0), anchor(200, 10.0));
    // The top edge only changes the higher price.
    let (a2, b2) = edit::resize_box(a, b, BoxHandle::Top, anchor(0, 30.0));
    assert_eq!((a2.price, b2.price), (30.0, 10.0));
    assert_eq!((a2.time_ms, b2.time_ms), (100, 200));
    // The left edge only changes the earlier time.
    let (a3, b3) = edit::resize_box(a, b, BoxHandle::Left, anchor(50, 0.0));
    assert_eq!((a3.time_ms, b3.time_ms), (50, 200));
    assert_eq!((a3.price, b3.price), (20.0, 10.0));
    // A corner moves both axes; dragging past the opposite corner flips the box.
    let (a4, b4) = edit::resize_box(a, b, BoxHandle::BottomRight, anchor(60, 40.0));
    assert_eq!((a4.time_ms, b4.time_ms), (100, 60));
    assert_eq!((a4.price, b4.price), (20.0, 40.0));
}

fn bars_pattern_fixture() -> Drawing {
    use crate::model::pattern::bars::BarsPattern;
    // Ten bars of 90..110 closing at 105: three copied bars reach -15..+5 around the anchor.
    let pattern = BarsPattern::capture(&candles(), 1, 3, anchor(300_000, 100.0)).unwrap();
    Drawing::from_geometry(
        7,
        Geometry::Bars(pattern),
        Tool::BarsPattern.default_style(),
    )
    .unwrap()
}

fn bars_pattern_of(drawing: &Drawing) -> crate::model::pattern::bars::BarsPattern {
    match drawing.geometry() {
        Some(Geometry::Bars(pattern)) => pattern.clone(),
        _ => panic!("a bars pattern"),
    }
}

fn resize_pattern(
    original: &Drawing,
    handle: BoxHandle,
    press: Pos2,
    delta: Vec2,
    proj: &Projection,
) -> Drawing {
    edit::edited(
        original,
        Part::Box(handle),
        press,
        press + delta,
        anchor(0, 0.0),
        proj,
        false,
    )
}

#[test]
fn dragging_a_bars_patterns_edges_scales_time_or_price_about_the_opposite_edge() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let original = bars_pattern_fixture();
    let before = bars_pattern_of(&original);
    let rect = forecast_shapes::bars_box(&before, &proj).expect("box");
    assert!((rect.left() - 500.0).abs() < 0.05 && (rect.right() - 800.0).abs() < 0.05);
    assert!((rect.top() - 150.0).abs() < 0.05 && (rect.bottom() - 350.0).abs() < 0.05);
    // Right edge out: the left edge stays at bar 5's left and the time scale grows.
    let right = resize_pattern(
        &original,
        BoxHandle::Right,
        pos2(800.0, 250.0),
        vec2(100.0, -30.0),
        &proj,
    );
    let after = bars_pattern_of(&right);
    assert!(
        (after.time_scale - 4.0 / 3.0).abs() < 1e-4,
        "{:?}",
        after.time_scale
    );
    assert_eq!(after.price_scale, 1.0, "a right handle is horizontal only");
    assert_eq!(after.at.price, 100.0);
    assert!(
        (after.at.time_ms - 310_000).abs() <= 1,
        "{}",
        after.at.time_ms
    );
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.left() - 500.0).abs() < 0.05, "left edge fixed");
    assert!((boxed.right() - 900.0).abs() < 0.05);
    assert!(
        (boxed.top() - rect.top()).abs() < 0.05 && (boxed.bottom() - rect.bottom()).abs() < 0.05
    );

    // Left edge in: the right edge stays and the anchor moves left.
    let left = resize_pattern(
        &original,
        BoxHandle::Left,
        pos2(500.0, 250.0),
        vec2(-100.0, 30.0),
        &proj,
    );
    let after = bars_pattern_of(&left);
    assert!((after.time_scale - 4.0 / 3.0).abs() < 1e-4);
    assert_eq!(after.price_scale, 1.0);
    assert_eq!(after.at.price, 100.0);
    assert!(
        (after.at.time_ms - 250_000).abs() <= 1,
        "{}",
        after.at.time_ms
    );
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.left() - 400.0).abs() < 0.05);
    assert!((boxed.right() - 800.0).abs() < 0.05, "right edge fixed");

    // Top edge up: the bottom price stays and the amplitude grows.
    let top = resize_pattern(
        &original,
        BoxHandle::Top,
        pos2(650.0, 150.0),
        vec2(40.0, -50.0),
        &proj,
    );
    let after = bars_pattern_of(&top);
    assert_eq!(after.time_scale, 1.0, "a top handle is vertical only");
    assert_eq!(after.at.time_ms, before.at.time_ms);
    assert!(
        (after.price_scale - 1.25).abs() < 1e-4,
        "{}",
        after.price_scale
    );
    assert!((after.at.price - 103.75).abs() < 1e-4, "{}", after.at.price);
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.left() - 500.0).abs() < 0.05 && (boxed.right() - 800.0).abs() < 0.05);
    assert!((boxed.top() - 100.0).abs() < 0.05);
    assert!((boxed.bottom() - 350.0).abs() < 0.05, "bottom price fixed");

    // Bottom edge down: the top price stays.
    let bottom = resize_pattern(
        &original,
        BoxHandle::Bottom,
        pos2(650.0, 350.0),
        vec2(-40.0, 50.0),
        &proj,
    );
    let after = bars_pattern_of(&bottom);
    assert_eq!(after.time_scale, 1.0);
    assert_eq!(after.at.time_ms, before.at.time_ms);
    assert!((after.price_scale - 1.25).abs() < 1e-4);
    assert!((after.at.price - 98.75).abs() < 1e-4, "{}", after.at.price);
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.top() - 150.0).abs() < 0.05, "top price fixed");
    assert!((boxed.bottom() - 400.0).abs() < 0.05);

    // A corner moves both edges, leaving the opposite corner in place.
    let corner = resize_pattern(
        &original,
        BoxHandle::TopRight,
        pos2(800.0, 150.0),
        vec2(80.0, -60.0),
        &proj,
    );
    let after = bars_pattern_of(&corner);
    assert!(
        (after.time_scale - 3.8 / 3.0).abs() < 1e-4,
        "{}",
        after.time_scale
    );
    assert!(
        (after.price_scale - 1.3).abs() < 1e-4,
        "{}",
        after.price_scale
    );
    assert!((after.at.price - 104.5).abs() < 1e-4, "{}", after.at.price);
    assert!(
        (after.at.time_ms - 308_000).abs() <= 1,
        "{}",
        after.at.time_ms
    );
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.left() - 500.0).abs() < 0.05, "left edge fixed");
    assert!((boxed.bottom() - 350.0).abs() < 0.05, "bottom price fixed");
    assert!((boxed.right() - 880.0).abs() < 0.05);
    assert!((boxed.top() - 90.0).abs() < 0.05);
}

#[test]
fn a_bars_pattern_resized_without_moving_is_exactly_as_it_was() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let original = bars_pattern_fixture();
    for handle in BoxHandle::ALL {
        let rect = forecast_shapes::bars_box(&bars_pattern_of(&original), &proj).unwrap();
        let at = handle.position(rect);
        let same = resize_pattern(&original, handle, at, vec2(0.0, 0.0), &proj);
        assert_eq!(same, original, "{handle:?}");
        let direct = edit::resize_bars_pattern(&bars_pattern_of(&original), handle, at, at, &proj);
        assert_eq!(direct, bars_pattern_of(&original), "{handle:?}");
    }
}

#[test]
fn bars_pattern_scales_clamp_while_the_opposite_edge_stays_put() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let original = bars_pattern_fixture();
    // Right handle left off the plot: the time scale stops at its smallest and the left edge
    // stays where it was.
    let tiny = resize_pattern(
        &original,
        BoxHandle::Right,
        pos2(800.0, 250.0),
        vec2(-100_800.0, 0.0),
        &proj,
    );
    let after = bars_pattern_of(&tiny);
    assert_eq!(
        after.time_scale,
        crate::model::pattern::bars::MIN_TIME_SCALE
    );
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.left() - 500.0).abs() < 0.05, "{boxed:?}");
    assert!((boxed.right() - 515.0).abs() < 0.05, "{boxed:?}");
    // Right handle far out: the largest time scale, the same left edge.
    let huge = resize_pattern(
        &original,
        BoxHandle::Right,
        pos2(800.0, 250.0),
        vec2(100_000.0, 0.0),
        &proj,
    );
    let after = bars_pattern_of(&huge);
    assert_eq!(
        after.time_scale,
        crate::model::pattern::bars::MAX_TIME_SCALE
    );
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.left() - 500.0).abs() < 0.05);
    assert!((boxed.right() - 6500.0).abs() < 0.05, "{boxed:?}");
    // Top handle far up and far down: the bottom price (85, y = 350) never moves.
    for (delta_y, expected) in [
        (-10_000.0, crate::model::pattern::bars::MAX_PRICE_SCALE),
        (10_000.0, crate::model::pattern::bars::MIN_PRICE_SCALE),
    ] {
        let resized = resize_pattern(
            &original,
            BoxHandle::Top,
            pos2(650.0, 150.0),
            vec2(0.0, delta_y),
            &proj,
        );
        let after = bars_pattern_of(&resized);
        assert_eq!(after.price_scale, expected);
        let fixed_price = after.at.price + (-15.0) * after.price_scale;
        assert!((fixed_price - 85.0).abs() < 1e-3, "{fixed_price}");
        let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
        assert!((boxed.bottom() - 350.0).abs() < 0.05, "{boxed:?}");
    }
}

#[test]
fn a_flat_bars_pattern_cannot_be_stretched_in_price() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let mut pattern = bars_pattern_of(&bars_pattern_fixture());
    pattern.bars = vec![[0.0; 4]; 3];
    let original = Drawing::from_geometry(
        7,
        Geometry::Bars(pattern.clone()),
        Tool::BarsPattern.default_style(),
    )
    .unwrap();
    let resized = resize_pattern(
        &original,
        BoxHandle::Top,
        pos2(650.0, 200.0),
        vec2(0.0, -80.0),
        &proj,
    );
    let after = bars_pattern_of(&resized);
    assert_eq!(after.price_scale, 1.0);
    assert_eq!(after.at.price, pattern.at.price);
    // Sideways it still stretches.
    let wider = resize_pattern(
        &original,
        BoxHandle::Right,
        pos2(800.0, 200.0),
        vec2(100.0, 0.0),
        &proj,
    );
    assert!(bars_pattern_of(&wider).time_scale > 1.0);
}

#[test]
fn an_inverted_price_scale_drags_the_handle_at_the_top_or_bottom_not_the_price_sign() {
    let data = candles();
    let inverted_scale = PriceScale {
        inverted: true,
        ..scale(false)
    };
    let proj = projection(&data, &inverted_scale);
    let original = bars_pattern_fixture();
    let rect = forecast_shapes::bars_box(&bars_pattern_of(&original), &proj).unwrap();
    // Inverted, low prices (85) sit at the top and high prices (105) at the bottom.
    assert!((rect.top() - 50.0).abs() < 0.05 && (rect.bottom() - 250.0).abs() < 0.05);

    // Dragging the top handle moves the lowest raw offset; the high price (105) stays put.
    let top = resize_pattern(
        &original,
        BoxHandle::Top,
        pos2(650.0, 50.0),
        vec2(0.0, 20.0),
        &proj,
    );
    let after = bars_pattern_of(&top);
    assert!(
        (after.price_scale - 0.9).abs() < 1e-4,
        "{}",
        after.price_scale
    );
    assert!((after.at.price - 100.5).abs() < 1e-4, "{}", after.at.price);
    let fixed = after.at.price + 5.0 * after.price_scale;
    assert!((fixed - 105.0).abs() < 1e-4, "high price fixed: {fixed}");
    let dragged = after.at.price + (-15.0) * after.price_scale;
    assert!(
        (dragged - 87.0).abs() < 1e-4,
        "dragged to y = 70: {dragged}"
    );
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.top() - 70.0).abs() < 0.05 && (boxed.bottom() - 250.0).abs() < 0.05);

    // Dragging the bottom handle moves the highest raw offset; the low price (85) stays put.
    let bottom = resize_pattern(
        &original,
        BoxHandle::Bottom,
        pos2(650.0, 250.0),
        vec2(0.0, -20.0),
        &proj,
    );
    let after = bars_pattern_of(&bottom);
    assert!((after.price_scale - 0.9).abs() < 1e-4);
    assert!((after.at.price - 98.5).abs() < 1e-4, "{}", after.at.price);
    let fixed = after.at.price + (-15.0) * after.price_scale;
    assert!((fixed - 85.0).abs() < 1e-4, "low price fixed: {fixed}");
    let dragged = after.at.price + 5.0 * after.price_scale;
    assert!(
        (dragged - 103.0).abs() < 1e-4,
        "dragged to y = 230: {dragged}"
    );
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.top() - 50.0).abs() < 0.05 && (boxed.bottom() - 230.0).abs() < 0.05);
}

#[test]
fn a_logarithmic_price_scale_keeps_the_opposite_edge_of_a_bars_pattern() {
    let data = candles();
    let log_scale = PriceScale {
        logarithmic: true,
        ..scale(false)
    };
    let proj = projection(&data, &log_scale);
    let original = bars_pattern_fixture();
    let rect = forecast_shapes::bars_box(&bars_pattern_of(&original), &proj).unwrap();
    let top = resize_pattern(
        &original,
        BoxHandle::Top,
        pos2(650.0, rect.top()),
        vec2(0.0, -30.0),
        &proj,
    );
    let after = bars_pattern_of(&top);
    let fixed = after.at.price + (-15.0) * after.price_scale;
    assert!((fixed - 85.0).abs() < 1e-4, "bottom price fixed: {fixed}");
    let dragged = after.at.price + 5.0 * after.price_scale;
    let target = log_scale.price(rect.top() - 30.0);
    assert!((dragged - target).abs() < 1e-4, "{dragged} vs {target}");
    let boxed = forecast_shapes::bars_box(&after, &proj).unwrap();
    assert!((boxed.top() - (rect.top() - 30.0)).abs() < 0.05);
    assert!((boxed.bottom() - rect.bottom()).abs() < 0.05);
}

#[test]
fn vertices_can_be_inserted_and_removed_but_not_below_the_minimum() {
    let path = Drawing::build(
        Tool::Path,
        1,
        &[anchor(0, 1.0), anchor(10, 2.0), anchor(20, 3.0)],
        Tool::Path.default_style(),
    )
    .unwrap();
    let longer = edit::with_inserted_vertex(&path, 0, anchor(5, 9.0)).unwrap();
    assert_eq!(longer.anchors()[1], anchor(5, 9.0));
    assert_eq!(longer.anchors().len(), 4);
    let shorter = edit::without_vertex(&longer, 1).unwrap();
    assert_eq!(shorter.anchors().len(), 3);
    let two = edit::without_vertex(&shorter, 0).unwrap();
    assert!(
        edit::without_vertex(&two, 0).is_none(),
        "a path keeps two vertices"
    );
    assert!(edit::with_inserted_vertex(&path, 9, anchor(0, 0.0)).is_none());
    let rect = Drawing::build(
        Tool::Rectangle,
        2,
        &[anchor(0, 1.0), anchor(10, 2.0)],
        Tool::Rectangle.default_style(),
    )
    .unwrap();
    assert!(edit::with_inserted_vertex(&rect, 0, anchor(1, 1.0)).is_none());
    assert!(edit::without_vertex(&rect, 0).is_none());
    // A closed polyline keeps three.
    let mut closed = Drawing::build(
        Tool::Polyline,
        3,
        &[anchor(0, 1.0), anchor(10, 2.0), anchor(20, 1.5)],
        Tool::Polyline.default_style(),
    )
    .unwrap();
    if let Some(Geometry::Polyline { closed, .. }) = closed.geometry_mut() {
        *closed = true;
    }
    assert!(edit::without_vertex(&closed, 0).is_none());
}

#[test]
fn a_duplicate_is_offset_unlocked_and_has_its_own_id() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let original = trend_line(4, true);
    let copy = edit::duplicate(&original, 9, &proj);
    assert_eq!(copy.id(), 9);
    assert!(!copy.locked());
    let (before, after) = (original.anchors(), copy.anchors());
    let moved = proj.point(after[0]) - proj.point(before[0]);
    // A bar here is wider than the offset: the copy takes the next one.
    let offset = vec2(proj.slot_width, edit::DUPLICATE_OFFSET.y);
    assert!((moved - offset).length() < 0.5, "{moved:?}");
}

// MARK: The magnet

#[test]
fn the_strong_magnet_takes_the_nearest_price_of_the_nearest_bar() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    // Near the high of the third bar.
    let near_high = pos2(250.0, scale.y(109.0));
    let snapped = snap::snap(near_high, near_high.x, &proj, MagnetMode::Strong).unwrap();
    assert_eq!((snapped.time_ms, snapped.price), (120_000, 110.0));
    // Far from every price of the bar, strong still snaps, weak does not.
    let between = pos2(250.0, scale.y(97.0));
    assert!(snap::snap(between, between.x, &proj, MagnetMode::Strong).is_some());
    assert!(snap::snap(between, between.x, &proj, MagnetMode::Weak).is_none());
    // Weak takes it once it is close enough.
    let close = pos2(255.0, scale.y(105.0) + 6.0);
    assert_eq!(
        snap::snap(close, close.x, &proj, MagnetMode::Weak).map(|snapped| snapped.price),
        Some(105.0)
    );
    assert!(snap::snap(near_high, near_high.x, &proj, MagnetMode::Off).is_none());
}

/// The crosshair's column picks the bar; the weak magnet's radius is measured from the pointer.
#[test]
fn the_weak_magnet_measures_from_the_pointer_not_the_bar_middle() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    // Level with the third bar's close, beside its middle at 250.
    let beside = |off: f32| pos2(250.0 + off, scale.y(105.0) + 1.0);
    let (near, snapped) = proj.bar_anchor(beside(18.0), MagnetMode::Weak);
    assert_eq!((near.time_ms, near.price, snapped), (120_000, 105.0, true));
    let (far, snapped) = proj.bar_anchor(beside(24.0), MagnetMode::Weak);
    assert_eq!((far.time_ms, snapped), (120_000, false));
    assert!(proj.bar_anchor(beside(24.0), MagnetMode::Strong).1);
}

#[test]
fn the_magnet_ignores_space_beyond_the_data_and_empty_charts() {
    let data = candles();
    let scale = scale(false);
    let mut proj = projection(&data, &scale);
    proj.lead = 0.0;
    // The data ends at x = 1000 (ten 100 px slots); further right is open space.
    assert!(snap::snap(pos2(1200.0, 200.0), 1200.0, &proj, MagnetMode::Strong).is_none());
    assert!(snap::snap(pos2(-150.0, 200.0), -150.0, &proj, MagnetMode::Strong).is_none());
    let none: Vec<Kline> = Vec::new();
    let empty = projection(&none, &scale);
    assert!(snap::snap(pos2(100.0, 100.0), 100.0, &empty, MagnetMode::Strong).is_none());
}

#[test]
fn the_magnet_works_on_a_log_scale() {
    let data = candles();
    let scale = scale(true);
    let proj = projection(&data, &scale);
    let snapped = snap::snap(pos2(150.0, scale.y(91.0)), 150.0, &proj, MagnetMode::Strong).unwrap();
    assert_eq!((snapped.time_ms, snapped.price), (60_000, 90.0));
}

// MARK: A rig that plays the workspace

struct Rig {
    /// The last removal left for the workspace to ask about.
    remove_requested: Option<Vec<u64>>,
    ctx: egui::Context,
    /// The accessible names of the controls drawn last frame.
    nodes: crate::ui::accessibility::AccessNodes,
    time: f64,
    layer: DrawingLayer,
    data: Vec<Kline>,
    scale: PriceScale,
    drawings: Vec<Drawing>,
    selected: Vec<u64>,
    /// A frame asked for the selection to be let go, whatever this chart's own part of it was.
    let_go: bool,
    tool: Tool,
    next_id: u64,
    magnet: MagnetMode,
    keep_drawing: bool,
    hide_all: bool,
    timeframe: Timeframe,
    modifiers: Modifiers,
    sent_modifiers: Modifiers,
    focused: bool,
    /// How many undo entries the workspace would have pushed.
    undo_steps: usize,
    escape_consumed: bool,
    opened: Option<u64>,
    style_clipboard: Option<(Tool, DrawingStyle)>,
    style_copied: Option<(Tool, DrawingStyle)>,
    defaults: HashMap<Tool, DrawingStyle>,
    templates: crate::model::drawings::template::TemplateBook,
    template_save: Option<TemplateSaveRequest>,
    selection_bar: SelectionBarPrefs,
    selection_bar_moved: Option<SelectionBarPrefs>,
    /// The pane projection the toolbar is drawn in, for a pane drawing; `None` is the main plot.
    toolbar_pane: Option<u64>,
    /// The plot of that pane surface (or the main plot when `toolbar_pane` is `None`).
    toolbar_plot: Rect,
    /// Whether the main price chart is drawn this frame (`false` for a maximized pane).
    toolbar_main_visible: bool,
    /// The card's plot: the main chart's drawing surface.
    plot: Rect,
    /// The tab's chart grid: the room the toolbar may be moved in.
    toolbar_grid: Rect,
    background_click: Option<Pos2>,
    keys_blocked: bool,
    price_step: Option<f64>,
    /// The next frame puts the held tool down, as the chart does for a right-click on it.
    release_next: bool,
    /// The cursor the pointer rests on.
    cursor: CursorMode,
    reveal_all: bool,
    /// What is waiting to be placed by a click (a picture).
    pending: Option<crate::model::annotation::image_content::Content>,
    /// The picture that waits arrived by a drop or a paste: place it without a click.
    place_now: bool,
    /// A picture to put in place of a drawing's.
    replace: Option<(u64, crate::model::annotation::image_content::ImageContent)>,
    /// The mouse cursor icon the last frame asked for.
    icon: egui::CursorIcon,
    /// A floating panel over the chart, like a tool menu.
    cover: Option<Rect>,
}

/// A picture to place, as the Image tool would have it once one is chosen.
/// What a content tool is waiting to place: a card for the link tools, a picture for the rest.
fn sample_content(tool: Tool) -> crate::model::annotation::image_content::Content {
    use crate::model::annotation::link_card::{Link, LinkCard};
    let link = match tool {
        Tool::Post => "https://x.com/degenview/status/1750000000000000000",
        _ => return sample_picture(),
    };
    crate::model::annotation::image_content::Content::Link(LinkCard::new(
        Link::parse(link).unwrap(),
    ))
}

fn sample_picture() -> crate::model::annotation::image_content::Content {
    crate::model::annotation::image_content::Content::Image(
        crate::model::annotation::image_content::ImageContent::new(
            "a".repeat(64),
            "levels.png",
            [320, 200],
        ),
    )
}

impl Rig {
    fn new() -> Self {
        let ctx = egui::Context::default();
        let nodes = crate::ui::accessibility::AccessNodes::start(&ctx);
        let mut rig = Self {
            remove_requested: None,
            ctx,
            nodes,
            time: 0.0,
            layer: DrawingLayer::default(),
            data: candles(),
            scale: scale(false),
            drawings: Vec::new(),
            selected: Vec::new(),
            let_go: false,
            tool: Tool::Cursor,
            next_id: 1,
            magnet: MagnetMode::Off,
            keep_drawing: true,
            hide_all: false,
            timeframe: Timeframe::DAY_1,
            modifiers: Modifiers::NONE,
            sent_modifiers: Modifiers::NONE,
            focused: true,
            undo_steps: 0,
            escape_consumed: false,
            opened: None,
            style_clipboard: None,
            style_copied: None,
            defaults: HashMap::new(),
            templates: crate::model::drawings::template::TemplateBook::default(),
            template_save: None,
            selection_bar: SelectionBarPrefs::default(),
            selection_bar_moved: None,
            toolbar_pane: None,
            toolbar_plot: PLOT,
            toolbar_main_visible: true,
            plot: PLOT,
            toolbar_grid: PLOT,
            background_click: None,
            keys_blocked: false,
            price_step: None,
            release_next: false,
            cursor: CursorMode::Cross,
            reveal_all: false,
            pending: None,
            place_now: false,
            replace: None,
            icon: egui::CursorIcon::Default,
            cover: None,
        };
        // egui hit-tests against the previous frame's widgets.
        rig.settle();
        rig
    }

    /// A drawing is being placed.
    fn drafting(&self) -> bool {
        matches!(self.layer.gesture, Some(Gesture::Draft(_)))
    }

    fn with_tool(tool: Tool) -> Self {
        let mut rig = Self::new();
        rig.tool = tool;
        rig
    }

    fn proj(&self) -> Projection<'_> {
        projection_in(self.plot, &self.data, &self.scale)
    }

    fn px(&self, anchor: Anchor) -> Pos2 {
        self.proj().point(anchor)
    }

    fn frame(&mut self, mut events: Vec<Event>) {
        self.time += 0.1;
        if self.modifiers != self.sent_modifiers {
            events.insert(0, Event::ModifiersChanged(self.modifiers));
            self.sent_modifiers = self.modifiers;
        }
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 400.0))),
            time: Some(self.time),
            focused: self.focused,
            events,
            ..Default::default()
        };
        let mut frame = DrawingFrame::new(&self.drawings, self.tool, None, self.next_id)
            .with_selection(self.selected.clone())
            .with_view(self.timeframe, self.hide_all)
            .with_behavior(self.magnet, self.keep_drawing)
            .with_defaults(&self.defaults)
            .with_templates(&self.templates)
            .with_selection_bar(self.selection_bar)
            .with_selection_bar_area(self.toolbar_grid)
            .with_style_clipboard(self.style_clipboard)
            .with_pending_content(self.pending.clone())
            .with_picture_work(std::mem::take(&mut self.place_now), self.replace.take())
            .with_keys_blocked(self.keys_blocked)
            .with_price_step(self.price_step)
            .with_cursor(self.cursor);
        let (layer, data, scale, cover) = (&mut self.layer, &self.data, &self.scale, self.cover);
        let (toolbar_pane, toolbar_plot, toolbar_main_visible) = (
            self.toolbar_pane,
            self.toolbar_plot,
            self.toolbar_main_visible,
        );
        let plot = self.plot;
        let release = std::mem::take(&mut self.release_next);
        let output = self.ctx.run_ui(input, |ui| {
            if let Some(cover) = cover {
                egui::Area::new(egui::Id::unique("cover"))
                    .order(egui::Order::Foreground)
                    .fixed_pos(cover.min)
                    .show(ui.ctx(), |ui| ui.allocate_rect(cover, Sense::click()));
            }
            let response = ui.allocate_rect(plot, Sense::click_and_drag());
            let proj = projection_in(plot, data, scale);
            // As the card does: the measurement's Escape comes first.
            frame.escape_consumed |= layer.cancel_measure_on_escape(ui, &response);
            layer.update(ui, &response, &proj, &mut frame);
            if release {
                layer.release(&mut frame, &proj);
                frame.put_down = true;
            }
            layer.paint(&ui.painter().clone(), &proj, &frame);
            if let Some(pane) = toolbar_pane {
                let pane_proj = Projection {
                    plot: toolbar_plot,
                    pane: Some(pane),
                    ..projection_in(plot, data, scale)
                };
                let main = toolbar_main_visible.then_some(&proj);
                layer.overlay_with(ui, main, &[pane_proj], &mut frame);
            } else {
                layer.overlay(ui, &proj, &mut frame);
            }
        });
        self.icon = output.platform_output.cursor_icon;
        self.nodes.absorb(output);
        self.next_id = frame.next_id;
        if let Some(ids) = frame.remove_requested.take() {
            self.remove_requested = Some(ids);
        }
        if let Some(select) = frame.select.take() {
            self.let_go |= select.is_empty();
            self.selected = select;
        }
        self.escape_consumed |= frame.escape_consumed;
        if frame.put_down {
            self.tool = Tool::Cursor;
        }
        if frame.content_used {
            self.pending = None;
        }
        if frame.open_properties.is_some() {
            self.opened = frame.open_properties;
        }
        if frame.style_copied.is_some() {
            self.style_copied = frame.style_copied;
        }
        if let Some(request) = frame.template_save.take() {
            self.template_save = Some(request);
        }
        if let Some(moved) = frame.selection_bar_moved.take() {
            self.selection_bar = moved;
            self.selection_bar_moved = Some(moved);
        }
        self.background_click = self.background_click.or(frame.background_click);
        self.reveal_all |= frame.reveal_all;
        let commands = std::mem::take(&mut frame.commands);
        drop(frame);
        self.apply(commands);
    }

    /// Frames in which the card is not drawn (another tab is showing): the window keeps running
    /// and delivers `events`, but the layer is not updated.
    fn skip_frames(&mut self, events: Vec<Event>) {
        for (index, events) in std::iter::once(events)
            .chain(std::iter::repeat_n(Vec::new(), 2))
            .enumerate()
        {
            self.time += 0.1;
            let input = RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000.0, 400.0))),
                time: Some(self.time),
                focused: self.focused,
                events: if index == 0 { events } else { Vec::new() },
                ..Default::default()
            };
            let mut output = self.ctx.run_ui(input, |_ui| {});
            output.textures_delta.clear();
        }
    }

    /// What `ChartWorkspace::apply_drawing_commands` does, minus the undo stack's contents.
    fn apply(&mut self, commands: Vec<DrawingCommand>) {
        if crate::model::drawings::apply_commands(&mut self.drawings, commands) {
            self.undo_steps += 1;
        }
    }

    /// A point on the drawing's body that the floating toolbar does not cover.
    fn body(&mut self, id: u64) -> Pos2 {
        let screen = self.screen_of(id);
        let toolbar = self
            .ctx
            .memory(|memory| memory.area_rect(egui::Id::unique("drawing-toolbar")))
            .map(|rect| rect.expand(10.0));
        body_point(&screen, toolbar)
    }

    fn settle(&mut self) {
        for _ in 0..3 {
            self.frame(Vec::new());
        }
    }

    fn button(&self, at: Pos2, pressed: bool, button: PointerButton) -> Event {
        Event::PointerButton {
            pos: at,
            button,
            pressed,
            modifiers: self.modifiers,
        }
    }

    fn move_to(&mut self, at: Pos2) {
        self.frame(vec![Event::PointerMoved(at)]);
    }

    fn press(&mut self, at: Pos2) {
        let event = self.button(at, true, PointerButton::Primary);
        self.frame(vec![event]);
    }

    fn release(&mut self, at: Pos2) {
        let event = self.button(at, false, PointerButton::Primary);
        self.frame(vec![event]);
    }

    fn click(&mut self, at: Pos2) {
        self.move_to(at);
        self.press(at);
        self.release(at);
    }

    fn double_click(&mut self, at: Pos2) {
        self.click(at);
        self.press(at);
        self.release(at);
    }

    fn right_click(&mut self, at: Pos2) {
        self.move_to(at);
        let down = self.button(at, true, PointerButton::Secondary);
        self.frame(vec![down]);
        let up = self.button(at, false, PointerButton::Secondary);
        self.frame(vec![up]);
    }

    fn middle_click(&mut self, at: Pos2) {
        self.move_to(at);
        let down = self.button(at, true, PointerButton::Middle);
        self.frame(vec![down]);
        let up = self.button(at, false, PointerButton::Middle);
        self.frame(vec![up]);
    }

    /// What the chart does for a right-click on the plot or a pane while a tool is held.
    fn put_down(&mut self) {
        self.release_next = true;
        self.frame(Vec::new());
    }

    /// A press, a path of moves, a release.
    fn drag_path(&mut self, path: &[Pos2]) {
        self.move_to(path[0]);
        self.press(path[0]);
        for point in &path[1..] {
            self.move_to(*point);
        }
        self.release(*path.last().unwrap());
    }

    fn drag(&mut self, from: Pos2, to: Pos2) {
        let delta = to - from;
        let steps = ((delta.length() / 10.0).ceil() as usize).max(2);
        let path: Vec<Pos2> = (0..=steps)
            .map(|step| from + delta * (step as f32 / steps as f32))
            .collect();
        self.drag_path(&path);
    }

    fn key(&mut self, key: Key) {
        let modifiers = self.modifiers;
        let event = |pressed| Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers,
        };
        self.frame(vec![event(true)]);
        self.frame(vec![event(false)]);
    }

    fn screen_of(&mut self, id: u64) -> Arc<Screen> {
        let drawing = self.drawings.iter().find(|d| d.id() == id).unwrap().clone();
        let proj = projection(&self.data, &self.scale);
        self.layer.screen(&drawing, &proj).expect("screen shape")
    }

    fn last(&self) -> &Drawing {
        self.drawings.last().expect("a drawing")
    }

    /// The gesture that places `tool` with `POINTS`, by clicks.
    fn place(&mut self, tool: Tool) {
        let before = self.drawings.len();
        self.tool = tool;
        if tool.caps().has(Caps::CONTENT) {
            self.pending = Some(sample_content(tool));
        }
        match tool.spec().placement {
            Placement::Freehand => {
                let path = [POINTS[0], pos2(260.0, 150.0), pos2(330.0, 190.0), POINTS[1]];
                self.drag_path(&path);
            }
            Placement::Single => self.click(POINTS[0]),
            Placement::Points(count) => {
                for point in &POINTS[..usize::from(count)] {
                    self.click(*point);
                }
            }
            Placement::Open { .. } => {
                for point in &POINTS[..3] {
                    self.click(*point);
                }
                self.double_click(POINTS[3]);
            }
        }
        // A tool that is nothing without its text is added once its text is typed and kept.
        if tool.caps().has(Caps::TEXT_FIRST) {
            assert!(self.layer.is_editing_text(), "{tool:?} opens its editor");
            assert_eq!(self.drawings.len(), before, "{tool:?} waits for its text");
            self.settle();
            self.frame(vec![Event::Text("a note".to_owned())]);
            self.key(Key::Enter);
            self.settle();
        }
        // A table starts editing its first cell: leave it, and let go of the cell, so the table
        // is a plain selected drawing like the rest.
        if tool.caps().has(Caps::TABLE) {
            self.settle();
            assert!(
                self.layer.is_editing_text(),
                "{tool:?} edits its first cell"
            );
            self.key(Key::Escape);
            self.settle();
            self.key(Key::Escape);
            self.settle();
            assert!(!self.layer.is_editing_text() && self.layer.table_cell.is_none());
        }
    }
}

/// A point on the shape's body that is inside the plot and clear of every handle: along a
/// stroke, or inside a solid.
fn body_point(screen: &Screen, avoid: Option<Rect>) -> Pos2 {
    let usable = |point: Pos2| {
        PLOT.shrink(6.0).contains(point)
            && avoid.is_none_or(|rect| !rect.contains(point))
            && screen
                .handles
                .iter()
                .all(|handle| handle.pos.distance(point) > 14.0)
    };
    let along = |path: &Vec<Pos2>| {
        let count = path.len() - 1;
        (0..count)
            .flat_map(|step| {
                let index = (count / 3 + step) % count;
                [0.3, 0.5, 0.7].map(|t| path[index].lerp(path[index + 1], t))
            })
            .find(|point| usable(*point))
    };
    if let Some(point) = screen
        .lines
        .iter()
        .chain(screen.styled.iter().map(|styled| &styled.path))
        .filter(|path| path.len() >= 2)
        .find_map(along)
    {
        return point;
    }
    // A table's borders resize its rows and columns: its body is the inside of a cell.
    if !screen.dividers.is_empty() {
        let rect = screen.hit[0];
        for (fx, fy) in [(0.3, 0.3), (0.5, 0.5), (0.7, 0.3), (0.3, 0.7), (0.7, 0.7)] {
            let point = rect.min + rect.size() * vec2(fx, fy);
            if usable(point) && screen.divider_at(point, 8.0).is_none() {
                return point;
            }
        }
    }
    for path in screen.outlines.iter().chain(&screen.frames) {
        let mut closed = path.clone();
        closed.push(path[0]);
        if let Some(point) = along(&closed) {
            return point;
        }
    }
    // A picture has nothing but its rectangle: a point inside it, off its handles.
    if screen.solids.is_empty()
        && let Some(rect) = screen.hit.first()
    {
        for (fx, fy) in [(0.5, 0.5), (0.3, 0.3), (0.7, 0.7), (0.3, 0.7), (0.7, 0.3)] {
            let point = rect.min + rect.size() * vec2(fx, fy);
            if usable(point) {
                return point;
            }
        }
    }
    let solid = &screen.solids[0];
    let centroid = solid
        .iter()
        .fold(Pos2::ZERO, |sum, point| sum + point.to_vec2())
        / solid.len() as f32;
    let centre_line = solid[0].lerp(solid[3], 0.5);
    [centroid, centre_line]
        .into_iter()
        .find(|point| geo::polygon_contains(solid, *point))
        .unwrap_or(centroid)
}

// MARK: Every tool, whole lifecycle

#[test]
fn every_tool_is_placed_with_one_gesture_and_one_undo_step() {
    for tool in Tool::GROUPED {
        let mut rig = Rig::new();
        rig.place(tool);
        assert_eq!(rig.drawings.len(), 1, "{tool:?} did not commit");
        assert_eq!(rig.last().tool(), Some(tool));
        assert_eq!(rig.undo_steps, 1, "{tool:?}: one gesture, one step");
        assert_eq!(
            rig.selected,
            vec![rig.last().id()],
            "{tool:?} selects what it made"
        );
        assert!(
            rig.layer.gesture.is_none(),
            "{tool:?} left a gesture behind"
        );
        assert!(!rig.layer.claims_drag());
        // A picture is chosen each time, so its tool does not stay armed.
        let expected = if tool.caps().has(Caps::CONTENT) {
            Tool::Cursor
        } else {
            tool
        };
        assert_eq!(rig.tool, expected, "keep drawing stays on the tool");
    }
}

#[test]
fn the_legacy_tools_still_place_as_before() {
    for tool in [Tool::TrendLine, Tool::FibRetracement, Tool::Ruler] {
        let mut rig = Rig::with_tool(tool);
        rig.click(POINTS[0]);
        assert!(rig.drafting(), "{tool:?} waits for its second click");
        assert!(
            !rig.layer.claims_drag(),
            "{tool:?}: and holds nothing meanwhile"
        );
        rig.click(POINTS[1]);
        assert_eq!(rig.drawings.len(), 1, "{tool:?}");
        assert_eq!(rig.last().tool(), Some(tool));
        // A drag places both ends at once.
        let mut dragged = Rig::with_tool(tool);
        dragged.drag(POINTS[0], POINTS[2]);
        assert_eq!(dragged.drawings.len(), 1, "{tool:?} by drag");
        assert!(dragged.layer.gesture.is_none());
    }
}

#[test]
fn the_ruler_stays_out_of_the_undo_history() {
    let mut rig = Rig::with_tool(Tool::Ruler);
    rig.click(POINTS[0]);
    rig.click(POINTS[1]);
    assert_eq!(rig.drawings.len(), 1);
    assert_eq!(rig.undo_steps, 0);
}

#[test]
fn a_two_point_shape_can_also_be_dragged_out() {
    for tool in [
        Tool::Rectangle,
        Tool::Ellipse,
        Tool::Circle,
        Tool::Arrow,
        Tool::ArrowMarker,
    ] {
        let mut rig = Rig::with_tool(tool);
        rig.drag(POINTS[0], POINTS[2]);
        assert_eq!(rig.drawings.len(), 1, "{tool:?}");
        assert_eq!(rig.undo_steps, 1);
    }
    // Three-point shapes take the first two by drag and the third by click.
    for tool in [
        Tool::Triangle,
        Tool::Arc,
        Tool::Curve,
        Tool::RotatedRectangle,
    ] {
        let mut rig = Rig::with_tool(tool);
        rig.drag(POINTS[0], POINTS[2]);
        assert_eq!(
            rig.drawings.len(),
            0,
            "{tool:?} is not done after two anchors"
        );
        assert!(rig.drafting());
        rig.click(POINTS[1]);
        assert_eq!(rig.drawings.len(), 1, "{tool:?}");
        assert_eq!(rig.undo_steps, 1);
    }
    let mut double = Rig::with_tool(Tool::DoubleCurve);
    double.drag(POINTS[0], POINTS[2]);
    double.click(POINTS[1]);
    assert!(double.drawings.is_empty());
    double.click(POINTS[3]);
    assert_eq!(double.drawings.len(), 1);
}

#[test]
fn escape_cancels_an_unfinished_drawing_without_an_undo_entry() {
    for tool in Tool::GROUPED {
        let placement = tool.spec().placement;
        if matches!(placement, Placement::Freehand | Placement::Single) {
            continue;
        }
        let mut rig = Rig::with_tool(tool);
        rig.click(POINTS[0]);
        assert!(rig.drafting(), "{tool:?} is waiting");
        rig.move_to(POINTS[1]);
        rig.key(Key::Escape);
        assert!(rig.layer.gesture.is_none(), "{tool:?}");
        assert!(rig.escape_consumed, "{tool:?} spends the key");
        assert!(rig.drawings.is_empty());
        assert_eq!(rig.undo_steps, 0, "{tool:?}: a cancelled draft is no edit");
        assert_eq!(rig.tool, tool, "the tool stays armed");
    }
}

#[test]
fn switching_tools_abandons_the_draft() {
    let mut rig = Rig::with_tool(Tool::Rectangle);
    rig.click(POINTS[0]);
    assert!(rig.drafting());
    rig.tool = Tool::Triangle;
    rig.move_to(POINTS[1]);
    assert!(rig.layer.gesture.is_none());
    rig.tool = Tool::Cursor;
    rig.settle();
    assert!(rig.drawings.is_empty() && rig.undo_steps == 0);
}

#[test]
fn losing_focus_or_the_card_being_unseen_abandons_the_gesture() {
    let mut rig = Rig::with_tool(Tool::Arc);
    rig.click(POINTS[0]);
    assert!(rig.drafting());
    rig.focused = false;
    rig.frame(Vec::new());
    assert!(rig.layer.gesture.is_none(), "focus loss");
    rig.focused = true;
    rig.settle();

    rig.click(POINTS[0]);
    assert!(rig.drafting());
    // Frames pass without this card running (another tab is showing).
    for _ in 0..3 {
        let _ = rig.ctx.run_ui(RawInput::default(), |_| {});
    }
    rig.frame(Vec::new());
    assert!(rig.layer.gesture.is_none(), "unseen card");
    assert!(rig.drawings.is_empty() && rig.undo_steps == 0);
}

#[test]
fn a_right_button_drag_never_starts_a_drawing() {
    let mut rig = Rig::with_tool(Tool::Rectangle);
    rig.move_to(POINTS[0]);
    let down = rig.button(POINTS[0], true, PointerButton::Secondary);
    rig.frame(vec![down]);
    rig.move_to(POINTS[1]);
    rig.move_to(POINTS[2]);
    let up = rig.button(POINTS[2], false, PointerButton::Secondary);
    rig.frame(vec![up]);
    assert!(rig.layer.gesture.is_none());
    assert!(rig.drawings.is_empty());
}

#[test]
fn keep_drawing_off_returns_to_the_crosshair_after_each_drawing() {
    // Every tool, since this is what a tool does unless Keep drawing is turned on.
    for tool in Tool::GROUPED {
        let mut rig = Rig::new();
        rig.keep_drawing = false;
        rig.place(tool);
        assert_eq!(rig.drawings.len(), 1, "{tool:?}");
        assert_eq!(rig.tool, Tool::Cursor, "{tool:?} disarms");
    }
}

#[test]
fn keep_drawing_off_ends_a_ruler_at_the_next_press() {
    for by_drag in [false, true] {
        let mut rig = Rig::with_tool(Tool::Ruler);
        rig.keep_drawing = false;
        rig.click(POINTS[0]);
        rig.click(POINTS[1]);
        // The measurement stays up to be read.
        assert_eq!(rig.tool, Tool::Ruler);
        assert_eq!(rig.drawings.len(), 1);
        if by_drag {
            rig.drag(POINTS[2], POINTS[3]);
        } else {
            rig.click(POINTS[2]);
        }
        assert_eq!(rig.tool, Tool::Cursor, "by_drag: {by_drag}");
        assert!(rig.layer.gesture.is_none(), "by_drag: {by_drag}");
        assert_eq!(rig.undo_steps, 0);
    }
}

#[test]
fn keep_drawing_on_replaces_the_ruler_at_the_next_press() {
    for by_drag in [false, true] {
        let mut rig = Rig::with_tool(Tool::TrendLine);
        rig.click(POINTS[0]);
        rig.click(POINTS[3]);
        let line = rig.last().id();
        let steps = rig.undo_steps;
        rig.tool = Tool::Ruler;
        rig.click(POINTS[0]);
        rig.click(POINTS[1]);
        let first = rig.last().id();
        assert_eq!(rig.drawings.len(), 2, "by_drag: {by_drag}");
        if by_drag {
            rig.drag(POINTS[2], POINTS[3]);
        } else {
            rig.click(POINTS[2]);
            assert!(rig.drafting(), "the click began a measurement");
            assert_eq!(rig.drawings.len(), 1, "and took the last one off");
            rig.click(POINTS[3]);
        }
        // The new measurement stands alone; what is a drawing stays, and nothing is undoable.
        assert_eq!(rig.tool, Tool::Ruler, "by_drag: {by_drag}");
        let ids: Vec<u64> = rig.drawings.iter().map(Drawing::id).collect();
        assert_eq!(ids.len(), 2, "by_drag: {by_drag}");
        assert!(ids.contains(&line) && !ids.contains(&first), "{ids:?}");
        assert!(rig.last().is_ruler());
        assert_eq!(rig.undo_steps, steps);
    }
}

#[test]
fn every_placed_tool_can_be_selected_moved_and_deleted() {
    for tool in Tool::GROUPED {
        let mut rig = Rig::new();
        rig.place(tool);
        let id = rig.last().id();
        rig.tool = Tool::Cursor;
        rig.selected.clear();
        let before = rig.last().anchors();
        let steps = rig.undo_steps;
        let at = rig.body(id);

        rig.click(at);
        assert_eq!(
            rig.selected,
            vec![id],
            "{tool:?} is not selectable at {at:?}"
        );
        // Clicking empty space clears the selection. The top right corner is empty for most
        // tools (a pitchfork's bands run on to the bottom right); a time zone's lines cross the
        // whole plot, so another corner is tried when a line is there.
        let cleared = [
            pos2(940.0, 30.0),
            pos2(930.0, 385.0),
            pos2(60.0, 385.0),
            pos2(60.0, 30.0),
        ]
        .into_iter()
        .any(|empty| {
            rig.click(empty);
            let cleared = rig.selected.is_empty();
            if !cleared {
                rig.click(at);
            }
            cleared
        });
        assert!(cleared, "{tool:?}");
        rig.click(at);
        // Selecting floats the toolbar over the shape: grab it where the toolbar is not.
        let at = rig.body(id);

        // Drag the body: every anchor moves, in one step.
        rig.drag(at, at + vec2(100.0, 25.0));
        assert_eq!(rig.undo_steps, steps + 1, "{tool:?} move is one step");
        let after = rig.last().anchors();
        assert_eq!(after.len(), before.len());
        assert!(after != before, "{tool:?} did not move");
        for (old, new) in before.iter().zip(&after) {
            assert!(
                new.time_ms != old.time_ms || new.price != old.price,
                "{tool:?}"
            );
        }

        // Delete removes it, in one step. (With a table's cell selected it clears the cell, so the
        // cell is let go of first.)
        if rig.layer.table_cell.is_some() {
            rig.key(Key::Escape);
        }
        rig.key(Key::Delete);
        assert!(rig.drawings.is_empty(), "{tool:?}");
        assert_eq!(rig.undo_steps, steps + 2);
    }
}

#[test]
fn every_handle_of_every_tool_reshapes_it() {
    for tool in Tool::GROUPED {
        let mut rig = Rig::new();
        rig.place(tool);
        let id = rig.last().id();
        rig.tool = Tool::Cursor;
        rig.selected = vec![id];
        rig.settle();
        let handle_count = |rig: &mut Rig| {
            rig.screen_of(id)
                .handles
                .iter()
                .filter(|spot| !matches!(spot.part, Part::Body))
                .count()
        };
        let count = handle_count(&mut rig);
        if matches!(tool, Tool::Brush | Tool::Highlighter) {
            assert_eq!(count, 0, "a stroke has no handles");
            continue;
        }
        assert!(count > 0, "{tool:?} offers no handle");
        for index in 0..count {
            // The shape changes under each drag, so its handles are read afresh.
            let (part, pos) = rig
                .screen_of(id)
                .handles
                .iter()
                .filter(|spot| !matches!(spot.part, Part::Body))
                .map(|spot| (spot.part, spot.pos))
                .nth(index)
                .unwrap();
            // A handle that sits off the plot (a channel's second edge, with this test's wide
            // third click) cannot be pressed.
            if !PLOT.contains(pos) {
                continue;
            }
            let before = rig.last().clone();
            let steps = rig.undo_steps;
            // Away from the other handles, inside the plot. A fixed square's side is whole bars,
            // so its corner is taken further.
            let reach = match tool {
                Tool::GannSquareFixed => vec2(130.0, 130.0),
                _ => vec2(60.0, 12.0),
            };
            let to = if pos.x < 700.0 {
                pos + reach
            } else {
                pos - reach
            };
            rig.drag(pos, to);
            assert_eq!(rig.undo_steps, steps + 1, "{tool:?} {part:?}");
            assert!(*rig.last() != before, "{tool:?} {part:?} changed nothing");
            assert_eq!(rig.last().tool(), before.tool());
            assert_eq!(rig.last().id(), id);
            rig.selected = vec![id];
            rig.settle();
        }
    }
}

#[test]
fn a_locked_drawing_selects_but_does_not_move() {
    let mut rig = Rig::new();
    rig.place(Tool::Rectangle);
    let id = rig.last().id();
    let mut locked = rig.last().clone();
    locked.set_locked(true);
    rig.drawings[0] = locked;
    rig.tool = Tool::Cursor;
    let at = rig.body(id);
    let steps = rig.undo_steps;
    rig.drag(at, at + vec2(50.0, 30.0));
    assert_eq!(rig.selected, vec![id]);
    assert_eq!(rig.undo_steps, steps, "no edit");
    rig.key(Key::Delete);
    assert_eq!(rig.drawings.len(), 1, "a locked drawing is not deleted");
}

#[test]
fn hidden_and_out_of_timeframe_drawings_are_neither_drawn_nor_picked() {
    let mut rig = Rig::new();
    rig.place(Tool::Rectangle);
    let id = rig.last().id();
    rig.tool = Tool::Cursor;
    let at = rig.body(id);
    rig.selected.clear();

    rig.hide_all = true;
    rig.click(at);
    assert!(rig.selected.is_empty(), "hide all");
    rig.hide_all = false;

    let mut hidden = rig.last().clone();
    hidden.set_hidden(true);
    rig.drawings[0] = hidden;
    rig.click(at);
    assert!(rig.selected.is_empty(), "hidden");

    let mut weekly = rig.last().clone();
    weekly.set_hidden(false);
    weekly.set_visibility(Visibility::ALL.with_row(VisibilityRow::Days, false));
    rig.drawings[0] = weekly;
    rig.click(at);
    assert!(rig.selected.is_empty(), "not shown on this timeframe");
    rig.timeframe = Timeframe::WEEK_1;
    rig.click(at);
    assert_eq!(rig.selected, vec![id]);
    // Nothing was rewritten along the way.
    assert_eq!(rig.undo_steps, 1);
}

#[test]
fn command_click_builds_a_selection_that_moves_together_in_one_step() {
    let mut rig = Rig::new();
    rig.place(Tool::Rectangle);
    rig.place(Tool::Triangle);
    // Place them apart: the second used the same points, so move it first.
    let (first, second) = (rig.drawings[0].id(), rig.drawings[1].id());
    rig.tool = Tool::Cursor;
    rig.selected = vec![second];
    let at = rig.body(second);
    rig.drag(at, at + vec2(0.0, 40.0));
    rig.selected.clear();
    let steps = rig.undo_steps;

    let a = rig.body(first);
    let b = rig.body(second);
    rig.click(a);
    rig.modifiers = Modifiers::COMMAND;
    rig.click(b);
    rig.modifiers = Modifiers::NONE;
    assert_eq!(rig.selected.len(), 2, "{:?}", rig.selected);
    let before: Vec<_> = rig.drawings.iter().map(Drawing::anchors).collect();
    rig.drag(b, b + vec2(100.0, 0.0));
    assert_eq!(rig.undo_steps, steps + 1, "moving a selection is one step");
    for (index, old) in before.iter().enumerate() {
        assert!(
            &rig.drawings[index].anchors() != old,
            "drawing {index} did not move"
        );
    }
    // Command-click again removes one from the selection.
    rig.modifiers = Modifiers::COMMAND;
    let b = rig.body(second);
    rig.click(b);
    rig.modifiers = Modifiers::NONE;
    assert_eq!(rig.selected, vec![first]);
}

#[test]
fn double_clicking_a_drawing_asks_for_its_properties() {
    let mut rig = Rig::new();
    rig.place(Tool::Ellipse);
    let id = rig.last().id();
    rig.tool = Tool::Cursor;
    let at = rig.body(id);
    rig.double_click(at);
    assert_eq!(rig.opened, Some(id));
    // Enter does the same for the selection.
    rig.opened = None;
    rig.key(Key::Enter);
    assert_eq!(rig.opened, Some(id));
}

// MARK: Open shapes

#[test]
fn a_path_finishes_on_double_click_enter_escape_or_not_at_all() {
    // Double-click: four vertices, not five.
    let mut rig = Rig::new();
    rig.place(Tool::Path);
    assert_eq!(rig.last().anchors().len(), 4);

    // Enter.
    let mut enter = Rig::with_tool(Tool::Path);
    for point in &POINTS[..3] {
        enter.click(*point);
    }
    assert!(enter.drawings.is_empty());
    enter.move_to(pos2(300.0, 300.0));
    enter.key(Key::Enter);
    assert_eq!(enter.drawings.len(), 1);
    assert_eq!(enter.last().anchors().len(), 3);

    // Escape with something to show finishes it; with a single vertex it abandons it.
    let mut escape = Rig::with_tool(Tool::Path);
    escape.click(POINTS[0]);
    escape.click(POINTS[1]);
    escape.key(Key::Escape);
    assert_eq!(escape.drawings.len(), 1);
    assert!(escape.escape_consumed);
    let mut lone = Rig::with_tool(Tool::Path);
    lone.click(POINTS[0]);
    lone.key(Key::Escape);
    assert!(lone.drawings.is_empty());
    assert_eq!(lone.undo_steps, 0);
}

#[test]
fn backspace_takes_back_the_last_vertex() {
    let mut rig = Rig::with_tool(Tool::Path);
    for point in &POINTS[..3] {
        rig.click(*point);
    }
    rig.key(Key::Backspace);
    rig.move_to(pos2(300.0, 300.0));
    rig.key(Key::Enter);
    assert_eq!(rig.last().anchors().len(), 2);
    let mut empty = Rig::with_tool(Tool::Polyline);
    empty.click(POINTS[0]);
    empty.key(Key::Backspace);
    assert!(empty.layer.gesture.is_none());
}

#[test]
fn backspace_takes_back_the_last_pivot_of_a_pattern_and_putting_the_tool_down_abandons_it() {
    // Five pivots of an XABCD: two taken back leave the draft waiting for the fourth.
    let mut rig = Rig::with_tool(Tool::XabcdPattern);
    for point in &POINTS[..4] {
        rig.click(*point);
    }
    let placed = |rig: &Rig| match &rig.layer.gesture {
        Some(Gesture::Draft(draft)) => draft.placed.len(),
        _ => 0,
    };
    assert_eq!(placed(&rig), 4);
    rig.key(Key::Backspace);
    rig.key(Key::Backspace);
    assert_eq!(placed(&rig), 2);
    // Placing again carries on from there and still makes one drawing, in one undo step.
    for point in &POINTS[2..5] {
        rig.click(*point);
    }
    assert_eq!(rig.drawings.len(), 1);
    assert_eq!(rig.drawings[0].anchors().len(), 5);
    assert_eq!(rig.undo_steps, 1);
    // Taking back the only pivot leaves nothing to draw.
    let mut lone = Rig::with_tool(Tool::HeadAndShoulders);
    lone.click(POINTS[0]);
    lone.key(Key::Backspace);
    assert!(lone.layer.gesture.is_none());

    // Putting the tool down abandons a half-placed pattern: no drawing, no undo step, no menu.
    let mut abandoned = Rig::with_tool(Tool::ThreeDrivesPattern);
    for point in &POINTS[..3] {
        abandoned.click(*point);
    }
    abandoned.put_down();
    assert_eq!(abandoned.tool, Tool::Cursor);
    assert!(abandoned.layer.gesture.is_none());
    assert!(abandoned.drawings.is_empty());
    assert_eq!(abandoned.undo_steps, 0);
    assert!(abandoned.layer.menu.is_none());
    // And it is a fresh start: armed again, the next click is a first pivot.
    abandoned.tool = Tool::ThreeDrivesPattern;
    abandoned.click(POINTS[0]);
    assert_eq!(placed(&abandoned), 1);
}

#[test]
fn a_polyline_closes_on_its_first_vertex_and_putting_the_tool_down_leaves_it_open() {
    let mut closed = Rig::with_tool(Tool::Polyline);
    for point in &POINTS[..3] {
        closed.click(*point);
    }
    closed.click(POINTS[0] + vec2(3.0, 2.0));
    let Some(Geometry::Polyline {
        closed: is_closed,
        points,
    }) = closed.last().geometry().cloned()
    else {
        panic!("polyline");
    };
    assert!(is_closed);
    assert_eq!(points.len(), 3, "the closing click adds no vertex");

    let mut open = Rig::with_tool(Tool::Polyline);
    for point in &POINTS[..3] {
        open.click(*point);
    }
    open.put_down();
    let Some(Geometry::Polyline {
        closed: is_closed, ..
    }) = open.last().geometry().cloned()
    else {
        panic!("polyline");
    };
    assert!(!is_closed);
    // A path never closes on its first vertex.
    let mut path = Rig::with_tool(Tool::Path);
    for point in &POINTS[..3] {
        path.click(*point);
    }
    path.click(POINTS[0]);
    assert!(path.drawings.is_empty(), "the click added a vertex instead");
}

#[test]
fn a_path_stops_collecting_at_the_vertex_limit() {
    let mut rig = Rig::with_tool(Tool::Path);
    let spot = |index: usize| {
        pos2(
            100.0 + (index % 800) as f32,
            100.0 + (index / 800) as f32 * 7.0,
        )
    };
    rig.click(spot(0));
    // Fill the draft directly: a click per vertex would take thousands of frames.
    if let Some(Gesture::Draft(draft)) = &mut rig.layer.gesture {
        let proj = projection(&rig.data, &rig.scale);
        draft.placed = (0..MAX_POINTS - 1).map(|i| proj.anchor(spot(i))).collect();
    }
    rig.click(pos2(900.0, 390.0));
    assert_eq!(rig.drawings.len(), 1);
    assert!(rig.last().anchors().len() <= MAX_POINTS);
}

// MARK: Bars

/// The anchor in the middle of bar `index` of the rig's minute bars, 100 px each.
fn on_bar(anchor: Anchor, index: i64) {
    assert_eq!(anchor.time_ms, index * 60_000, "{anchor:?}");
}

#[test]
fn a_point_lands_on_the_bar_under_the_pointer_and_keeps_the_pointers_price() {
    let mut rig = Rig::with_tool(Tool::TrendLine);
    // Anywhere in a bar's slot, past the newest of the ten bars too.
    rig.click(pos2(203.0, 200.0));
    rig.click(pos2(1297.0 - 300.0, 110.0));
    let anchors = rig.last().anchors();
    on_bar(anchors[0], 2);
    on_bar(anchors[1], 9);
    assert!((anchors[0].price - rig.scale.price(200.0)).abs() < 1e-6);

    // A dragged end steps to the bar under the pointer.
    rig.tool = Tool::Cursor;
    rig.settle();
    let end = rig.px(anchors[0]);
    rig.drag(end, pos2(490.0, 300.0));
    on_bar(rig.last().anchors()[0], 4);
    on_bar(rig.last().anchors()[1], 9);
}

#[test]
fn a_drawing_moves_by_the_bars_the_pointer_crosses_and_stays_on_them() {
    let mut rig = Rig::with_tool(Tool::TrendLine);
    rig.click(POINTS[0]);
    rig.click(POINTS[1]);
    rig.tool = Tool::Cursor;
    rig.selected = vec![rig.last().id()];
    rig.settle();
    let grab = rig
        .px(rig.last().anchors()[0])
        .lerp(rig.px(rig.last().anchors()[1]), 0.5);
    // Within the slot it was grabbed in: only up and down.
    rig.drag(grab, grab + vec2(30.0, 40.0));
    on_bar(rig.last().anchors()[0], 2);
    on_bar(rig.last().anchors()[1], 4);
    // Into the next slot: one bar.
    rig.settle();
    let (a, b) = (
        rig.px(rig.last().anchors()[0]),
        rig.px(rig.last().anchors()[1]),
    );
    let grab = a.lerp(b, (380.0 - a.x) / (b.x - a.x));
    rig.drag(grab, grab + vec2(40.0, 0.0));
    on_bar(rig.last().anchors()[0], 3);
    on_bar(rig.last().anchors()[1], 5);
}

/// Presses just left of the edge between two bars' slots, strays far enough to be a drag and
/// lets go 3 px from the press, across the edge.
fn wobble_across_a_bar_edge(rig: &mut Rig) {
    let press = pos2(298.0, 200.0);
    let release = pos2(301.0, 200.0);
    rig.move_to(press);
    rig.press(press);
    rig.move_to(pos2(330.0, 200.0));
    rig.move_to(release);
    rig.release(release);
}

#[test]
fn a_wobble_onto_the_next_bar_leaves_the_line_waiting_for_its_second_point() {
    let mut rig = Rig::with_tool(Tool::TrendLine);
    wobble_across_a_bar_edge(&mut rig);
    assert!(rig.drafting());
    assert!(rig.drawings.is_empty(), "{:?}", rig.drawings);
    rig.click(POINTS[1]);
    let anchors = rig.last().anchors();
    on_bar(anchors[0], 2);
    on_bar(anchors[1], 4);
}

// MARK: Shift, magnet and freehand

/// A short drag or second click and a corner dragged onto the other one's bar all keep a bar of
/// width: the next one over, or the one on the other side at the plot's edge.
#[test]
fn a_shape_held_wide_is_never_narrower_than_a_bar() {
    let size = |rig: &Rig| {
        let anchors = rig.last().anchors();
        let delta = rig.px(anchors[1]) - rig.px(anchors[0]);
        (delta.x.round(), delta.y.abs().round())
    };
    for (from, by, width) in [
        (pos2(450.0, 200.0), vec2(20.0, 30.0), 100.0),
        (pos2(450.0, 200.0), vec2(-20.0, 30.0), -100.0),
        (pos2(950.0, 200.0), vec2(20.0, 30.0), -100.0),
    ] {
        let mut dragged = Rig::with_tool(Tool::GannSquareFixed);
        dragged.drag(from, from + by);
        let mut clicked = Rig::with_tool(Tool::GannSquareFixed);
        clicked.click(from);
        clicked.click(from + by);
        for rig in [dragged, clicked] {
            assert_eq!(size(&rig), (width, 100.0), "{by:?} from {from:?}");
        }
    }

    // The far corner of a square two bars wide, taken back onto its first corner's bar.
    for (to, width) in [(pos2(470.0, 230.0), 100.0), (pos2(430.0, 230.0), -100.0)] {
        let mut rig = Rig::with_tool(Tool::GannSquareFixed);
        rig.click(pos2(450.0, 200.0));
        rig.click(pos2(650.0, 250.0));
        rig.tool = Tool::Cursor;
        rig.selected = vec![rig.last().id()];
        rig.settle();
        let corner = rig.px(rig.last().anchors()[1]);
        rig.drag(corner, to);
        assert_eq!(size(&rig), (width, 100.0), "corner to {to:?}");
    }

    // A line held to 45 degrees keeps its angle.
    let mut line = Rig::with_tool(Tool::TrendLine);
    line.modifiers = Modifiers::SHIFT;
    line.drag(pos2(450.0, 200.0), pos2(470.0, 220.0));
    assert_eq!(size(&line), (100.0, 100.0));
}

#[test]
fn shift_squares_a_rectangle_and_circles_an_ellipse_and_levels_a_line() {
    for tool in [Tool::Rectangle, Tool::Ellipse] {
        let mut rig = Rig::with_tool(tool);
        rig.modifiers = Modifiers::SHIFT;
        rig.click(POINTS[0]);
        // Wider than tall by the pointer: the square takes the width, two bars of it.
        rig.click(pos2(450.0, 160.0));
        let anchors = rig.last().anchors();
        let (a, b) = (rig.px(anchors[0]), rig.px(anchors[1]));
        let size = b - a;
        assert!(
            (size.x.abs() - size.y.abs()).abs() < 1.0,
            "{tool:?} {size:?}"
        );
    }
    // A diagonal stays 45 degrees where its end moves onto a bar.
    let mut diagonal = Rig::with_tool(Tool::TrendLine);
    diagonal.modifiers = Modifiers::SHIFT;
    diagonal.click(POINTS[0]);
    diagonal.click(POINTS[0] + vec2(230.0, 200.0));
    let anchors = diagonal.last().anchors();
    let delta = diagonal.px(anchors[1]) - diagonal.px(anchors[0]);
    assert!(
        delta.x > 50.0 && (delta.x - delta.y).abs() < 1.0,
        "{delta:?}"
    );
    let mut line = Rig::with_tool(Tool::Arrow);
    line.modifiers = Modifiers::SHIFT;
    line.click(POINTS[0]);
    line.click(pos2(500.0, 215.0));
    let anchors = line.last().anchors();
    let delta = line.px(anchors[1]) - line.px(anchors[0]);
    assert!(delta.y.abs() < 1.0, "the line snapped level: {delta:?}");
}

#[test]
fn the_magnet_snaps_placed_anchors_but_not_brush_samples() {
    let mut rig = Rig::with_tool(Tool::Arrow);
    rig.magnet = MagnetMode::Strong;
    rig.click(pos2(255.0, rig.scale.y(108.0)));
    rig.click(pos2(555.0, rig.scale.y(92.0)));
    let anchors = rig.last().anchors();
    assert_eq!((anchors[0].time_ms, anchors[0].price), (120_000, 110.0));
    assert_eq!((anchors[1].time_ms, anchors[1].price), (300_000, 90.0));

    // The boost key snaps to the bar's price while it is held, from a setting of off: the first
    // click is a pixel over the weak magnet's 20 px reach, and lands on the high all the same.
    let mut boosted = Rig::with_tool(Tool::Arrow);
    boosted.magnet = MagnetMode::Off;
    boosted.modifiers = Modifiers::COMMAND;
    boosted.click(pos2(255.0, boosted.scale.y(108.0) + 1.0));
    boosted.click(pos2(555.0, boosted.scale.y(92.0)));
    let snapped = boosted.last().anchors();
    assert_eq!(
        (
            (snapped[0].time_ms, snapped[0].price),
            (snapped[1].time_ms, snapped[1].price)
        ),
        ((120_000, 110.0), (300_000, 90.0))
    );

    // A freehand stroke takes no price from the magnet.
    let mut brush = Rig::with_tool(Tool::Brush);
    brush.magnet = MagnetMode::Strong;
    brush.drag_path(&[pos2(220.0, 133.0), pos2(260.0, 191.0), pos2(310.0, 152.0)]);
    let prices: Vec<f64> = brush.last().anchors().iter().map(|a| a.price).collect();
    assert!(
        prices
            .iter()
            .all(|price| ![90.0, 100.0, 105.0, 110.0].contains(price))
    );
}

/// A drag drawn from `from` to `to` with the magnet in `magnet` and `modifiers` held, as the
/// anchors it placed and the ones the pointer positions give with the magnet off.
fn dragged_anchors(
    magnet: MagnetMode,
    modifiers: Modifiers,
    from: f64,
    to: f64,
) -> (Vec<Anchor>, [Anchor; 2]) {
    let mut rig = Rig::with_tool(Tool::Arrow);
    rig.magnet = magnet;
    rig.modifiers = modifiers;
    let (from, to) = (pos2(255.0, rig.scale.y(from)), pos2(555.0, rig.scale.y(to)));
    rig.drag(from, to);
    let proj = rig.proj();
    let free = |point| proj.bar_anchor(point, MagnetMode::Off).0;
    (rig.last().anchors(), [free(from), free(to)])
}

#[test]
fn the_boost_key_keeps_a_strong_magnet_on_for_the_first_point_of_a_drag() {
    // Held at the press, the boost key raises the magnet to Strong for the first point as it does
    // for the second: a Strong setting stays snapping both, rather than being turned off.
    let (placed, _) = dragged_anchors(MagnetMode::Strong, Modifiers::COMMAND, 108.0, 92.0);
    assert_eq!(
        placed
            .iter()
            .map(|a| (a.time_ms, a.price))
            .collect::<Vec<_>>(),
        [(120_000, 110.0), (300_000, 90.0)]
    );

    // Without it both snap: 108 to the high of 110, 92 to the low of 90.
    let (placed, _) = dragged_anchors(MagnetMode::Strong, Modifiers::NONE, 108.0, 92.0);
    assert_eq!(
        placed
            .iter()
            .map(|a| (a.time_ms, a.price))
            .collect::<Vec<_>>(),
        [(120_000, 110.0), (300_000, 90.0)]
    );
}

#[test]
fn the_boost_key_turns_the_magnet_on_for_the_first_point_of_a_drag() {
    // With the magnet off, the boost key makes it Strong: a press beside a high snaps to it.
    let (placed, _) = dragged_anchors(MagnetMode::Off, Modifiers::COMMAND, 109.9, 90.1);
    assert_eq!(
        placed
            .iter()
            .map(|a| (a.time_ms, a.price))
            .collect::<Vec<_>>(),
        [(120_000, 110.0), (300_000, 90.0)]
    );
    let (placed, free) = dragged_anchors(MagnetMode::Off, Modifiers::NONE, 109.9, 90.1);
    assert_eq!(placed, free);
}

#[test]
fn shift_at_the_press_keeps_the_first_point_of_a_drag_off_the_magnet() {
    let (placed, free) = dragged_anchors(MagnetMode::Strong, Modifiers::SHIFT, 108.0, 92.0);
    assert_eq!(placed[0], free[0]);
    assert!(free[0].price != 110.0, "the pointer is off the candles");
}

#[test]
fn a_drag_begun_with_the_boost_key_snaps_the_anchor_it_starts_on() {
    // The gesture is "hold the key and drag": the press that opens the drawing must see it too.
    let mut rig = Rig::with_tool(Tool::Arrow);
    rig.magnet = MagnetMode::Off;
    rig.modifiers = Modifiers::COMMAND;
    rig.drag(
        pos2(255.0, rig.scale.y(108.0)),
        pos2(555.0, rig.scale.y(92.0)),
    );
    let anchors = rig.last().anchors();
    assert_eq!((anchors[0].time_ms, anchors[0].price), (120_000, 110.0));
    assert_eq!((anchors[1].time_ms, anchors[1].price), (300_000, 90.0));
}

#[test]
fn letting_go_of_the_boost_key_returns_to_the_setting() {
    let mut rig = Rig::with_tool(Tool::Arrow);
    rig.magnet = MagnetMode::Weak;
    rig.modifiers = Modifiers::COMMAND;
    // Between the close and the high of the third bar: strong takes it, weak leaves it.
    let between = pos2(250.0, rig.scale.y(97.0));
    rig.click(between);
    rig.modifiers = Modifiers::NONE;
    rig.click(between);
    let anchors = rig.last().anchors();
    assert_eq!(anchors[0].price, 100.0, "held: strong");
    assert!(
        (anchors[1].price - 97.0).abs() < 0.5,
        "released: the weak setting leaves it where it was clicked: {}",
        anchors[1].price
    );
}

/// The boost is live on the pointer itself: with a tool in hand and nothing placed yet, the anchor
/// the first click will take is already the bar's price, and it is the one the crosshair follows.
#[test]
fn a_hover_with_the_boost_key_already_stands_on_the_bar_price() {
    let mut rig = Rig::with_tool(Tool::Arrow);
    rig.magnet = MagnetMode::Off;
    rig.modifiers = Modifiers::COMMAND;
    // Between the open and the close of the third bar, well outside the weak magnet's 20 px.
    let hover = pos2(255.0, rig.scale.y(97.5));
    rig.move_to(hover);
    let landing = rig.layer.landing().expect("the pointer's landing");
    assert_eq!((landing.time_ms, landing.price), (120_000, 100.0));

    // The first click takes that very anchor, so the pointer did not move between them.
    rig.click(hover);
    let Some(Gesture::Draft(draft)) = &rig.layer.gesture else {
        panic!("the arrow waits for its second point");
    };
    assert_eq!(
        (draft.placed[0].time_ms, draft.placed[0].price),
        (120_000, 100.0)
    );
}

#[test]
fn a_hover_without_the_boost_key_stays_where_the_pointer_is() {
    let mut rig = Rig::with_tool(Tool::Arrow);
    rig.magnet = MagnetMode::Off;
    let hover = pos2(255.0, rig.scale.y(97.5));
    rig.move_to(hover);
    let landing = rig.layer.landing().expect("the pointer's landing");
    assert_eq!(landing.time_ms, 120_000, "the column's bar");
    assert!(
        (landing.price - rig.scale.price(hover.y)).abs() < 1e-6,
        "{landing:?}"
    );

    // Holding the key raises it on the next frame and letting it go puts it back: no click, and
    // the pointer does not even move.
    rig.modifiers = Modifiers::COMMAND;
    rig.frame(Vec::new());
    assert_eq!(rig.layer.landing().expect("a landing").price, 100.0);
    rig.modifiers = Modifiers::NONE;
    rig.frame(Vec::new());
    assert!(
        (rig.layer.landing().expect("a landing").price - rig.scale.price(hover.y)).abs() < 1e-6,
        "released: the setting's own magnet, off here"
    );

    // The Cursor's own Command gestures (multi-select, a copied drag) are no placement at all.
    let mut cursor = Rig::new();
    cursor.modifiers = Modifiers::COMMAND;
    cursor.move_to(hover);
    assert!(cursor.layer.landing().is_none());
}

#[test]
fn shift_suppresses_the_boost_key_on_a_hover() {
    let mut rig = Rig::with_tool(Tool::Arrow);
    rig.magnet = MagnetMode::Off;
    rig.modifiers = Modifiers::COMMAND | Modifiers::SHIFT;
    let hover = pos2(255.0, rig.scale.y(97.5));
    rig.move_to(hover);
    assert!(
        (rig.layer.landing().expect("a landing").price - rig.scale.price(hover.y)).abs() < 1e-6,
        "Shift places without the magnet"
    );

    // A freehand stroke never snaps, the key or not.
    let mut brush = Rig::with_tool(Tool::Brush);
    brush.modifiers = Modifiers::COMMAND;
    brush.move_to(hover);
    assert!(
        (brush.layer.landing().expect("a landing").price - brush.scale.price(hover.y)).abs() < 1e-6
    );
}

#[test]
fn a_brush_stroke_keeps_a_sample_per_bar_and_price_and_curves_them() {
    let mut rig = Rig::with_tool(Tool::Brush);
    // Across three of the rig's 100 px bars, then down within the third, 1 px at a time.
    let path: Vec<Pos2> = (0..=200)
        .map(|i| pos2(150.0 + i as f32, 100.0))
        .chain((1..=60).map(|i| pos2(350.0, 100.0 + i as f32)))
        .collect();
    rig.drag_path(&path);
    assert_eq!(rig.drawings.len(), 1);
    assert_eq!(rig.undo_steps, 1);
    let points = rig.last().anchors();
    // Every time is a bar's, and a bar is sampled again only where the price moves on.
    assert!(
        points.iter().all(|point| point.time_ms % 60_000 == 0),
        "{points:?}"
    );
    let flat = |time_ms| {
        points
            .iter()
            .filter(|point| point.time_ms == time_ms && point.price == points[0].price)
            .count()
    };
    assert_eq!((flat(60_000), flat(120_000), flat(180_000)), (1, 1, 1));
    // Nothing is thinned: the 60 px straight down keep a sample every 2 px, as TradingView.
    assert!(points.len() >= 32 && points.len() <= 36, "{}", points.len());
    assert!(matches!(rig.last(), Drawing::Brush { smooth: true, .. }));

    // A click without a drag leaves a dot.
    let mut dot = Rig::with_tool(Tool::Highlighter);
    dot.click(POINTS[0]);
    assert_eq!(dot.drawings.len(), 1);
    assert_eq!(dot.last().anchors().len(), 1);
    assert!(matches!(
        dot.last(),
        Drawing::Shape {
            geometry: Geometry::Highlighter { smooth: true, .. },
            ..
        }
    ));
}

#[test]
fn a_barely_moved_two_point_press_is_a_click_not_a_collapsed_shape() {
    let mut rig = Rig::with_tool(Tool::Rectangle);
    rig.drag(POINTS[0], POINTS[0] + vec2(1.0, 0.0));
    assert!(rig.drawings.is_empty());
    assert!(rig.drafting(), "it waits for the second click");
    // A second click on the same spot makes no rectangle and abandons the draft.
    rig.click(POINTS[0]);
    assert!(rig.drawings.is_empty());
    assert!(rig.layer.gesture.is_none());
    assert_eq!(rig.undo_steps, 0);
}

// MARK: Screen shapes

#[test]
fn a_shape_is_rebuilt_only_when_it_or_the_view_changes() {
    let mut rig = Rig::new();
    rig.place(Tool::Curve);
    let id = rig.last().id();
    let first = rig.screen_of(id);
    let again = rig.screen_of(id);
    assert!(Arc::ptr_eq(&first, &again), "unchanged: the cached shape");
    // A different view invalidates it.
    rig.data.push(rig.data[9].clone());
    let panned = rig.screen_of(id);
    assert!(!Arc::ptr_eq(&first, &panned));
    // So does editing the drawing.
    let mut edited = rig.last().clone();
    edited.anchors_mut()[2].price += 3.0;
    rig.drawings[0] = edited;
    let changed = rig.screen_of(id);
    assert!(!Arc::ptr_eq(&panned, &changed));
}

#[test]
fn shapes_survive_extreme_and_broken_anchors() {
    let mut rig = Rig::new();
    let wild = [
        anchor(i64::MAX / 4, 1e300),
        anchor(-i64::MAX / 4, -1e300),
        anchor(0, 0.0),
        anchor(0, 0.0),
        anchor(1, 1.0),
        anchor(2, 2.0),
        anchor(3, 3.0),
    ];
    for tool in Tool::GROUPED {
        let count = match tool.spec().placement {
            Placement::Points(count) => usize::from(count),
            Placement::Single => 1,
            _ => 3,
        };
        let drawing = Drawing::Shape {
            id: 1,
            geometry: Geometry::from_anchors(tool, &wild[..count]).unwrap_or(Geometry::Path {
                points: wild[..2].to_vec(),
            }),
            style: tool.default_style(),
            text: "label".into(),
            locked: false,
            hidden: false,
            visibility: Visibility::ALL,
            filing: Default::default(),
            pane: None,
        };
        rig.drawings = vec![drawing];
        // Painting and hit-testing must neither panic nor hang.
        rig.selected = vec![1];
        rig.click(POINTS[0]);
        rig.move_to(POINTS[1]);
    }
    let nan = Drawing::Shape {
        id: 2,
        geometry: Geometry::Rectangle {
            a: anchor(0, f64::NAN),
            b: anchor(1, 1.0),
        },
        style: DrawingStyle::default(),
        text: String::new(),
        locked: false,
        hidden: false,
        visibility: Visibility::ALL,
        filing: Default::default(),
        pane: None,
    };
    rig.drawings = vec![nan, Drawing::Unreadable(serde_json::Value::Null)];
    rig.click(POINTS[2]);
    rig.settle();
}

#[test]
fn locked_drawings_report_locked_hits() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let line = line_in(
        3,
        anchor(0, 100.0),
        anchor(540_000, 100.0),
        Tool::TrendLine.default_style(),
        true,
    );
    let y = scale.y(100.0);
    let frame = DrawingFrame::new(std::slice::from_ref(&line), Tool::Cursor, None, 1);
    let mut layer = DrawingLayer::default();
    let hit = layer
        .hit_test(&frame, pos2(500.0, y + 1.0), &proj, true)
        .expect("hit");
    assert_eq!((hit.id, hit.part, hit.locked), (3, Part::Body, true));
    let empty = DrawingFrame::new(&[], Tool::Cursor, None, 1);
    assert!(
        layer
            .hit_test(&empty, pos2(500.0, y), &proj, true)
            .is_none()
    );
}

#[test]
fn an_extended_trend_line_is_hit_beyond_its_anchors_and_a_plain_one_is_not() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let y = scale.y(100.0);
    let at = |extend_right: bool| {
        let mut style = Tool::TrendLine.default_style();
        style.extend_right = extend_right;
        line_in(3, anchor(0, 100.0), anchor(180_000, 100.0), style, false)
    };
    let beyond = pos2(proj.plot.right() - 40.0, y + 1.0);
    let mut layer = DrawingLayer::default();
    for (extend, hit) in [(false, false), (true, true)] {
        let line = at(extend);
        let frame = DrawingFrame::new(std::slice::from_ref(&line), Tool::Cursor, None, 1);
        assert_eq!(
            layer.hit_test(&frame, beyond, &proj, true).is_some(),
            hit,
            "extend_right {extend}"
        );
    }
}

#[test]
fn committing_assigns_sequential_ids_and_selects_the_new_drawing() {
    let mut rig = Rig::with_tool(Tool::Rectangle);
    rig.next_id = 5;
    rig.click(POINTS[0]);
    rig.click(POINTS[1]);
    rig.tool = Tool::Brush;
    rig.click(POINTS[2]);
    assert_eq!(
        rig.drawings.iter().map(Drawing::id).collect::<Vec<_>>(),
        vec![5, 6]
    );
    assert_eq!(rig.next_id, 7);
    assert_eq!(rig.selected, vec![6]);
    // The crosshair draws nothing.
    rig.tool = Tool::Cursor;
    rig.click(pos2(900.0, 380.0));
    assert_eq!(rig.next_id, 7);
}

#[test]
fn saved_drawings_reopen_as_the_same_shapes() {
    let mut rig = Rig::new();
    for tool in Tool::GROUPED {
        rig.place(tool);
    }
    let json = serde_json::to_string(&rig.drawings).unwrap();
    let back: Vec<Drawing> = serde_json::from_str(&json).unwrap();
    assert_eq!(back, rig.drawings);
    assert_eq!(rig.drawings.len(), Tool::GROUPED.len());
}

// MARK: Menus and the toolbar

impl Rig {
    /// Runs a menu action on `ids` the way a picked row does, then settles one frame.
    fn run(&mut self, action: Action, ids: &[u64]) {
        let mut frame = DrawingFrame::new(&self.drawings, self.tool, None, self.next_id)
            .with_selection(self.selected.clone())
            .with_style_clipboard(self.style_clipboard);
        let proj = projection(&self.data, &self.scale);
        self.layer.run(action, ids, None, &mut frame, &proj);
        self.next_id = frame.next_id;
        self.remove_requested = frame.remove_requested.take();
        if let Some(select) = frame.select.take() {
            self.let_go |= select.is_empty();
            self.selected = select;
        }
        if frame.style_copied.is_some() {
            self.style_copied = frame.style_copied;
        }
        if let Some(request) = frame.template_save.take() {
            self.template_save = Some(request);
        }
        self.background_click = self.background_click.or(frame.background_click);
        if frame.open_properties.is_some() {
            self.opened = frame.open_properties;
        }
        let commands = std::mem::take(&mut frame.commands);
        drop(frame);
        self.apply(commands);
    }

    fn ids(&self) -> Vec<u64> {
        self.drawings.iter().map(Drawing::id).collect()
    }

    /// The centre of the widget a screen reader names `label` on the last frame.
    fn label_center(&self, label: &str) -> Pos2 {
        let bounds = self
            .nodes
            .find(label)
            .and_then(|node| node.bounds())
            .unwrap_or_else(|| panic!("nothing named {label:?} on screen"));
        pos2(
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        )
    }

    /// Clicks the widget named `label` and lets the frame settle.
    fn click_label(&mut self, label: &str) {
        let at = self.label_center(label);
        self.click(at);
        self.settle();
    }

    fn rect_with(&mut self, offset: f32) -> u64 {
        self.tool = Tool::Rectangle;
        self.click(pos2(200.0 + offset, 200.0));
        self.click(pos2(300.0 + offset, 260.0));
        self.tool = Tool::Cursor;
        self.last().id()
    }

    /// The toolbar's area rect on the last frame, if it was drawn.
    fn toolbar_rect(&self) -> Option<Rect> {
        self.ctx
            .memory(|memory| memory.area_rect(egui::Id::unique("drawing-toolbar")))
    }

    /// The room the toolbar is clamped into: the tab's chart grid, inset by 4 px.
    fn toolbar_area(&self) -> Rect {
        menu::toolbar_area(self.toolbar_grid)
    }

    /// The centre of the toolbar's grip, as the screen reader names it.
    fn grip_center(&self) -> Pos2 {
        self.label_center("Move drawing toolbar")
    }

    /// Drags the toolbar's grip by `delta` in small steps, with `button`, and lets go.
    fn drag_grip_by(&mut self, delta: Vec2, button: PointerButton) {
        let from = self.grip_center();
        let steps = ((delta.length() / 8.0).ceil() as usize).max(3);
        self.move_to(from);
        self.frame(vec![self.button(from, true, button)]);
        for step in 1..=steps {
            let at = from + delta * (step as f32 / steps as f32);
            self.move_to(at);
        }
        let to = from + delta;
        self.frame(vec![self.button(to, false, button)]);
        self.settle();
    }
}

#[test]
fn duplicating_copies_each_selected_drawing_offset_and_selects_the_copies_in_one_step() {
    let mut rig = Rig::new();
    let a = rig.rect_with(0.0);
    let b = rig.rect_with(300.0);
    rig.selected = vec![a, b];
    let steps = rig.undo_steps;
    let before: Vec<_> = rig.drawings.iter().map(Drawing::anchors).collect();
    rig.run(Action::Duplicate, &[a, b]);
    assert_eq!(rig.drawings.len(), 4);
    assert_eq!(rig.undo_steps, steps + 1);
    assert_eq!(rig.selected, vec![3, 4], "the copies are selected");
    assert_eq!(rig.drawings[2].tool(), Some(Tool::Rectangle));
    assert!(rig.drawings[2].anchors() != before[0]);
    assert_eq!(
        rig.drawings[0].anchors(),
        before[0],
        "the originals stay put"
    );
    // A ruler is a measurement: it is not copied.
    let mut ruler = Rig::with_tool(Tool::Ruler);
    ruler.click(POINTS[0]);
    ruler.click(POINTS[1]);
    let id = ruler.last().id();
    ruler.run(Action::Duplicate, &[id]);
    assert_eq!(ruler.drawings.len(), 1);
}

/// The platform's primary key as the OS reports it: ⌘ on a Mac (`Modifiers::COMMAND` alone leaves
/// `mac_cmd` off), Ctrl elsewhere.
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

#[test]
fn the_duplicate_shortcut_copies_the_selection() {
    let mut rig = Rig::new();
    let a = rig.rect_with(0.0);
    rig.selected = vec![a];
    rig.modifiers = primary_key();
    rig.key(Key::D);
    rig.modifiers = Modifiers::NONE;
    assert_eq!(rig.drawings.len(), 2);
    assert_eq!(rig.selected, vec![2]);
}

#[test]
fn lock_hide_and_unhide_are_edits_and_leave_the_drawing_in_place() {
    let mut rig = Rig::new();
    let a = rig.rect_with(0.0);
    let b = rig.rect_with(300.0);
    let steps = rig.undo_steps;
    rig.run(Action::ToggleLock, &[a, b]);
    assert!(rig.drawings.iter().all(Drawing::locked));
    rig.run(Action::ToggleLock, &[a, b]);
    assert!(rig.drawings.iter().all(|d| !d.locked()));
    rig.run(Action::Hide, &[a]);
    assert!(rig.drawings[0].hidden());
    assert_eq!(rig.drawings.len(), 2, "hidden is not deleted");
    assert!(rig.selected.is_empty());
    // Each was one step.
    assert_eq!(rig.undo_steps, steps + 3);
}

#[test]
fn a_locked_drawing_stays_and_deleting_several_with_one_asks_first() {
    let mut rig = Rig::new();
    let a = rig.rect_with(0.0);
    let b = rig.rect_with(300.0);
    rig.run(Action::ToggleLock, &[b]);
    rig.run(Action::Delete, &[b]);
    assert_eq!(rig.ids(), vec![a, b]);
    assert_eq!(rig.remove_requested, None, "one locked drawing just stays");
    rig.run(Action::Delete, &[a, b]);
    assert_eq!(rig.ids(), vec![a, b], "nothing goes before the answer");
    assert_eq!(rig.remove_requested, Some(vec![a, b]));
}

/// The Object tree's Duplicate does not wait for the pointer to be one that edits drawings.
#[test]
fn a_duplicate_asked_for_from_outside_happens_whatever_the_pointer_holds() {
    for cursor in [
        CursorMode::Cross,
        CursorMode::Demonstration,
        CursorMode::Eraser,
    ] {
        let mut rig = Rig::new();
        let a = rig.rect_with(0.0);
        rig.cursor = cursor;
        rig.layer.request_clone(vec![a]);
        rig.frame(Vec::new());
        assert_eq!(rig.drawings.len(), 2, "{cursor:?}");
        rig.frame(Vec::new());
        assert_eq!(rig.drawings.len(), 2, "once");
    }
}

#[test]
fn bring_forward_and_send_backward_reorder_the_stack() {
    let mut rig = Rig::new();
    let a = rig.rect_with(0.0);
    let b = rig.rect_with(300.0);
    let c = rig.rect_with(600.0);
    rig.run(Action::Forward, &[a]);
    assert_eq!(rig.ids(), vec![b, a, c]);
    rig.run(Action::ToFront, &[a]);
    assert_eq!(rig.ids(), vec![b, c, a]);
    rig.run(Action::Backward, &[a]);
    assert_eq!(rig.ids(), vec![b, a, c]);
    rig.run(Action::ToBack, &[c]);
    assert_eq!(rig.ids(), vec![c, b, a]);
    // A group keeps its own order.
    rig.run(Action::ToFront, &[c, b]);
    assert_eq!(rig.ids(), vec![a, c, b]);
    // The topmost drawing is the one picked where two overlap.
    let mut overlap = Rig::new();
    let first = overlap.rect_with(0.0);
    let second = overlap.rect_with(0.0);
    let at = pos2(250.0, 200.0);
    overlap.click(at);
    assert_eq!(overlap.selected, vec![second]);
    overlap.run(Action::ToFront, &[first]);
    overlap.selected.clear();
    overlap.click(at);
    assert_eq!(overlap.selected, vec![first]);
}

#[test]
fn style_can_be_copied_and_pasted_onto_the_same_tool_only() {
    let mut rig = Rig::new();
    let a = rig.rect_with(0.0);
    let b = rig.rect_with(300.0);
    rig.tool = Tool::Ellipse;
    rig.click(pos2(200.0, 100.0));
    rig.click(pos2(300.0, 160.0));
    rig.tool = Tool::Cursor;
    let ellipse = rig.last().id();
    // Style a.
    let mut styled = rig.drawings[0].clone();
    let mut style = *styled.style().unwrap();
    style.stroke.width = 9.0;
    style.fill.color = [1, 2, 3, 40];
    styled.set_style(style);
    rig.drawings[0] = styled;

    rig.run(Action::CopyStyle, &[a]);
    let (tool, copied) = rig.style_copied.expect("copied");
    assert_eq!(tool, Tool::Rectangle);
    assert_eq!(copied.stroke.width, 9.0);
    rig.style_clipboard = rig.style_copied;

    let steps = rig.undo_steps;
    rig.run(Action::PasteStyle, &[b, ellipse]);
    assert_eq!(rig.undo_steps, steps + 1);
    assert_eq!(rig.drawings[1].style().unwrap().stroke.width, 9.0);
    assert_eq!(rig.drawings[1].style().unwrap().fill.color, [1, 2, 3, 40]);
    assert!(
        rig.drawings[2].style().unwrap().stroke.width != 9.0,
        "an ellipse is not a rectangle"
    );
    // A locked drawing keeps its style.
    rig.run(Action::ToggleLock, &[b]);
    let mut other = rig.drawings[1].clone();
    let mut restored = *other.style().unwrap();
    restored.stroke.width = 3.0;
    other.set_style(restored);
    rig.drawings[1] = other;
    rig.run(Action::PasteStyle, &[b]);
    assert_eq!(rig.drawings[1].style().unwrap().stroke.width, 3.0);
}

#[test]
fn the_quick_templates_button_appears_only_for_an_unlocked_styled_drawing() {
    let mut unlocked = Rig::new();
    let id = unlocked.rect_with(0.0);
    unlocked.selected = vec![id];
    unlocked.settle();
    assert!(unlocked.nodes.find("Templates").is_some());

    let mut drawing = Drawing::build(
        Tool::Rectangle,
        7,
        &[anchor(60_000, 95.0), anchor(180_000, 105.0)],
        Tool::Rectangle.default_style(),
    )
    .expect("rectangle");
    drawing.set_locked(true);
    let mut locked = Rig::new();
    locked.drawings = vec![drawing];
    locked.selected = vec![7];
    locked.settle();
    assert!(
        locked.nodes.find("Templates").is_none(),
        "a locked drawing has no template menu"
    );
}

#[test]
fn the_quick_templates_menu_lists_one_tools_templates_and_applies_style_and_text() {
    use crate::model::drawings::template::TemplateBook;
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    let mut rect_style = Tool::Rectangle.default_style();
    rect_style.stroke.width = 8.0;
    rect_style.fill.color = [1, 2, 3, 40];
    let mut book = TemplateBook::default();
    book.save(
        1,
        "Support",
        Tool::Rectangle,
        rect_style,
        Some("Demand zone".into()),
        0,
    )
    .unwrap();
    let mut ellipse_style = Tool::Ellipse.default_style();
    ellipse_style.stroke.width = 5.0;
    book.save(
        2,
        "Halo",
        Tool::Ellipse,
        ellipse_style,
        Some("not for rectangles".into()),
        0,
    )
    .unwrap();
    rig.templates = book;
    rig.settle();

    rig.click_label("Templates");
    assert!(rig.nodes.find("Save as template…").is_some());
    assert!(rig.nodes.find("Apply default template").is_some());
    assert!(rig.nodes.find("Support").is_some());
    assert!(
        rig.nodes.find("Halo").is_none(),
        "another tool's template is not listed"
    );

    let steps = rig.undo_steps;
    rig.click_label("Support");
    assert_eq!(rig.undo_steps, steps + 1);
    assert!(!egui::Popup::is_any_open(&rig.ctx));
    let styled = &rig.drawings[0];
    assert_eq!(styled.style().unwrap().stroke.width, 8.0);
    assert_eq!(styled.style().unwrap().fill.color, [1, 2, 3, 40]);
    assert_eq!(styled.text(), "Demand zone");
}

#[test]
fn the_quick_templates_menu_says_when_none_are_saved_and_applies_the_default_style() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    let mut thick = *rig.drawings[0].style().unwrap();
    thick.stroke.width = 9.0;
    rig.drawings[0].set_style(thick);
    rig.drawings[0].set_text("keep these words");
    let mut default_style = Tool::Rectangle.default_style();
    default_style.stroke.width = 4.0;
    rig.defaults.insert(Tool::Rectangle, default_style);
    rig.settle();

    rig.click_label("Templates");
    assert!(rig.nodes.find("No saved templates yet").is_some());
    let steps = rig.undo_steps;
    rig.click_label("Apply default template");
    assert_eq!(rig.undo_steps, steps + 1);
    assert_eq!(rig.drawings[0].style().unwrap().stroke.width, 4.0);
    assert_eq!(
        rig.drawings[0].text(),
        "keep these words",
        "resetting the look keeps the words"
    );

    // No stored default: the built-in look is applied, again keeping the text.
    rig.defaults.clear();
    let mut thick = *rig.drawings[0].style().unwrap();
    thick.stroke.width = 9.0;
    rig.drawings[0].set_style(thick);
    rig.settle();
    rig.click_label("Templates");
    let steps = rig.undo_steps;
    rig.click_label("Apply default template");
    assert_eq!(rig.undo_steps, steps + 1);
    assert_eq!(
        rig.drawings[0].style().unwrap().stroke.width,
        Tool::Rectangle.default_style().stroke.width
    );
    assert_eq!(rig.drawings[0].text(), "keep these words");
}

#[test]
fn the_quick_templates_prompt_saves_the_drawings_style_and_text_to_the_store() {
    use crate::store::Store;
    use crate::store::drawing_template::DrawingTemplateStore;
    use std::sync::{Arc, Mutex};
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    let mut thick = *rig.drawings[0].style().unwrap();
    thick.stroke.width = 9.0;
    thick.fill.color = [9, 8, 7, 60];
    rig.drawings[0].set_style(thick);
    rig.drawings[0].set_text("Zone words");
    rig.settle();

    rig.click_label("Templates");
    rig.click_label("Save as template…");
    assert_eq!(
        rig.layer
            .template_prompt
            .as_ref()
            .map(|prompt| prompt.name.as_str()),
        Some("My rectangle")
    );
    rig.click_label("Save");
    assert!(rig.layer.template_prompt.is_none());
    assert!(!egui::Popup::is_any_open(&rig.ctx));
    let request = rig.template_save.take().expect("a save request");
    assert_eq!(request.drawing_id, id);
    assert_eq!(request.name, "My rectangle");
    assert_eq!(request.drawing.text(), "Zone words");
    assert_eq!(request.drawing.style().unwrap().stroke.width, 9.0);
    assert_eq!(request.drawing.style().unwrap().fill.color, [9, 8, 7, 60]);

    // The workspace saves what the frame reported, and a new session reads it back.
    let shared = Arc::new(Mutex::new(Store::open_in_memory().expect("store")));
    let mut store = DrawingTemplateStore::new(shared.clone());
    let saved_id = store
        .save(
            &request.name,
            request.drawing.tool().expect("a tool"),
            request.drawing.style().expect("a style"),
            Some(request.drawing.text().to_owned()),
        )
        .expect("saved");
    let restarted = DrawingTemplateStore::new(shared);
    let saved = restarted.book().get(saved_id).expect("saved template");
    assert_eq!(saved.name, "My rectangle");
    assert_eq!(saved.text.as_deref(), Some("Zone words"));
    assert_eq!(saved.style.stroke.width, 9.0);
    assert_eq!(saved.style.fill.color, [9, 8, 7, 60]);
}

#[test]
fn the_quick_templates_prompt_refuses_a_name_in_use_without_overwriting() {
    use crate::model::drawings::template::TemplateBook;
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.drawings[0].set_text("new words");
    let mut book = TemplateBook::default();
    book.save(
        1,
        "Taken",
        Tool::Rectangle,
        Tool::Rectangle.default_style(),
        Some("old words".into()),
        0,
    )
    .unwrap();
    rig.templates = book;
    rig.settle();

    rig.click_label("Templates");
    rig.click_label("Save as template…");
    let field = egui::Id::unique(("drawing-template-quick-name", id));
    let ctx = rig.ctx.clone();
    crate::ui::kit::focus::testing::type_into(&ctx, field, Some("taken"), |events| {
        rig.frame(events);
    });
    rig.settle();
    rig.click_label("Save");
    assert!(rig.template_save.is_none(), "nothing was saved over it");
    let prompt = rig.layer.template_prompt.as_ref().expect("prompt stays");
    assert!(
        prompt
            .error
            .as_deref()
            .is_some_and(|error| error.contains("already exists")),
        "{:?}",
        prompt.error
    );
    assert!(egui::Popup::is_any_open(&rig.ctx));

    rig.click_label("Cancel");
    assert!(rig.layer.template_prompt.is_none());
    assert!(rig.nodes.find("Save as template…").is_some());
    let kept = rig.templates.get(1).expect("kept");
    assert_eq!(kept.text.as_deref(), Some("old words"));
}

#[test]
fn the_quick_template_prompt_is_dropped_when_its_menu_closes_or_the_selection_changes() {
    let mut rig = Rig::new();
    let first = rig.rect_with(0.0);
    let second = rig.rect_with(300.0);
    rig.selected = vec![first];
    rig.settle();

    rig.click_label("Templates");
    rig.click_label("Save as template…");
    assert!(rig.layer.template_prompt.is_some());
    rig.key(Key::Escape);
    rig.settle();
    rig.key(Key::Escape);
    rig.settle();
    assert!(rig.layer.template_prompt.is_none());
    assert!(!egui::Popup::is_any_open(&rig.ctx));

    rig.click_label("Templates");
    rig.click_label("Save as template…");
    assert!(rig.layer.template_prompt.is_some());
    rig.selected = vec![second];
    rig.settle();
    assert!(
        rig.layer.template_prompt.is_none(),
        "another drawing does not keep the old prompt"
    );
}

#[test]
fn the_menu_adds_and_removes_vertices_of_a_path() {
    let mut rig = Rig::new();
    rig.place(Tool::Path);
    rig.tool = Tool::Cursor;
    let id = rig.last().id();
    let count = rig.last().anchors().len();
    let midpoint = rig
        .px(rig.last().anchors()[0])
        .lerp(rig.px(rig.last().anchors()[1]), 0.5);
    let mut frame = DrawingFrame::new(&rig.drawings, Tool::Cursor, None, rig.next_id);
    let proj = projection(&rig.data, &rig.scale);
    rig.layer.run(
        Action::AddVertex,
        &[id],
        Some((Part::Body, midpoint)),
        &mut frame,
        &proj,
    );
    let commands = std::mem::take(&mut frame.commands);
    drop(frame);
    rig.apply(commands);
    assert_eq!(rig.last().anchors().len(), count + 1);
    let inserted = rig.px(rig.last().anchors()[1]);
    assert!(
        inserted.distance(midpoint) < 2.0,
        "{inserted:?} vs {midpoint:?}"
    );
    rig.run(Action::RemoveVertex(1), &[id]);
    assert_eq!(rig.last().anchors().len(), count);
    // Not below the minimum.
    for _ in 0..count {
        rig.run(Action::RemoveVertex(0), &[id]);
    }
    assert_eq!(rig.last().anchors().len(), 2);
}

#[test]
fn settings_ask_for_the_dialog_and_a_locked_drawing_has_none() {
    let mut rig = Rig::new();
    let a = rig.rect_with(0.0);
    let b = rig.rect_with(300.0);
    rig.run(Action::Settings, &[a]);
    assert_eq!(rig.opened, Some(a));
    rig.opened = None;
    rig.run(Action::Settings, &[a, b]);
    assert_eq!(rig.opened, None, "one drawing at a time");
}

#[test]
fn right_click_opens_a_menu_on_a_drawing_and_reports_the_background_for_the_chart_menu() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    let at = rig.body(id);
    rig.right_click(at);
    assert!(rig.layer.menu.is_some());
    assert!(rig.background_click.is_none());
    assert_eq!(
        rig.selected,
        vec![id],
        "the drawing under the pointer is selected"
    );
    rig.escape_consumed = false;
    rig.key(Key::Escape);
    assert!(rig.layer.menu.is_none());
    assert!(
        rig.escape_consumed,
        "Escape closed the menu and nothing else"
    );

    // Empty chart is the chart menu's: no drawing menu, and the click is handed over.
    rig.right_click(pos2(900.0, 380.0));
    assert!(rig.layer.menu.is_none());
    assert_eq!(rig.background_click, Some(pos2(900.0, 380.0)));
    // A press outside an open menu closes it.
    rig.right_click(at);
    assert!(rig.layer.menu.is_some());
    rig.click(pos2(100.0, 30.0));
    assert!(rig.layer.menu.is_none());
    assert_eq!(rig.undo_steps, 1, "opening and closing menus edits nothing");
}

#[test]
fn a_right_click_read_whole_in_one_frame_leaves_its_menu_open() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    let at = rig.body(id);
    rig.move_to(at);
    let tap = |rig: &Rig, at| {
        vec![
            rig.button(at, true, PointerButton::Secondary),
            rig.button(at, false, PointerButton::Secondary),
        ]
    };
    let events = tap(&rig, at);
    rig.frame(events);
    assert!(rig.layer.menu.is_some(), "its own press does not close it");
    rig.settle();
    assert!(rig.layer.menu.is_some());
    // The next press outside still does.
    rig.click(pos2(100.0, 30.0));
    assert!(rig.layer.menu.is_none());
}

#[test]
fn right_click_does_nothing_while_drawing_with_a_tool() {
    let mut rig = Rig::with_tool(Tool::Rectangle);
    rig.right_click(POINTS[0]);
    assert!(rig.layer.menu.is_none());
}

#[test]
fn the_toolbar_floats_over_a_selection_only_while_nothing_is_in_progress() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let toolbar = egui::Id::unique("drawing-toolbar");
    let shown = |rig: &Rig| rig.ctx.memory(|memory| memory.area_rect(toolbar)).is_some();
    assert!(shown(&rig), "a selected drawing has its toolbar");
    let bounds = rig.screen_of(id).bounds;
    let rect = rig.ctx.memory(|memory| memory.area_rect(toolbar)).unwrap();
    assert!(
        rect.bottom() <= bounds.top() + 1.0 || rect.top() >= bounds.bottom() - 1.0,
        "clear of the shape"
    );
    assert!(PLOT.contains_rect(rect), "{rect:?}");
    // Every tool's selection gets one without trouble.
    for tool in Tool::GROUPED {
        let mut rig = Rig::new();
        rig.place(tool);
        rig.tool = Tool::Cursor;
        rig.settle();
        assert!(
            rig.ctx.memory(|memory| memory.area_rect(toolbar)).is_some(),
            "{tool:?}"
        );
    }
}

#[test]
fn a_dialog_that_has_the_keyboard_keeps_return_delete_and_duplicate() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.keys_blocked = true;
    rig.key(Key::Enter);
    assert_eq!(rig.opened, None, "Return belongs to the dialog");
    rig.key(Key::Delete);
    rig.key(Key::Backspace);
    assert_eq!(rig.drawings.len(), 1, "Delete belongs to the dialog");
    rig.modifiers = primary_key();
    rig.key(Key::D);
    rig.modifiers = Modifiers::NONE;
    assert_eq!(rig.drawings.len(), 1, "so does the duplicate shortcut");
    // With the dialog gone they work again.
    rig.keys_blocked = false;
    rig.key(Key::Enter);
    assert_eq!(rig.opened, Some(id));
}

#[test]
fn placing_a_drawing_while_everything_is_hidden_shows_everything_again() {
    let mut rig = Rig::with_tool(Tool::Rectangle);
    rig.hide_all = true;
    rig.click(POINTS[0]);
    rig.click(POINTS[1]);
    assert_eq!(rig.drawings.len(), 1);
    assert!(
        rig.reveal_all,
        "or the new drawing would be invisible and unreachable"
    );
    let mut shown = Rig::with_tool(Tool::Rectangle);
    shown.click(POINTS[0]);
    shown.click(POINTS[1]);
    assert!(!shown.reveal_all);
}

#[test]
fn an_end_of_an_unselected_trend_line_reshapes_it_without_selecting_it_first() {
    let mut rig = Rig::with_tool(Tool::TrendLine);
    rig.click(POINTS[0]);
    rig.click(POINTS[1]);
    rig.tool = Tool::Cursor;
    rig.selected.clear();
    rig.settle();
    let before = rig.last().anchors();
    rig.drag(POINTS[1], POINTS[1] + vec2(60.0, 40.0));
    let after = rig.last().anchors();
    assert_eq!(after[0], before[0], "the other end stays");
    assert_ne!(after[1], before[1], "the end under the pointer moved");
    // A line with text behaves the same.
    let mut texted = rig.last().clone();
    texted.set_text("note");
    rig.drawings[0] = texted;
    rig.selected.clear();
    rig.settle();
    let end = rig.px(rig.last().anchors()[1]);
    let before = rig.last().anchors();
    rig.drag(end, end + vec2(-50.0, 30.0));
    assert_eq!(rig.last().anchors()[0], before[0]);
    assert_ne!(rig.last().anchors()[1], before[1]);
    assert_eq!(rig.last().text(), "note");
}

#[test]
fn the_text_of_a_shape_is_still_edited_in_the_dialog_not_in_place() {
    for tool in [
        Tool::Rectangle,
        Tool::Circle,
        Tool::Arrow,
        Tool::ArrowMarkUp,
    ] {
        let mut rig = Rig::new();
        rig.place(tool);
        rig.tool = Tool::Cursor;
        rig.selected = vec![rig.last().id()];
        rig.settle();
        assert!(!rig.last().edits_text_in_place(), "{tool:?}");
        assert!(
            rig.layer.text_boxes.is_empty(),
            "{tool:?} offers no invitation"
        );
        let id = rig.last().id();
        let middle = rig
            .px(rig.last().anchors()[0])
            .lerp(rig.px(*rig.last().anchors().last().unwrap()), 0.5);
        rig.click(middle);
        assert!(!rig.layer.is_editing_text(), "{tool:?}");
        assert_eq!(rig.selected, vec![id]);
    }
}

#[test]
fn a_double_click_on_a_selected_line_still_opens_its_properties() {
    let (mut rig, id) = line_awaiting_text();
    let middle = POINTS[0].lerp(POINTS[1], 0.5);
    rig.opened = None;
    rig.double_click(middle);
    assert_eq!(rig.opened, Some(id));
    assert!(
        !rig.layer.is_editing_text(),
        "the text sits beside the line"
    );
}

#[test]
fn text_that_scrolled_out_of_the_plot_is_not_clickable_where_it_was() {
    let (mut rig, id) = line_awaiting_text();
    let place = text_place(&rig, id);
    // Scroll the price axis so the line is far above the plot.
    rig.scale.minimum += 400.0;
    rig.scale.maximum += 400.0;
    rig.settle();
    assert!(!rig.layer.text_boxes.contains_key(&id));
    rig.click(place);
    assert!(!rig.layer.is_editing_text());
}

#[test]
fn a_line_at_one_price_offers_an_alert_there_and_a_sloped_line_its_own() {
    for tool in [Tool::HorizontalLine, Tool::HorizontalRay, Tool::Crossline] {
        let mut rig = Rig::with_tool(tool);
        rig.click(POINTS[0]);
        let drawing = rig.last().clone();
        assert!(menu::is_price_line(&drawing), "{tool:?}");
        assert_eq!(menu::alert_label(&drawing), "Add alert at this price");
        let mut frame = DrawingFrame::new(&rig.drawings, Tool::Cursor, None, 10);
        let proj = projection(&rig.data, &rig.scale);
        rig.layer
            .run(Action::Alert, &[drawing.id()], None, &mut frame, &proj);
        assert_eq!(
            frame.alert_price,
            Some(drawing.anchors()[0].price),
            "{tool:?}"
        );
        assert!(frame.alert_line.is_none(), "{tool:?}");
        assert!(
            frame.commands.is_empty(),
            "asking for an alert edits nothing"
        );
    }
    for tool in [Tool::TrendLine, Tool::Ray, Tool::ExtendedLine] {
        let mut rig = Rig::with_tool(tool);
        rig.click(POINTS[0]);
        rig.click(POINTS[1]);
        let drawing = rig.last().clone();
        assert!(menu::is_price_line(&drawing), "{tool:?}");
        assert_eq!(menu::alert_label(&drawing), "Add alert on this line");
        let expected = PriceLine::from_drawing(&drawing).expect("line geometry");
        let mut frame = DrawingFrame::new(&rig.drawings, Tool::Cursor, None, 10);
        let proj = projection(&rig.data, &rig.scale);
        rig.layer
            .run(Action::Alert, &[drawing.id()], None, &mut frame, &proj);
        assert_eq!(frame.alert_line, Some(expected), "{tool:?}");
        assert!(frame.alert_price.is_none(), "{tool:?}");
        assert!(frame.commands.is_empty(), "{tool:?} edits nothing");
    }
    for tool in [Tool::VerticalLine, Tool::Pitchfork] {
        let mut rig = Rig::new();
        rig.place(tool);
        assert!(!menu::is_price_line(rig.last()), "{tool:?}");
    }
    // A sloped drawing in a pane is never a market price line, even on the main projection.
    let mut pane_trend = Drawing::build(
        Tool::TrendLine,
        9,
        &[anchor(0, 100.0), anchor(60_000, 110.0)],
        Tool::TrendLine.default_style(),
    )
    .unwrap();
    pane_trend.set_pane(Some(3));
    assert!(!menu::is_price_line(&pane_trend));
}

#[test]
fn a_sloped_line_alert_carries_the_drawings_extension_flags() {
    for (extend_left, extend_right) in [(false, true), (true, false), (true, true)] {
        let mut style = Tool::TrendLine.default_style();
        style.extend_left = extend_left;
        style.extend_right = extend_right;
        let drawing = Drawing::build(
            Tool::TrendLine,
            11,
            &[anchor(0, 100.0), anchor(60_000, 110.0)],
            style,
        )
        .unwrap();
        let drawings = [drawing];
        let mut frame = DrawingFrame::new(&drawings, Tool::Cursor, None, 12);
        let data = candles();
        let scale = scale(false);
        let proj = projection(&data, &scale);
        let mut layer = DrawingLayer::default();
        layer.run(Action::Alert, &[11], None, &mut frame, &proj);
        let line = frame.alert_line.expect("the line alert");
        assert_eq!(
            (line.extend_left, line.extend_right),
            (extend_left, extend_right)
        );
        assert_eq!(line.a, anchor(0, 100.0));
        assert_eq!(line.b, anchor(60_000, 110.0));
        assert!(frame.alert_price.is_none());
    }
}

// MARK: Text on a line

/// A trend line, placed and selected, with the crosshair back and its text place painted.
fn line_awaiting_text() -> (Rig, u64) {
    let mut rig = Rig::with_tool(Tool::TrendLine);
    rig.click(POINTS[0]);
    rig.click(POINTS[1]);
    rig.tool = Tool::Cursor;
    let id = rig.last().id();
    rig.selected = vec![id];
    rig.settle();
    (rig, id)
}

/// Where the text place of drawing `id` is, as the painter last laid it out.
fn text_place(rig: &Rig, id: u64) -> Pos2 {
    rig.layer.text_boxes.get(&id).expect("a text place").center
}

/// Types `text` into the editor that is open and presses Return.
fn type_and_keep(rig: &mut Rig, text: &str) {
    rig.settle();
    rig.frame(vec![Event::Text(text.to_owned())]);
    rig.settle();
    rig.key(Key::Enter);
    rig.settle();
}

#[test]
fn a_selected_line_invites_text_and_a_click_on_the_invitation_opens_the_editor() {
    let (mut rig, id) = line_awaiting_text();
    assert!(!rig.layer.is_editing_text());
    let place = text_place(&rig, id);
    rig.click(place);
    assert!(rig.layer.is_editing_text());
    assert_eq!(
        rig.selected,
        vec![id],
        "the line stays selected while it is typed on"
    );
    assert_eq!(rig.drawings.len(), 1);
}

#[test]
fn typed_text_is_kept_by_return_as_one_undo_step() {
    let (mut rig, id) = line_awaiting_text();
    let steps = rig.undo_steps;
    let place = text_place(&rig, id);
    rig.click(place);
    rig.settle();
    rig.frame(vec![Event::Text("sup".to_owned())]);
    rig.frame(vec![Event::Text("port".to_owned())]);
    assert_eq!(rig.undo_steps, steps, "nothing is written while typing");
    assert_eq!(rig.last().text(), "");
    rig.key(Key::Enter);
    rig.settle();
    assert!(!rig.layer.is_editing_text());
    assert_eq!(rig.last().text(), "support");
    assert_eq!(rig.undo_steps, steps + 1, "one edit, one step");
    assert_eq!(rig.last().id(), id);
    assert_eq!(rig.last().tool(), Some(Tool::TrendLine));
    // The text now shows where it was invited, and a click on it edits it again.
    let place = text_place(&rig, id);
    rig.click(place);
    assert!(rig.layer.is_editing_text());
}

#[test]
fn escape_drops_the_edit_and_is_spent_on_it() {
    let (mut rig, id) = line_awaiting_text();
    let steps = rig.undo_steps;
    let place = text_place(&rig, id);
    rig.click(place);
    rig.settle();
    rig.frame(vec![Event::Text("never".to_owned())]);
    rig.escape_consumed = false;
    rig.key(Key::Escape);
    rig.settle();
    assert!(!rig.layer.is_editing_text());
    assert_eq!(rig.last().text(), "");
    assert_eq!(rig.undo_steps, steps);
    assert!(rig.escape_consumed, "so it does not also deselect the line");
    assert_eq!(rig.selected, vec![id]);
}

#[test]
fn keys_typed_into_the_editor_do_not_reach_the_chart() {
    let (mut rig, id) = line_awaiting_text();
    let place = text_place(&rig, id);
    rig.click(place);
    rig.settle();
    rig.frame(vec![Event::Text("x".to_owned())]);
    rig.key(Key::Backspace);
    rig.key(Key::Delete);
    assert_eq!(
        rig.drawings.len(),
        1,
        "Delete and Backspace edit the text, not the chart"
    );
    assert!(rig.layer.is_editing_text());
    // Return with the line selected and no editor open opens the properties; with it open it
    // keeps the text instead.
    rig.opened = None;
    rig.key(Key::Enter);
    rig.settle();
    assert_eq!(rig.opened, None);
}

#[test]
fn shift_return_adds_a_line_and_return_keeps_both() {
    let (mut rig, id) = line_awaiting_text();
    let place = text_place(&rig, id);
    rig.click(place);
    rig.settle();
    rig.frame(vec![Event::Text("one".to_owned())]);
    rig.modifiers = Modifiers::SHIFT;
    rig.key(Key::Enter);
    rig.modifiers = Modifiers::NONE;
    rig.settle();
    assert!(
        rig.layer.is_editing_text(),
        "Shift+Return does not end the edit"
    );
    rig.frame(vec![Event::Text("two".to_owned())]);
    rig.key(Key::Enter);
    rig.settle();
    assert_eq!(rig.last().text(), "one\ntwo");
}

#[test]
fn clearing_the_text_leaves_the_line_without_any() {
    let (mut rig, id) = line_awaiting_text();
    let plain = serde_json::to_value(rig.last()).unwrap();
    let place = text_place(&rig, id);
    rig.click(place);
    type_and_keep(&mut rig, "hi");
    assert_eq!(rig.last().text(), "hi");
    let place = text_place(&rig, id);
    rig.click(place);
    rig.settle();
    for _ in 0..2 {
        rig.key(Key::Backspace);
    }
    rig.key(Key::Enter);
    rig.settle();
    assert_eq!(rig.last().text(), "");
    assert_eq!(serde_json::to_value(rig.last()).unwrap(), plain);
}

#[test]
fn a_locked_line_offers_no_text_and_a_drawing_that_cannot_hold_text_none() {
    let (mut rig, id) = line_awaiting_text();
    let place = text_place(&rig, id);
    let mut locked = rig.last().clone();
    locked.set_locked(true);
    rig.drawings[0] = locked;
    rig.settle();
    rig.click(place);
    assert!(!rig.layer.is_editing_text());
    // A triangle has no text.
    let mut rig = Rig::with_tool(Tool::Triangle);
    for point in &POINTS[..3] {
        rig.click(*point);
    }
    rig.tool = Tool::Cursor;
    rig.selected = vec![rig.last().id()];
    rig.settle();
    assert!(rig.layer.text_boxes.is_empty());
    assert!(!rig.last().edits_text_in_place());
}

#[test]
fn the_edit_ends_when_the_line_is_deleted_under_it() {
    let (mut rig, id) = line_awaiting_text();
    let place = text_place(&rig, id);
    rig.click(place);
    rig.settle();
    rig.drawings.clear();
    rig.settle();
    assert!(!rig.layer.is_editing_text());
}

/// The selected line with its toolbar and invitation, the same with its text being edited, and
/// a selected pitchfork, as pictures. Run by hand with `DEGENVIEW_GALLERY_DIR` set.
#[test]
#[ignore = "writes images for a person to look at"]
fn gallery_of_the_selection_and_the_editor() {
    use crate::ui::render_tests::{Screen, gallery_dir};
    if gallery_dir().is_none() {
        return;
    }
    let size = vec2(1000.0, 400.0);
    let shoot = |rig: &mut Rig, name: &str, events: Vec<Vec<Event>>| {
        let mut screen = Screen::new(size);
        let mut last = None;
        let mut script = events.into_iter();
        for _ in 0..6 {
            let events = script.next().unwrap_or_default();
            last = Some(screen.run(events, |ui| {
                let response = ui.allocate_rect(PLOT, Sense::click_and_drag());
                let proj = projection(&rig.data, &rig.scale);
                let mut frame = DrawingFrame::new(&rig.drawings, Tool::Cursor, None, 99)
                    .with_selection(rig.selected.clone())
                    .with_view(Timeframe::DAY_1, false);
                rig.layer.update(ui, &response, &proj, &mut frame);
                rig.layer.paint(&ui.painter().clone(), &proj, &frame);
                rig.layer.overlay(ui, &proj, &mut frame);
                if let Some(select) = frame.select.take() {
                    rig.selected = select;
                }
            }));
        }
        screen.save(name, last.expect("a frame"));
    };
    let (mut rig, id) = line_awaiting_text();
    shoot(&mut rig, "selected-line-invites-text", Vec::new());
    let place = text_place(&rig, id);
    let button = |pressed| Event::PointerButton {
        pos: place,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    };
    shoot(
        &mut rig,
        "text-editor-open",
        vec![
            vec![Event::PointerMoved(place)],
            vec![button(true)],
            vec![button(false)],
            Vec::new(),
            vec![Event::Text("support".to_owned())],
        ],
    );
    let mut fork = Rig::with_tool(Tool::Pitchfork);
    for point in &POINTS[..3] {
        fork.click(*point);
    }
    fork.tool = Tool::Cursor;
    fork.selected = vec![fork.last().id()];
    shoot(&mut fork, "selected-pitchfork", Vec::new());
    for (tool, name) in [
        (Tool::XabcdPattern, "selected-xabcd"),
        (Tool::ElliottImpulse, "selected-impulse"),
        (Tool::TimeCycles, "selected-time-cycles"),
        (Tool::LongPosition, "selected-long-position"),
        (Tool::PositionForecast, "selected-position-forecast"),
        (Tool::AnchoredVwap, "selected-anchored-vwap"),
        (Tool::FixedRangeVolumeProfile, "selected-volume-profile"),
        (Tool::DateAndPriceRange, "selected-date-price-range"),
        (Tool::FibRetracement, "selected-fib-retracement"),
        (Tool::FibChannel, "selected-fib-channel"),
        (Tool::FibCircles, "selected-fib-circles"),
        (Tool::FibWedge, "selected-fib-wedge"),
        (Tool::Pitchfan, "selected-pitchfan"),
        (Tool::GannSquare, "selected-gann-square"),
        (Tool::GannFan, "selected-gann-fan"),
    ] {
        let mut rig = Rig::with_tool(tool);
        for point in &POINTS[..usize::from(match tool.spec().placement {
            Placement::Points(count) => count,
            _ => 1,
        })] {
            rig.click(*point);
        }
        rig.tool = Tool::Cursor;
        rig.selected = vec![rig.last().id()];
        shoot(&mut rig, name, Vec::new());
    }
}

#[test]
fn a_shape_held_square_on_a_wide_slot_keeps_a_bar_of_width() {
    // The fourth bar trades far more than the rest: its slot is several steps of an ordinary
    // one, which used to swallow the step to the next bar and drop the point back on the first.
    let mut data = candles();
    data[3].volume = 1000.0;
    let widths =
        crate::model::chart::viewport::BarWidths::by_volume(data.iter().map(|bar| bar.volume))
            .expect("volume");
    let scale = scale(false);
    let proj = Projection {
        widths: Some(std::sync::Arc::new(widths)),
        ..projection(&data, &scale)
    };
    let from = pos2(proj.x_at_index(3.0), 200.0);
    assert!(proj.width_at(3.0) > 2.0 * proj.slot_width, "a wide slot");
    for (toward, index) in [(1.0, 4.0), (-1.0, 2.0)] {
        let held = proj.on_column(from, pos2(from.x + 30.0 * toward, 230.0));
        assert!(
            (held.x - proj.x_at_index(index)).abs() < 0.01,
            "{toward}: {held:?}"
        );
    }
}

// MARK: Drawings on script panes

fn pane_projection<'a>(data: &'a [Kline], scale: &'a PriceScale, pane: u64) -> Projection<'a> {
    use crate::model::chart::value_format::ValueFormat;

    let format = ValueFormat::Fixed(2);
    Projection {
        format: format.price_format(),
        pane: Some(pane),
        pane_format: Some(format),
        point_value: 1.0,
        ..projection(data, scale)
    }
}

#[test]
fn a_pane_projection_keys_on_its_surface_and_value_format() {
    let data = candles();
    let scale = scale(false);
    let main = projection(&data, &scale);
    let pane = pane_projection(&data, &scale, 7);
    assert_ne!(main.key(), pane.key(), "the pane is part of the key");
    let other = pane_projection(&data, &scale, 8);
    assert_ne!(pane.key(), other.key(), "another pane is another key");
    let fixed = {
        use crate::model::chart::value_format::ValueFormat;
        let format = ValueFormat::Fixed(4);
        Projection {
            format: format.price_format(),
            pane_format: Some(format),
            ..pane_projection(&data, &scale, 7)
        }
    };
    assert_ne!(
        pane.key(),
        fixed.key(),
        "the pane's format is part of the key"
    );
    assert_eq!(pane.value_text(12.345), "12.35");
    assert_eq!(pane.axis_tag_label(12.345), "12.35");
}

#[test]
fn the_magnet_in_a_pane_uses_the_pane_scale_without_snapping_to_candle_prices() {
    let data = candles();
    let scale = scale(false);
    let pane = pane_projection(&data, &scale, 7);
    // Bar 2's slot centre, at a value that is not any of its OHLC prices.
    let point = pos2(250.0, scale.y(95.0));
    let (anchor, snapped) = pane.bar_anchor(point, MagnetMode::Strong);
    assert!(!snapped, "no OHLC magnet in a pane");
    assert_eq!(
        anchor.time_ms, 120_000,
        "time still lands on the bar's slot"
    );
    assert!((anchor.price - 95.0).abs() < 1e-6, "{anchor:?}");
    // A main projection still snaps to the bar's prices.
    let main = projection(&data, &scale);
    let (snapped_anchor, took) = main.bar_anchor(point, MagnetMode::Strong);
    assert!(took);
    assert!(
        (snapped_anchor.price - 100.0).abs() < 1e-6,
        "{snapped_anchor:?}"
    );
}

#[test]
fn hit_testing_and_painting_one_surface_leave_the_others_alone() {
    let data = candles();
    let scale = scale(false);
    let main_proj = projection(&data, &scale);
    let pane_proj = pane_projection(&data, &scale, 7);
    let mut main_line = trend_line(8, false);
    main_line.set_pane(None);
    let mut pane_line = trend_line(7, false);
    pane_line.set_pane(Some(7));
    let stored = vec![main_line, pane_line];
    let mut frame = DrawingFrame::new(&stored, Tool::Cursor, None, 9);
    let mut layer = DrawingLayer::default();
    let on_line = pos2(250.0, 200.0);
    assert!(layer.hit_test(&frame, on_line, &pane_proj, true).is_some());
    assert!(
        layer.hit_test(&frame, on_line, &main_proj, true).is_some(),
        "the main line is hit on main at its own screen place"
    );
    // On a projection they do not belong to, neither is picked.
    frame.drawings = std::borrow::Cow::Borrowed(&stored[..1]);
    assert!(
        layer.hit_test(&frame, on_line, &pane_proj, true).is_none(),
        "a main drawing is never picked on a pane"
    );
    frame.drawings = std::borrow::Cow::Borrowed(&stored[1..]);
    assert!(
        layer.hit_test(&frame, on_line, &main_proj, true).is_none(),
        "a pane drawing is never picked on main"
    );

    // Painting a surface builds only that surface's screen shapes.
    let ctx = egui::Context::default();
    let mut frame = DrawingFrame::new(&stored, Tool::Cursor, None, 9);
    let mut layer = DrawingLayer::default();
    let mut output = ctx.run_ui(RawInput::default(), |ui| {
        layer.begin_paint_frame(&[None, Some(7)], &stored);
        layer.paint_surface(ui.painter(), &main_proj, &frame);
        assert!(layer.cache.contains_key(&8));
        assert!(
            !layer.cache.contains_key(&7),
            "no pane shape on the main pass"
        );
        layer.paint_surface(ui.painter(), &pane_proj, &frame);
        layer.end_paint_frame();
    });
    output.textures_delta.clear();
    assert!(layer.cache.contains_key(&7));

    // A later frame without that pane drops its cache, text-box and plate entries at the frame
    // start, while the main surface's entries stay.
    layer.text_boxes.insert(
        7,
        super::draw::TextBox {
            center: pos2(0.0, 0.0),
            size: vec2(1.0, 1.0),
            angle: 0.0,
        },
    );
    layer.plates.insert(7, vec![Rect::NOTHING]);
    assert!(layer.text_boxes.contains_key(&7) && layer.plates.contains_key(&7));
    let mut output = ctx.run_ui(RawInput::default(), |ui| {
        layer.begin_paint_frame(&[None], &stored);
        layer.end_paint_frame();
        let _ = ui;
    });
    output.textures_delta.clear();
    assert!(
        !layer.cache.contains_key(&7),
        "a vanished pane's cached shape is dropped"
    );
    assert!(
        !layer.text_boxes.contains_key(&7) && !layer.plates.contains_key(&7),
        "a vanished pane's text boxes and plates are dropped"
    );
    assert!(
        layer.cache.contains_key(&8),
        "another active surface's cached shape stays"
    );
    let _ = &mut frame;
}

#[test]
fn pending_content_does_not_preview_when_the_pointer_is_over_a_pane() {
    use crate::model::chart::value_format::ValueFormat;
    for tool in [Tool::Image, Tool::Post] {
        let data = candles();
        let scale = scale(false);
        let main_proj = projection(&data, &scale);
        let pane_scale = PriceScale::linear(0.0, 100.0, 410.0, 90.0);
        let pane_proj = Projection {
            plot: Rect::from_min_max(pos2(0.0, 410.0), pos2(1000.0, 500.0)),
            scale: &pane_scale,
            pane: Some(7),
            format: ValueFormat::Fixed(2).price_format(),
            pane_format: Some(ValueFormat::Fixed(2)),
            ..projection(&data, &scale)
        };
        let stored: Vec<Drawing> = Vec::new();
        let mut frame = DrawingFrame::new(&stored, tool, None, 1)
            .with_pending_content(Some(sample_content(tool)));
        let mut layer = DrawingLayer::default();
        let ctx = egui::Context::default();
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 500.0))),
            events: vec![Event::PointerMoved(pos2(250.0, 450.0))],
            ..Default::default()
        };
        let panes = [pane_proj];
        let mut output = ctx.run_ui(input, |ui| {
            let response = ui.allocate_rect(
                Rect::from_min_size(pos2(0.0, 0.0), vec2(1000.0, 500.0)),
                Sense::click_and_drag(),
            );
            layer.update_with(ui, &response, Some(&main_proj), &panes, &mut frame);
        });
        output.textures_delta.clear();
        let mut painted = ctx.run_ui(RawInput::default(), |ui| {
            layer.paint_surface(ui.painter(), &main_proj, &frame);
        });
        painted.textures_delta.clear();
        assert!(
            painted.shapes.is_empty(),
            "{tool:?} preview must not paint on main while the pointer is over a pane: {:?}",
            painted.shapes
        );
    }
}

#[test]
fn an_open_draft_on_a_vanished_pane_is_abandoned_instead_of_committed() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let draft = Draft {
        tool: Tool::Polyline,
        pane: Some(7),
        placed: vec![anchor(0, 1.0), anchor(60_000, 2.0)],
        rubber: anchor(60_000, 2.0),
        dragging: false,
        opening_press: None,
    };
    let stored: Vec<Drawing> = Vec::new();
    let mut frame = DrawingFrame::new(&stored, Tool::Cursor, None, 8);
    let mut layer = DrawingLayer {
        gesture: Some(Gesture::Draft(draft)),
        ..Default::default()
    };
    // Neither the main projection nor an empty pane list may commit the pane draft.
    layer.release_with(&mut frame, Some(&proj), &[]);
    assert!(layer.gesture.is_none(), "the draft is dropped");
    assert!(frame.commands.is_empty(), "nothing is committed elsewhere");
}

#[test]
fn a_pane_price_line_offers_no_alert_while_a_main_one_does() {
    let data = candles();
    let scale = scale(false);
    let proj = projection(&data, &scale);
    let make = |pane: Option<u64>| {
        let mut line = Drawing::build(
            Tool::HorizontalLine,
            7,
            &[anchor(120_000, 100.0)],
            Tool::HorizontalLine.default_style(),
        )
        .unwrap();
        line.set_pane(pane);
        line
    };
    assert!(menu::is_price_line(&make(None)));
    assert!(!menu::is_price_line(&make(Some(3))));

    let pane_line = make(Some(3));
    let stored = vec![pane_line.clone()];
    let mut frame = DrawingFrame::new(&stored, Tool::Cursor, None, 8);
    let mut layer = DrawingLayer::default();
    layer.run(
        menu::Action::Alert,
        &[7],
        None,
        &mut frame,
        &projection(&data, &scale),
    );
    // `run` filters by the projection's surface; on its own pane it still refuses the alert.
    let pane_scale = scale.clone();
    let pane_proj = pane_projection(&data, &pane_scale, 3);
    layer.run(menu::Action::Alert, &[7], None, &mut frame, &pane_proj);
    assert!(frame.alert_price.is_none(), "no alert from a pane drawing");
    assert!(
        frame.alert_line.is_none(),
        "no line alert from a pane drawing"
    );

    // A main horizontal line still asks for the alert editor.
    let main_line = make(None);
    let stored = vec![main_line];
    let mut frame = DrawingFrame::new(&stored, Tool::Cursor, None, 8);
    layer.run(menu::Action::Alert, &[7], None, &mut frame, &proj);
    assert_eq!(frame.alert_price, Some(100.0));
    assert!(frame.alert_line.is_none());
}
