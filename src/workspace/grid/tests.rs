//! The grid's edges, driven by real pointer events over a drawn workspace; its presets, and the
//! charts copied into it and removed from it.

use crate::model::Tool;
use crate::model::chart::price_scale::PriceScaleMode;
use crate::model::drawings::favorites::BarPlacement;
use crate::model::drawings::filing::GroupTag;
use crate::model::portfolio::card::{CardKind, PortfolioCard};
use crate::model::{Anchor, Drawing};
use crate::workspace::ChartWorkspace;
use crate::workspace::chart::snapshot::select_tests::{Rig, SIZE};
use crate::workspace::test_support::{empty_workspace, rectangle};
use degenview_chart_core::grid::{PRESETS, reading_order};
use degenview_market_core::{DataSource, InstrumentId, Kline};
use eframe::egui::{Event, Id, Modifiers, PointerButton, Pos2, Rect, pos2, vec2};

/// A drawn grid that a screen reader can be asked about.
fn rig(symbols: &[&str]) -> Rig {
    let mut rig = Rig::new(symbols);
    rig.ctx.enable_accesskit();
    rig.settle();
    rig
}

fn column_edge(rig: &Rig) -> Pos2 {
    rig.label_at("Resize columns")
}

fn widths(rig: &Rig) -> (f32, f32) {
    (rig.frame_of(0).width(), rig.frame_of(1).width())
}

/// A rectangle around the last bars, inside the price range the chart draws.
fn visible_rectangle(candles: &[Kline], id: u64) -> Drawing {
    let last = candles.last().expect("candles");
    let start = candles[candles.len().saturating_sub(20)].open_time;
    Drawing::build(
        Tool::Rectangle,
        id,
        &[
            Anchor {
                time_ms: start,
                price: last.close - 4.0,
            },
            Anchor {
                time_ms: last.open_time,
                price: last.close + 4.0,
            },
        ],
        Tool::Rectangle.default_style(),
    )
    .expect("a rectangle")
}

