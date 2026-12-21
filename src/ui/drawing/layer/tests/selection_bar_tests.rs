//! The selected drawing's floating toolbar: its grip, the remembered app-wide place, and how
//! it stays inside the surface it is drawn on (the main plot or a script pane).

use super::*;
use crate::model::drawings::favorites::{BarPlacement, Region};
use crate::model::drawings::selection_bar::SelectionBarPrefs;

fn region(rect: Rect) -> Region {
    Region {
        origin: [rect.min.x, rect.min.y],
        size: [rect.width(), rect.height()],
    }
}

fn share_of(rect: Rect, area: Rect) -> (f32, f32) {
    let free = vec2(
        (area.width() - rect.width()).max(0.0),
        (area.height() - rect.height()).max(0.0),
    );
    (
        if free.x > 0.0 {
            (rect.min.x - area.left()) / free.x
        } else {
            0.0
        },
        if free.y > 0.0 {
            (rect.min.y - area.top()) / free.y
        } else {
            0.0
        },
    )
}

/// A chart whose selected rectangle belongs to a script pane at `pane_plot`.
fn pane_rig(prefs: SelectionBarPrefs, pane_plot: Rect) -> (Rig, u64) {
    let pane = 7;
    let mut rig = Rig::new();
    rig.scale = PriceScale::linear(80.0, 120.0, pane_plot.top(), pane_plot.height());
    let mut drawing = Drawing::build(
        Tool::Rectangle,
        1,
        &[anchor(0, 97.0), anchor(60_000, 103.0)],
        Tool::Rectangle.default_style(),
    )
    .expect("a rectangle");
    drawing.set_pane(Some(pane));
    rig.drawings = vec![drawing];
    rig.selected = vec![1];
    rig.selection_bar = prefs;
    rig.toolbar_pane = Some(pane);
    rig.toolbar_plot = pane_plot;
    rig.settle();
    (rig, 1)
}

#[test]
fn a_new_selection_with_a_different_toolbar_width_is_placed_for_its_own_size_on_the_first_frame() {
    let mut rig = Rig::new();
    let rect_id = rig.rect_with(0.0);
    let line = Drawing::build(
        Tool::HorizontalLine,
        2,
        &[anchor(60_000, 95.0)],
        Tool::HorizontalLine.default_style(),
    )
    .expect("a horizontal line");
    rig.drawings.push(line);
    let line_id = 2;
    rig.selection_bar = SelectionBarPrefs {
        placement: Some(BarPlacement { x: 0.3, y: 0.4 }),
    };
    rig.selected = vec![rect_id];
    rig.settle();
    let rectangle_bar = rig.toolbar_rect().expect("shown for the rectangle");

    // One frame only: the new selection's own width must place it at its saved share at once.
    rig.selected = vec![line_id];
    rig.frame(Vec::new());
    let line_bar = rig.toolbar_rect().expect("shown for the line");
    assert_ne!(
        rectangle_bar.width(),
        line_bar.width(),
        "the two tools do not share a width"
    );
    let area = rig.toolbar_area();
    let expected = rig
        .selection_bar
        .resolve(region(area), [line_bar.width(), line_bar.height()])
        .expect("a saved place");
    assert!(
        (line_bar.min.x - expected[0]).abs() < 1.0,
        "{line_bar:?}, expected x {}",
        expected[0]
    );
    assert!(
        (line_bar.min.y - expected[1]).abs() < 1.0,
        "{line_bar:?}, expected y {}",
        expected[1]
    );
}

#[test]
fn before_a_drag_the_toolbar_floats_above_the_selection_and_a_grip_click_does_nothing() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let bounds = rig.screen_of(id).bounds;
    let toolbar = rig.toolbar_rect().expect("the toolbar is shown");
    assert!(
        toolbar.bottom() <= bounds.top() + 1.0,
        "{toolbar:?} is not above {bounds:?}"
    );
    assert!((toolbar.center().x - bounds.center().x).abs() < 1.0);
    assert!((toolbar.bottom() - (bounds.top() - 8.0)).abs() < 2.0);
    assert!(rig.nodes.find("Move drawing toolbar").is_some());

    let grip = rig.grip_center();
    let undo_before = rig.undo_steps;
    rig.click(grip);
    rig.settle();
    assert_eq!(rig.toolbar_rect(), Some(toolbar), "a click moved nothing");
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());
    assert_eq!(rig.undo_steps, undo_before);
    assert_eq!(rig.selected, vec![id]);
}

