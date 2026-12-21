//! A move of drawings under way on a chart, and what the workspace does around it.

use crate::model::{Anchor, Drawing, DrawingCommand, Tool};
use crate::service::work_queue::wait_until;
use crate::workspace::chart::snapshot::select_tests::{HOUR, Rig};
use eframe::egui::{Event, Key, Modifiers};

fn arrow(pressed: bool) -> Event {
    Event::Key {
        key: Key::ArrowRight,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn key(key: Key, pressed: bool) -> Event {
    Event::Key {
        key,
        physical_key: None,
        pressed,
        repeat: false,
        modifiers: Modifiers::NONE,
    }
}

fn line(id: u64, price: f64) -> Drawing {
    let at = |bar: i64| Anchor {
        time_ms: bar * HOUR,
        price,
    };
    Drawing::build(
        Tool::TrendLine,
        id,
        &[at(270), at(285)],
        Tool::TrendLine.default_style(),
    )
    .expect("a trend line")
}

fn starts(rig: &Rig) -> Vec<i64> {
    rig.workspace.charts[0]
        .drawings
        .iter()
        .map(|drawing| drawing.anchors()[0].time_ms / HOUR)
        .collect()
}

#[test]
fn undo_during_a_held_arrow_takes_back_that_move_and_no_other_edit() {
    let mut rig = Rig::new(&["BTCUSDT"]);
    let chart = rig.ids[0];
    rig.workspace.apply_drawing_commands(
        chart,
        vec![
            DrawingCommand::Add(line(1, 150.0)),
            DrawingCommand::Add(line(2, 160.0)),
        ],
    );
    // An edit of the second line, then a move of the first that is still under way.
    let edited = line(2, 165.0);
    rig.workspace.apply_drawing_commands(
        chart,
        vec![DrawingCommand::Replace {
            id: 2,
            drawing: edited.clone(),
        }],
    );
    rig.workspace.tools.select(chart, vec![1]);
    rig.frame(vec![arrow(true)]);

    let ctx = rig.ctx.clone();
    rig.workspace.undo(&ctx);
    rig.frame(vec![arrow(false)]);
    rig.settle();

    assert_eq!(starts(&rig), [270, 270], "the move is what was taken back");
    let drawings = &rig.workspace.charts[0].drawings;
    assert_eq!(drawings[1].anchors(), edited.anchors(), "the edit stays");

    // And it is there to redo.
    rig.workspace.redo(&ctx);
    assert_eq!(starts(&rig), [271, 270]);
}

#[test]
fn a_pane_drawings_nudge_moves_on_its_pane_scale_and_undoes_with_its_pane() {
    let mut rig = Rig::new(&["BTCUSDT"]);
    let chart = rig.ids[0];
    // A percent pane whose own format prints one decimal: one nudge is one percent point.
    let script =
        "//@version=6\nindicator(\"Pane\", format = format.percent, precision = 1)\nplot(close)\n";
    let pane = rig.workspace.charts[0]
        .chart
        .add_pine_instance(None, "Pane", script);
    wait_until("the pane script did not finish", || {
        rig.frame(Vec::new());
        rig.workspace.charts[0].chart.pine_status(pane).is_some()
    });
    assert_eq!(rig.workspace.charts[0].chart.pane_count(), 1);
    rig.settle();
    let mut drawing = line(1, 50.0);
    drawing.set_pane(Some(pane));
    rig.workspace
        .apply_drawing_commands(chart, vec![DrawingCommand::Add(drawing)]);
    rig.workspace.tools.select(chart, vec![1]);
    rig.settle();
    let before = rig.workspace.charts[0]
        .drawings
        .iter()
        .next()
        .unwrap()
        .clone();

    rig.frame(vec![key(Key::ArrowUp, true)]);
    rig.frame(vec![key(Key::ArrowUp, false)]);
    rig.settle();
    let moved = rig.workspace.charts[0]
        .drawings
        .iter()
        .next()
        .unwrap()
        .clone();
    assert_eq!(moved.pane(), Some(pane), "the move keeps the pane binding");
    assert_eq!(moved.anchors()[0].time_ms, before.anchors()[0].time_ms);
    assert!(
        (moved.anchors()[0].price - before.anchors()[0].price - 0.1).abs() < 1e-9,
        "one percent point on the pane's own format: {} -> {}",
        before.anchors()[0].price,
        moved.anchors()[0].price
    );
    assert!(
        (moved.anchors()[1].price - before.anchors()[1].price - 0.1).abs() < 1e-9,
        "the whole pane drawing moves by one point"
    );

    let ctx = rig.ctx.clone();
    rig.workspace.undo(&ctx);
    let undone = rig.workspace.charts[0]
        .drawings
        .iter()
        .next()
        .unwrap()
        .clone();
    assert_eq!(
        undone.anchors(),
        before.anchors(),
        "undo puts the pane move back"
    );
    assert_eq!(undone.pane(), Some(pane));
    rig.workspace.redo(&ctx);
    let redone = rig.workspace.charts[0]
        .drawings
        .iter()
        .next()
        .unwrap()
        .clone();
    assert_eq!(redone.anchors(), moved.anchors(), "redo puts it back again");
    assert_eq!(redone.pane(), Some(pane));
}

#[test]
fn a_dangling_pane_drawing_is_not_nudged_on_the_main_chart() {
    let mut rig = Rig::new(&["BTCUSDT"]);
    let chart = rig.ids[0];
    let mut drawing = line(1, 50.0);
    drawing.set_pane(Some(999));
    rig.workspace
        .apply_drawing_commands(chart, vec![DrawingCommand::Add(drawing.clone())]);
    rig.workspace.tools.select(chart, vec![1]);
    rig.settle();
    let undo_before = rig.workspace.history.can_undo();
    assert!(undo_before);
    rig.frame(vec![arrow(true)]);
    rig.frame(vec![arrow(false)]);
    rig.settle();
    let kept = rig.workspace.charts[0]
        .drawings
        .iter()
        .next()
        .unwrap()
        .clone();
    assert_eq!(kept.anchors(), drawing.anchors());
    assert_eq!(kept.pane(), Some(999));
}

#[test]
fn a_move_made_from_a_drawing_changed_since_is_not_stored() {
    let mut rig = Rig::new(&["BTCUSDT"]);
    let chart = rig.ids[0];
    rig.workspace
        .apply_drawing_commands(chart, vec![DrawingCommand::Add(line(1, 170.0))]);

    // The move started from the line as it was before another writer changed it.
    rig.workspace.apply_drawing_commands(
        chart,
        vec![DrawingCommand::ReplaceUnchanged(vec![(
            line(1, 150.0),
            line(1, 155.0),
        )])],
    );

    let drawings = &rig.workspace.charts[0].drawings;
    assert_eq!(drawings[0].anchors(), line(1, 170.0).anchors());
}