#[test]
fn the_selection_toolbar_lives_in_the_grid_and_leaves_the_cards_under_it_working() {
    let mut rig = rig(&["BTCUSDT", "ETHUSDT"]);
    let index0 = rig.workspace.chart_index(rig.ids[0]).expect("chart 0");
    let drawing = visible_rectangle(&rig.workspace.charts[index0].candles, 1);
    *rig.workspace.charts[index0].drawings.shown_mut() = vec![drawing];
    rig.workspace.select_drawings(rig.ids[0], vec![1]);
    rig.settle();

    let id0 = Id::unique(("drawing-toolbar", rig.ids[0]));
    let id1 = Id::unique(("drawing-toolbar", rig.ids[1]));
    let before = rig
        .ctx
        .memory(|memory| memory.area_rect(id0))
        .expect("the toolbar is shown for chart 0's selection");
    assert!(rig.ctx.memory(|memory| memory.area_rect(id1)).is_none());
    let grid = Rect::from_min_max(Pos2::ZERO, pos2(SIZE.x, SIZE.y)).shrink(4.0);
    assert!(
        before.min.x >= grid.left() - 1.0
            && before.max.x <= grid.right() + 1.5
            && before.min.y >= grid.top() - 1.0
            && before.max.y <= grid.bottom() + 1.5,
        "the automatic place is inside the tab's grid: {before:?} in {grid:?}"
    );

    // Drag the toolbar to the bottom-right corner of the grid: it leaves chart 0's plot.
    rig.settle();
    let grip = rig.label_at("Move drawing toolbar");
    rig.drag(grip, pos2(SIZE.x - 10.0, SIZE.y - 10.0));
    rig.settle();
    let after = rig
        .ctx
        .memory(|memory| memory.area_rect(id0))
        .expect("the toolbar is shown after the drag");
    assert!(
        (after.max.x - (SIZE.x - 4.0)).abs() < 1.5,
        "{after:?} is not at the grid's right edge"
    );
    assert!(
        (after.max.y - (SIZE.y - 4.0)).abs() < 1.5,
        "{after:?} is not at the grid's bottom edge"
    );
    assert!(
        after.min.x > rig.frame_of(1).left(),
        "the toolbar is over the other card: {after:?}"
    );
    let saved = rig.workspace.selection_bar();
    assert!(saved.in_grid());
    assert_eq!(saved.placement, Some(BarPlacement { x: 1.0, y: 1.0 }));

    // The wheel over the toolbar does not zoom the card beneath it.
    let views = (rig.view_of(0), rig.view_of(1));
    rig.frame(vec![Event::PointerMoved(after.center())]);
    rig.frame(vec![Event::MouseWheel {
        unit: egui::MouseWheelUnit::Line,
        delta: vec2(0.0, -5.0),
        phase: egui::TouchPhase::Move,
        modifiers: Modifiers::NONE,
        source: egui::MouseWheelSource::Unknown,
    }]);
    rig.frame(Vec::new());
    assert_eq!((rig.view_of(0), rig.view_of(1)), views);

    // A button on the toolbar still acts on chart 0's drawing over the other card and does not
    // reach the card beneath.
    rig.workspace.focus_chart(rig.ids[0]);
    rig.settle();
    let duplicate = rig.label_at("Duplicate");
    rig.press(duplicate);
    rig.release(duplicate);
    rig.settle();
    assert_eq!(rig.drawings_of(0), 2, "duplicated on chart 0");
    assert_eq!(rig.drawings_of(1), 0, "chart 1 untouched");
    assert_eq!(
        rig.workspace.focused,
        Some(rig.ids[0]),
        "the click on the toolbar did not focus the card under it"
    );

    // A click on the other card away from the toolbar works as before: it focuses the card and
    // lets go of the selection.
    let card1 = rig.frame_of(1);
    let spot = pos2(card1.left() + 30.0, card1.center().y);
    let toolbar = rig
        .ctx
        .memory(|memory| memory.area_rect(id0))
        .expect("still shown");
    assert!(!toolbar.contains(spot));
    rig.press(spot);
    rig.release(spot);
    rig.settle();
    assert_eq!(rig.workspace.focused, Some(rig.ids[1]));
    assert!(
        rig.workspace.tools.selection().is_none(),
        "selection let go"
    );

    // Selecting a drawing on chart 1 opens chart 1's own toolbar, not chart 0's.
    let index1 = rig.workspace.chart_index(rig.ids[1]).expect("chart 1");
    let drawing = visible_rectangle(&rig.workspace.charts[index1].candles, 1);
    *rig.workspace.charts[index1].drawings.shown_mut() = vec![drawing];
    rig.workspace.select_drawings(rig.ids[1], vec![1]);
    rig.settle();
    assert_ne!(id0, id1);
    assert!(rig.ctx.memory(|memory| memory.area_rect(id1)).is_some());
    assert_eq!(
        rig.workspace.tools.selection(),
        Some(&(rig.ids[1], vec![1]))
    );
}

#[test]
fn drawing_a_grid_never_marks_the_tab_unsaved() {
    // One chart beside two stacked ones, not drawn yet.
    let mut rig = Rig::new(&[]);
    for symbol in ["BTCUSDT", "ETHUSDT", "SOLUSDT"] {
        let ctx = rig.ctx.clone();
        let id = rig
            .workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
            .chart_id;
        rig.ids.push(id);
    }
    rig.workspace.mark_clean();
    let before = rig.workspace.columns.clone();
    rig.settle();

    assert!(!rig.workspace.is_dirty());
    assert_eq!(rig.workspace.columns, before);
    // Even widths, and the chart alone in its column has the height of the two beside it.
    let (left, right) = widths(&rig);
    assert!((left - right).abs() < 2.0, "{left} {right}");
    let stacked = rig.frame_of(0).union(rig.frame_of(2));
    let alone = rig.frame_of(1);
    assert!((stacked.bottom() - alone.bottom()).abs() < 2.0);
    assert!(alone.height() > rig.frame_of(0).height() * 1.8);
}