#[test]
fn dragging_the_grip_moves_the_toolbar_and_saves_its_place_for_other_drawings_and_tools() {
    let mut rig = Rig::new();
    let first = rig.rect_with(0.0);
    rig.selected = vec![first];
    rig.settle();
    let before = rig.toolbar_rect().expect("shown");
    let delta = vec2(80.0, -60.0);
    rig.drag_grip_by(delta, PointerButton::Primary);
    let after = rig.toolbar_rect().expect("shown after the drag");
    assert!(
        (after.min.x - (before.min.x + delta.x)).abs() < 2.0,
        "{before:?} -> {after:?}"
    );
    assert!((after.min.y - (before.min.y + delta.y)).abs() < 2.0);
    let saved = rig.selection_bar_moved.expect("the place was saved");
    assert_eq!(rig.selection_bar, saved);
    let place = saved.placement.expect("a saved placement");
    assert!(place.x > 0.0 && place.x < 1.0, "{place:?}");
    assert!(place.y > 0.0 && place.y < 1.0, "{place:?}");

    // The place is resolved with the toolbar's actual size, not left where the drag painted it.
    let area = rig.toolbar_area();
    let expected = saved
        .resolve(region(area), [after.width(), after.height()])
        .expect("a place");
    assert!((after.min.x - expected[0]).abs() < 1.0, "{after:?}");
    assert!((after.min.y - expected[1]).abs() < 1.0, "{after:?}");

    // Another drawing of the same tool at another place opens the toolbar at the saved share,
    // independent of its bounds.
    let mut shifted = Rig::new();
    shifted.selection_bar = rig.selection_bar;
    let other = shifted.rect_with(200.0);
    shifted.selected = vec![other];
    shifted.settle();
    let other_rect = shifted.toolbar_rect().expect("shown for the other drawing");
    assert!(
        (other_rect.min - after.min).length() < 1.0,
        "{other_rect:?} vs {after:?}"
    );
    assert!(other_rect.center().x < shifted.screen_of(other).bounds.left());
    assert_eq!(shifted.selection_bar_moved, None, "reading saved nothing");

    // Another tool, with controls of its own width, also opens at the same share.
    let mut line = Rig::with_tool(Tool::TrendLine);
    line.selection_bar = rig.selection_bar;
    line.click(POINTS[0]);
    line.click(POINTS[1]);
    line.tool = Tool::Cursor;
    line.selected = vec![line.last().id()];
    line.settle();
    let line_rect = line.toolbar_rect().expect("shown for the trend line");
    let area = line.toolbar_area();
    let expected = saved
        .resolve(region(area), [line_rect.width(), line_rect.height()])
        .expect("a place");
    assert!(
        (line_rect.min.x - expected[0]).abs() < 1.0,
        "{line_rect:?} at {:?}",
        line_rect.min
    );
    assert!((line_rect.min.y - expected[1]).abs() < 1.0);
}

#[test]
fn a_plain_click_or_another_pointer_button_on_the_grip_does_nothing() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let before = rig.toolbar_rect().expect("shown");

    let grip = rig.grip_center();
    rig.click(grip);
    rig.settle();
    assert_eq!(rig.toolbar_rect(), Some(before));
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());

    for button in [PointerButton::Secondary, PointerButton::Middle] {
        let mut other = Rig::new();
        let id = other.rect_with(0.0);
        other.selected = vec![id];
        other.settle();
        let start = other.toolbar_rect().expect("shown");
        other.drag_grip_by(vec2(120.0, 60.0), button);
        assert_eq!(
            other.toolbar_rect(),
            Some(start),
            "{button:?} moved the toolbar"
        );
        assert!(other.selection_bar.placement.is_none());
        assert!(
            other.selection_bar_moved.is_none(),
            "{button:?} saved a place"
        );
    }
}