#[test]
fn an_edge_drag_resizes_the_grid_and_writes_it_on_release() {
    let mut rig = rig(&["BTCUSDT", "ETHUSDT"]);
    let (even, _) = widths(&rig);
    let from = column_edge(&rig);
    let to = from + vec2(200.0, 0.0);

    rig.press(from);
    rig.drag_to(from, to);
    // The edges are read after the cards are drawn: the cards follow on the next frame.
    rig.frame(Vec::new());
    let (held, _) = widths(&rig);
    assert!(
        (held - even - 200.0).abs() < 2.0,
        "previewed: {even} {held}"
    );
    assert!(!rig.workspace.is_dirty(), "nothing to save while held");

    rig.release(to);
    let (left, right) = widths(&rig);
    assert!((left - right - 400.0).abs() < 4.0, "{left} {right}");
    assert!(rig.workspace.is_dirty());
}

#[test]
fn dragged_sizes_come_back_after_a_restart() {
    let mut rig = rig(&["BTCUSDT", "ETHUSDT", "SOLUSDT"]);
    let from = column_edge(&rig);
    rig.drag(from, from + vec2(150.0, 0.0));
    let from = rig.label_at("Resize charts");
    rig.drag(from, from + vec2(0.0, -100.0));
    let kept = rig.workspace.columns.clone();
    assert!(rig.frame_of(2).height() > rig.frame_of(0).height() + 150.0);

    let saved = rig.workspace.persisted();
    let json = serde_json::to_string(&saved).expect("serialize");
    let restored = ChartWorkspace::restored(
        serde_json::from_str(&json).expect("deserialize"),
        rig.workspace.watchlist.clone(),
        rig.workspace.quote_book.clone(),
        rig.workspace.quote_coordinator.clone(),
        rig.workspace.store.clone(),
        &rig.ctx,
    );
    assert_eq!(restored.columns, kept);
}

#[test]
fn a_double_click_on_an_edge_evens_the_grid_out_again() {
    let mut rig = rig(&["BTCUSDT", "ETHUSDT"]);
    let from = column_edge(&rig);
    rig.drag(from, from + vec2(200.0, 0.0));
    assert!(rig.workspace.is_dirty());

    rig.time += 1.0;
    let edge = column_edge(&rig);
    rig.press(edge);
    rig.release(edge);
    rig.press(edge);
    rig.release(edge);

    let (left, right) = widths(&rig);
    assert!((left - right).abs() < 2.0, "{left} {right}");
    assert!(!rig.workspace.is_dirty(), "even again is what was saved");
}

#[test]
fn escape_gives_up_an_edge_drag() {
    let mut rig = rig(&["BTCUSDT", "ETHUSDT"]);
    let even = widths(&rig);
    let from = column_edge(&rig);
    let to = from + vec2(200.0, 0.0);
    rig.press(from);
    rig.drag_to(from, to);
    rig.escape();
    rig.release(to);

    assert_eq!(widths(&rig), even);
    assert!(!rig.workspace.is_dirty());
}

#[test]
fn a_press_on_an_edge_draws_nothing_with_a_tool_in_hand() {
    let mut rig = rig(&["BTCUSDT", "ETHUSDT"]);
    rig.workspace.tools.arm(Tool::Rectangle);
    rig.settle();
    let from = column_edge(&rig);
    rig.drag(from, from + vec2(120.0, 0.0));

    assert_eq!((rig.drawings_of(0), rig.drawings_of(1)), (0, 0));
    assert!(rig.workspace.is_dirty(), "the edge took the drag");
}

#[test]
fn a_release_the_grid_never_saw_leaves_no_preview() {
    let mut rig = rig(&["BTCUSDT", "ETHUSDT"]);
    let from = column_edge(&rig);
    let before = rig.frame_of(0);
    rig.press(from);
    rig.drag_to(from, pos2(from.x + 150.0, from.y));
    assert!(rig.frame_of(0).width() > before.width());

    // Another tab is on screen while the button comes up.
    let up = rig.button(from, PointerButton::Primary, false);
    rig.away(vec![up]);
    rig.settle();

    assert_eq!(rig.frame_of(0), before);
    assert!(!rig.workspace.is_dirty());
}

#[test]
fn there_are_no_edges_while_a_portion_is_selected() {
    let mut rig = rig(&["BTCUSDT", "ETHUSDT"]);
    let from = column_edge(&rig);
    rig.begin();
    rig.drag(from, pos2(SIZE.x - 100.0, from.y + 100.0));

    assert!(!rig.workspace.is_dirty());
}

/// The symbols of the charts, down each column and then to the next.
fn symbols(workspace: &ChartWorkspace) -> Vec<&str> {
    reading_order(&workspace.columns)
        .iter()
        .filter_map(|id| workspace.charts.iter().find(|chart| chart.id == *id))
        .map(|chart| chart.symbol.as_str())
        .collect()
}

#[test]
fn a_preset_with_places_to_spare_copies_the_focused_chart() {
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT"]);
    rig.workspace.focus_chart(rig.ids[1]);
    let ctx = rig.ctx.clone();
    rig.workspace.apply_preset(PRESETS[3], &ctx);

    assert_eq!(
        symbols(&rig.workspace),
        ["ETHUSDT", "BTCUSDT", "ETHUSDT", "ETHUSDT"]
    );
    assert_eq!(rig.workspace.current_preset(), Some(PRESETS[3]));
    assert_eq!(rig.workspace.focused, Some(rig.ids[1]));
}

#[test]
fn a_smaller_preset_hides_the_charts_it_has_no_place_for_and_a_larger_one_brings_them_back() {
    let mut rig = Rig::new(&[
        "BTCUSDT", "ETHUSDT", "SOLUSDT", "XRPUSDT", "ADAUSDT", "DOGEUSDT",
    ]);
    let ctx = rig.ctx.clone();
    rig.workspace.apply_preset(PRESETS[5], &ctx);
    let all = rig.ids.clone();
    assert_eq!(rig.workspace.chart_count(), 6);
    rig.workspace.mark_clean();

    // 6 → 1: five charts leave the grid but stay in the tab, idle.
    rig.workspace.apply_preset(PRESETS[0], &ctx);
    assert!(
        rig.workspace.is_dirty(),
        "which charts are shown is the layout"
    );
    assert_eq!(rig.workspace.charts.len(), 6, "nothing was deleted");
    assert_eq!(rig.workspace.visible_chart_ids().len(), 1);
    assert_eq!(reading_order(&rig.workspace.columns).len(), 1);
    assert_eq!(
        rig.workspace
            .charts
            .iter()
            .filter(|chart| chart.hidden)
            .count(),
        5
    );
    assert_eq!(rig.workspace.current_preset(), Some(PRESETS[0]));
    let shown = rig.workspace.visible_chart_ids()[0];
    assert!(all.contains(&shown));

    // 1 → 6: the same charts come back, not copies.
    rig.workspace.apply_preset(PRESETS[5], &ctx);
    assert_eq!(rig.workspace.chart_count(), 6);
    assert_eq!(rig.workspace.charts.len(), 6);
    assert!(rig.workspace.charts.iter().all(|chart| !chart.hidden));
    let mut back = rig.workspace.visible_chart_ids();
    let mut before = all.clone();
    back.sort_unstable();
    before.sort_unstable();
    assert_eq!(back, before);
    assert_eq!(rig.workspace.current_preset(), Some(PRESETS[5]));
}

#[test]
fn the_preset_the_grid_is_in_moves_nothing() {
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT"]);
    rig.workspace.focus_chart(rig.ids[1]);
    let before = rig.workspace.columns.clone();
    let ctx = rig.ctx.clone();
    rig.workspace.apply_preset(PRESETS[1], &ctx);

    assert_eq!(rig.workspace.columns, before);
}