#[test]
fn a_button_on_the_toolbar_still_works_and_a_drag_from_it_does_not_move_the_toolbar() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let before = rig.toolbar_rect().expect("shown");

    // Drag from a button's middle: it is not the grip.
    let at = rig.label_center("Duplicate");
    rig.move_to(at);
    rig.frame(vec![rig.button(at, true, PointerButton::Primary)]);
    for step in 1..=5 {
        rig.move_to(at + vec2(20.0, 12.0) * step as f32);
    }
    let end = at + vec2(100.0, 60.0);
    rig.frame(vec![rig.button(end, false, PointerButton::Primary)]);
    rig.settle();
    assert_eq!(rig.toolbar_rect(), Some(before));
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());

    // A click on Settings still opens the drawing's properties.
    rig.opened = None;
    rig.click_label("Settings");
    assert_eq!(rig.opened, Some(id));
    assert!(rig.selection_bar_moved.is_none());
}

#[test]
fn escape_cancels_a_grip_drag_and_puts_the_toolbar_back() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let before = rig.toolbar_rect().expect("shown");
    let grip = rig.grip_center();
    rig.move_to(grip);
    rig.frame(vec![rig.button(grip, true, PointerButton::Primary)]);
    let mut at = grip;
    for step in 1..=4 {
        at = grip + vec2(25.0, 15.0) * step as f32;
        rig.move_to(at);
    }
    let moved = rig.toolbar_rect().expect("still shown");
    assert!(
        (moved.min.x - before.min.x).abs() > 20.0,
        "the drag moved the toolbar live: {before:?} -> {moved:?}"
    );

    rig.frame(vec![Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]);
    rig.frame(vec![rig.button(at, false, PointerButton::Primary)]);
    rig.settle();
    assert_eq!(rig.toolbar_rect(), Some(before), "the toolbar came back");
    assert!(rig.escape_consumed, "Escape was spent on the drag");
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());
    assert_eq!(rig.selected, vec![id]);
}

#[test]
fn escape_in_the_frame_the_drag_starts_cancels_it_and_keeps_the_selection() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let before = rig.toolbar_rect().expect("shown");
    let grip = rig.grip_center();
    rig.move_to(grip);
    rig.frame(vec![rig.button(grip, true, PointerButton::Primary)]);
    let at = grip + vec2(80.0, 40.0);
    rig.escape_consumed = false;
    rig.frame(vec![
        Event::PointerMoved(at),
        Event::Key {
            key: Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Modifiers::NONE,
        },
    ]);
    assert!(rig.escape_consumed, "Escape was spent on the drag");
    assert_eq!(rig.selected, vec![id], "the selection stayed");
    assert_eq!(rig.toolbar_rect(), Some(before));
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());
    assert!(
        !rig.ctx.input(|input| input.key_pressed(Key::Escape)),
        "Escape was taken from the frame"
    );

    // Further movement with the button still held does not start a drag afterwards.
    let later = at + vec2(40.0, 20.0);
    rig.move_to(later);
    rig.frame(vec![rig.button(later, false, PointerButton::Primary)]);
    rig.settle();
    assert_eq!(rig.toolbar_rect(), Some(before));
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());
    assert_eq!(rig.selected, vec![id]);
}