#[test]
fn a_gauge_is_never_multiplied() {
    let gauge = InstrumentId::new(DataSource::CoinMarketCap, "fear-greed");
    let ctx = eframe::egui::Context::default();

    let mut rig = Rig::new(&["BTCUSDT"]);
    let id = rig.workspace.add_chart_for(&gauge, &ctx).chart_id;
    rig.workspace.focus_chart(id);
    rig.workspace.apply_preset(PRESETS[3], &ctx);
    let gauges = |workspace: &ChartWorkspace| {
        workspace
            .charts
            .iter()
            .filter(|chart| chart.source == DataSource::CoinMarketCap)
            .count()
    };
    assert_eq!(rig.workspace.chart_count(), 4);
    assert_eq!(gauges(&rig.workspace), 1);

    let mut alone = empty_workspace(1);
    let id = alone.add_chart_for(&gauge, &ctx).chart_id;
    alone.apply_preset(PRESETS[1], &ctx);
    alone.duplicate_chart(id, &ctx);
    assert_eq!(alone.chart_count(), 1);
}

#[test]
fn a_copied_charts_groups_are_its_own() {
    let mut rig = Rig::new(&["BTCUSDT"]);
    let ctx = rig.ctx.clone();
    let source = rig.ids[0];
    let index = rig.workspace.chart_index(source).expect("chart");
    let mut grouped = vec![rectangle(1, 0), rectangle(2, 5)];
    for drawing in &mut grouped {
        drawing.filing_mut().expect("filed").groups = vec![GroupTag {
            id: 7,
            name: "Zone".into(),
            rev: 0,
        }];
    }
    *rig.workspace.charts[index].drawings.shown_mut() = grouped;
    rig.workspace.duplicate_chart(source, &ctx);

    let groups = |chart: u64| -> Vec<u64> {
        let index = rig.workspace.chart_index(chart).expect("chart");
        rig.workspace.charts[index]
            .drawings
            .iter()
            .flat_map(|drawing| drawing.filing().expect("filed").groups.iter())
            .map(|tag| tag.id)
            .collect()
    };
    let copy = rig.workspace.focused.expect("the copy");
    assert_eq!(groups(source), [7, 7]);
    let copied = groups(copy);
    assert_eq!(copied.len(), 2);
    assert_eq!(copied[0], copied[1], "still one group");
    assert_ne!(copied[0], 7);
}

#[test]
fn a_tab_of_cards_alone_cannot_grow() {
    let mut workspace = empty_workspace(1);
    workspace.add_card(PortfolioCard::new(CardKind::Value, None));
    let ctx = eframe::egui::Context::default();
    workspace.apply_preset(PRESETS[1], &ctx);

    assert_eq!(workspace.chart_count(), 1);
}

#[test]
fn a_duplicate_has_the_drawings_scripts_and_scale_of_its_chart() {
    let mut rig = Rig::new(&["BTCUSDT"]);
    let chart = &mut rig.workspace.charts[0];
    *chart.drawings.shown_mut() = vec![rectangle(1, 0)];
    chart.scale_mode = PriceScaleMode::Percent;
    chart.scale_inverted = true;
    chart.ignore_indicator_scale = true;
    chart
        .chart
        .add_pine_instance(None, "script", "//@version=6\nindicator(\"x\")");
    let kept = rig.workspace.charts[0].persisted();
    let ctx = rig.ctx.clone();
    rig.workspace.duplicate_chart(rig.ids[0], &ctx);

    assert_eq!(rig.workspace.chart_count(), 2);
    let mut copy = rig.workspace.charts[1].persisted();
    assert_ne!(copy.id, kept.id);
    assert_eq!(rig.workspace.focused, Some(copy.id));
    assert!(reading_order(&rig.workspace.columns).contains(&copy.id));
    copy.id = kept.id;
    assert_eq!(copy.drawings, kept.drawings);
    assert_eq!(copy.pine_instances, kept.pine_instances);
    assert_eq!(copy.scale_mode, kept.scale_mode);
    assert!(copy.scale_inverted);
    assert!(
        copy.ignore_indicator_scale,
        "the copy scales the price alone too"
    );
    assert!(rig.workspace.charts[1].ignore_indicator_scale);
    // Each frame pushes the chart's switches onto its card, the copy included.
    rig.settle();
    assert!(rig.workspace.charts[1].chart.ignores_indicator_scale());
}

#[test]
fn inverting_the_scale_is_one_charts_own_and_leaves_its_mode_alone() {
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT"]);
    rig.workspace.charts[0].scale_mode = PriceScaleMode::Logarithmic;
    let id = rig.ids[0];
    rig.workspace.set_scale_inverted(id, true);
    assert!(rig.workspace.charts[0].scale_inverted);
    assert!(!rig.workspace.charts[1].scale_inverted);
    assert_eq!(
        rig.workspace.charts[0].scale_mode,
        PriceScaleMode::Logarithmic
    );
    assert!(rig.workspace.charts[0].persisted().scale_inverted);
    rig.workspace.set_scale_inverted(id, false);
    assert!(!rig.workspace.charts[0].persisted().scale_inverted);
}

#[test]
fn removing_the_focused_chart_turns_to_the_one_beside_it() {
    // Columns: BTC over SOL, and ETH.
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT", "SOLUSDT"]);
    rig.workspace.focus_chart(rig.ids[2]);
    rig.workspace.remove_chart(rig.ids[2]);

    assert_eq!(rig.workspace.focused, Some(rig.ids[0]));
}

#[test]
fn only_a_chart_with_company_has_a_cross_to_remove_it() {
    let alone = rig(&["BTCUSDT"]);
    assert!(!alone.labels.contains_key("Remove Chart"));

    let mut beside = rig(&["BTCUSDT", "ETHUSDT"]);
    let cross = beside.label_at("Remove Chart");
    // Level with the star, which is where it is on a chart with no cross.
    let star = beside.label_at("Add to watchlist");
    assert!((cross.y - star.y).abs() < 0.1, "{cross:?} {star:?}");
    assert!((star.y - alone.label_at("Add to watchlist").y).abs() < 0.1);
    beside.press(cross);
    beside.release(cross);
    assert!(beside.workspace.removing_chart.is_some());
}

#[test]
fn hiding_a_chart_takes_the_focus_to_one_the_grid_still_shows() {
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT", "SOLUSDT"]);
    rig.workspace.focus_chart(rig.ids[1]);
    rig.workspace.hide_chart(rig.ids[1]);

    let index = rig.workspace.chart_index(rig.ids[1]).expect("still kept");
    assert!(rig.workspace.charts[index].hidden);
    assert_ne!(rig.workspace.focused, Some(rig.ids[1]));
    let focused = rig.workspace.resolved_focused_id().expect("a chart");
    assert!(rig.workspace.is_visible(focused));
    assert!(!reading_order(&rig.workspace.columns).contains(&rig.ids[1]));

    // The last chart the grid shows cannot be hidden: a tab always shows one.
    rig.workspace.hide_chart(rig.ids[0]);
    rig.workspace.hide_chart(rig.ids[2]);
    assert!(rig.workspace.chart_count() >= 1);
    assert_eq!(
        rig.workspace
            .charts
            .iter()
            .filter(|chart| !chart.hidden)
            .count(),
        1
    );
}

#[test]
fn a_hidden_chart_is_not_streamed_and_runs_no_script() {
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT"]);
    rig.workspace.hide_chart(rig.ids[1]);

    assert_eq!(rig.workspace.legacy_alert_charts().len(), 1);
    assert_eq!(
        rig.workspace.legacy_alert_charts()[0].on.chart_id,
        rig.workspace.visible_chart_ids()[0]
    );
}