#[test]
fn escape_in_the_frame_a_long_hold_starts_the_drag_cancels_it() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let before = rig.toolbar_rect().expect("shown");
    let grip = rig.grip_center();
    rig.move_to(grip);
    let press_time = rig.time + 0.1;
    rig.frame(vec![rig.button(grip, true, PointerButton::Primary)]);
    // Held still, the pointer becomes decidedly a drag after `max_click_duration` (0.8 s).
    // Keep the earlier frames inside that duration, then cross it in the Escape frame.
    for _ in 0..7 {
        rig.frame(Vec::new());
    }
    assert_eq!(rig.toolbar_rect(), Some(before));
    rig.time = press_time + 0.75;
    rig.escape_consumed = false;
    rig.frame(vec![Event::Key {
        key: Key::Escape,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: Modifiers::NONE,
    }]);
    assert!(rig.escape_consumed, "Escape was spent on the held drag");
    assert_eq!(rig.selected, vec![id], "the selection stayed");
    assert_eq!(rig.toolbar_rect(), Some(before));
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());
    assert!(
        !rig.ctx.input(|input| input.key_pressed(Key::Escape)),
        "Escape was taken from the frame"
    );

    rig.frame(vec![rig.button(grip, false, PointerButton::Primary)]);
    rig.settle();
    assert_eq!(rig.toolbar_rect(), Some(before));
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());
    assert_eq!(rig.selected, vec![id]);
}

#[test]
fn a_drag_cut_short_by_the_selection_or_the_panel_going_away_is_not_saved() {
    // The selection is let go while the grip is held.
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let before = rig.toolbar_rect().expect("shown");
    let grip = rig.grip_center();
    rig.move_to(grip);
    rig.frame(vec![rig.button(grip, true, PointerButton::Primary)]);
    let mut at = grip;
    for step in 1..=4 {
        at = grip + vec2(25.0, 15.0) * step as f32;
        rig.move_to(at);
    }
    assert_ne!(rig.toolbar_rect(), Some(before));
    rig.selected.clear();
    rig.settle();
    assert!(
        rig.nodes.find("Move drawing toolbar").is_none(),
        "no selection, no toolbar"
    );
    rig.frame(vec![rig.button(at, false, PointerButton::Primary)]);
    rig.selected = vec![id];
    rig.settle();
    assert_eq!(rig.toolbar_rect(), Some(before));
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());
}

#[test]
fn a_drag_whose_button_was_lost_is_dropped_even_while_the_toolbar_is_drawn() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let before = rig.toolbar_rect().expect("shown");
    let panel = egui::Id::unique("drawing-toolbar");
    menu::keep_drag(&rig.ctx, panel.with("drag"), before.min + vec2(40.0, 30.0));
    // No button is down on the next frame: the stale drag is dropped and nothing is saved.
    rig.move_to(pos2(300.0, 250.0));
    rig.settle();
    assert_eq!(rig.toolbar_rect(), Some(before));
    assert!(rig.selection_bar.placement.is_none());
    assert!(rig.selection_bar_moved.is_none());
}

#[test]
fn dragging_past_a_corner_clamps_the_toolbar_inside_the_plot_with_its_margin() {
    let mut rig = Rig::new();
    let id = rig.rect_with(0.0);
    rig.selected = vec![id];
    rig.settle();
    let area = rig.toolbar_area();

    rig.drag_grip_by(vec2(3000.0, 3000.0), PointerButton::Primary);
    let corner = rig.toolbar_rect().expect("shown");
    assert!(corner.min.x >= area.left() - 1.0, "{corner:?} in {area:?}");
    assert!(corner.min.y >= area.top() - 1.0, "{corner:?} in {area:?}");
    assert!(
        (corner.max.x - area.right()).abs() < 1.5,
        "{corner:?} in {area:?}"
    );
    assert!(
        (corner.max.y - area.bottom()).abs() < 1.5,
        "{corner:?} in {area:?}"
    );
    assert_eq!(
        rig.selection_bar.placement,
        Some(BarPlacement { x: 1.0, y: 1.0 })
    );

    rig.drag_grip_by(vec2(-4000.0, -4000.0), PointerButton::Primary);
    let corner = rig.toolbar_rect().expect("shown");
    assert!(
        (corner.min - area.min).length() < 1.5,
        "{corner:?} in {area:?}"
    );
    assert_eq!(
        rig.selection_bar.placement,
        Some(BarPlacement { x: 0.0, y: 0.0 })
    );
}