#[test]
fn a_restart_keeps_hidden_charts_out_of_the_grid_and_out_of_the_fetch() {
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT", "SOLUSDT"]);
    let ctx = rig.ctx.clone();
    rig.workspace.apply_preset(PRESETS[0], &ctx);
    let shown = rig.workspace.visible_chart_ids();
    assert_eq!(shown.len(), 1);

    let saved = rig.workspace.persisted();
    assert_eq!(saved.charts.len(), 3);
    assert_eq!(saved.charts.iter().filter(|chart| chart.hidden).count(), 2);
    assert_eq!(
        saved
            .columns
            .iter()
            .flat_map(|column| column.chart_ids())
            .count(),
        1,
        "a hidden chart is in no column"
    );
    let json = serde_json::to_string(&saved).expect("serialize");
    let restored = ChartWorkspace::restored(
        serde_json::from_str(&json).expect("deserialize"),
        rig.workspace.watchlist.clone(),
        rig.workspace.quote_book.clone(),
        rig.workspace.quote_coordinator.clone(),
        rig.workspace.store.clone(),
        &ctx,
    );

    assert_eq!(restored.charts.len(), 3);
    assert_eq!(restored.visible_chart_ids(), shown);
    assert_eq!(reading_order(&restored.columns), shown);
    for chart in restored.charts.iter().filter(|chart| chart.hidden) {
        assert!(chart.inbox.is_none() && !chart.loading, "nothing fetched");
        assert!(chart.candles.is_empty());
    }
}

#[test]
fn a_layout_saved_without_the_hidden_key_opens_every_chart_shown() {
    let rig = Rig::new(&["BTCUSDT", "ETHUSDT"]);
    // What a build that did not know about hiding wrote.
    let mut row = serde_json::to_value(rig.workspace.persisted()).expect("encode");
    for chart in row["charts"].as_array_mut().expect("charts") {
        chart.as_object_mut().expect("chart").remove("hidden");
    }
    let restored = ChartWorkspace::restored(
        serde_json::from_value(row).expect("decode"),
        rig.workspace.watchlist.clone(),
        rig.workspace.quote_book.clone(),
        rig.workspace.quote_coordinator.clone(),
        rig.workspace.store.clone(),
        &rig.ctx,
    );
    assert_eq!(restored.charts.len(), 2);
    assert_eq!(restored.chart_count(), 2);
    assert!(restored.charts.iter().all(|chart| !chart.hidden));
}

#[test]
fn a_cross_still_deletes_a_chart_a_preset_only_hid() {
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT", "SOLUSDT"]);
    rig.workspace.hide_chart(rig.ids[1]);
    assert_eq!(rig.workspace.charts.len(), 3);

    rig.workspace.remove_chart(rig.ids[1]);
    assert_eq!(rig.workspace.charts.len(), 2, "gone for good");
    assert!(rig.workspace.chart_index(rig.ids[1]).is_none());

    // Removing the only chart the grid shows brings a hidden one back, so the tab shows one.
    rig.workspace.hide_chart(rig.ids[2]);
    rig.workspace.remove_chart(rig.ids[0]);
    assert_eq!(rig.workspace.charts.len(), 1);
    assert_eq!(rig.workspace.chart_count(), 1);
    assert!(rig.workspace.is_visible(rig.ids[2]));
}

#[test]
fn adding_a_market_a_preset_hid_brings_that_chart_back_and_focuses_it() {
    let mut rig = Rig::new(&["BTCUSDT", "ETHUSDT"]);
    rig.workspace.hide_chart(rig.ids[1]);
    assert_eq!(rig.workspace.chart_count(), 1);

    let outcome = rig
        .workspace
        .add_chart_for(&InstrumentId::new(DataSource::Binance, "ETHUSDT"), &rig.ctx);

    assert_eq!(outcome.chart_id, rig.ids[1]);
    assert!(!outcome.created, "the chart was reused, not added again");
    assert_eq!(rig.workspace.charts.len(), 2);
    assert!(rig.workspace.is_visible(rig.ids[1]));
    assert_eq!(rig.workspace.focused, Some(rig.ids[1]));
    assert!(reading_order(&rig.workspace.columns).contains(&rig.ids[1]));
}