#[test]
fn the_same_place_is_used_in_a_pane_and_comes_back_in_the_main_chart() {
    // Moved in the main chart: a pane drawing opens the toolbar at the same share.
    let mut main = Rig::new();
    let id = main.rect_with(0.0);
    main.selected = vec![id];
    main.settle();
    main.drag_grip_by(vec2(80.0, -60.0), PointerButton::Primary);
    let saved = main.selection_bar;
    let place = saved.placement.expect("saved in main");
    assert!(place.x > 0.0 && place.x < 1.0 && place.y > 0.0 && place.y < 1.0);

    let pane_plot = Rect::from_min_max(pos2(100.0, 220.0), pos2(900.0, 380.0));
    let (pane, _) = pane_rig(saved, pane_plot);
    let pane_area = pane.toolbar_area();
    let pane_rect = pane.toolbar_rect().expect("shown in the pane");
    let (x, y) = share_of(pane_rect, pane_area);
    assert!((x - place.x).abs() < 0.01, "{x} vs {place:?}");
    assert!((y - place.y).abs() < 0.01, "{y} vs {place:?}");

    // Moved in the pane: the main chart opens the toolbar at the same share.
    let mut pane = pane;
    let before = pane_rect;
    pane.drag_grip_by(vec2(40.0, 30.0), PointerButton::Primary);
    let after = pane.toolbar_rect().expect("shown after the pane drag");
    assert_ne!(after, before);
    let saved = pane.selection_bar;
    let place = saved.placement.expect("saved in the pane");

    let mut main = Rig::new();
    main.selection_bar = saved;
    let id = main.rect_with(0.0);
    main.selected = vec![id];
    main.settle();
    let main_area = main.toolbar_area();
    let main_rect = main.toolbar_rect().expect("shown in main again");
    let (x, y) = share_of(main_rect, main_area);
    assert!((x - place.x).abs() < 0.01, "{x} vs {place:?}");
    assert!((y - place.y).abs() < 0.01, "{y} vs {place:?}");
}

#[test]
fn a_pane_clamps_the_saved_place_inside_its_plot_and_a_toolbar_bigger_than_it_sticks_to_the_top_left()
 {
    let pane_plot = Rect::from_min_max(pos2(100.0, 220.0), pos2(900.0, 380.0));
    let bottom_right = SelectionBarPrefs {
        placement: Some(BarPlacement { x: 1.0, y: 1.0 }),
    };
    let (pane, _) = pane_rig(bottom_right, pane_plot);
    let area = pane.toolbar_area();
    let rect = pane.toolbar_rect().expect("shown in the pane");
    assert!(rect.min.x >= area.left() - 1.0, "{rect:?} in {area:?}");
    assert!(rect.min.y >= area.top() - 1.0, "{rect:?} in {area:?}");
    assert!(
        (rect.max.x - area.right()).abs() < 1.5,
        "{rect:?} in {area:?}"
    );
    assert!(
        (rect.max.y - area.bottom()).abs() < 1.5,
        "{rect:?} in {area:?}"
    );

    // A pane smaller than the toolbar, and the main chart hidden as behind a maximized pane:
    // still drawn, pinned to the area's top-left corner, never hidden or out of the plot's inset.
    let tiny = Rect::from_min_max(pos2(100.0, 220.0), pos2(300.0, 250.0));
    for main_visible in [true, false] {
        let (mut rig, _) = pane_rig(bottom_right, tiny);
        rig.toolbar_main_visible = main_visible;
        rig.settle();
        let area = rig.toolbar_area();
        let rect = rig.toolbar_rect().expect("the toolbar is still shown");
        assert!(
            rect.width() > area.width() || rect.height() > area.height(),
            "the sample pane is smaller than the toolbar: {rect:?} in {area:?}"
        );
        assert!(
            (rect.min.x - area.left()).abs() < 1.5,
            "{rect:?} in {area:?}"
        );
        assert!(
            (rect.min.y - area.top()).abs() < 1.5,
            "{rect:?} in {area:?}"
        );
        assert!((rect.min.x - (tiny.left() + 4.0)).abs() < 1.5);
        assert!((rect.min.y - (tiny.top() + 4.0)).abs() < 1.5);
    }
}
