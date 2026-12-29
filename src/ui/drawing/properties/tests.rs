use super::coordinates::anchor_label;
use super::*;
use crate::format;
use crate::model::Placement;
use crate::model::drawings::style::MAX_STROKE_WIDTH;
use crate::model::{Anchor, Caps, Drawing, Geometry, PitchforkVariant, Tool};
use crate::store::drawing_template::DrawingTemplateStore;
use eframe::egui::{self, Id, Key, vec2};
use std::sync::{Arc, Mutex};

fn templates() -> DrawingTemplateStore {
    DrawingTemplateStore::new(Arc::new(Mutex::new(
        crate::store::Store::open_in_memory().expect("store"),
    )))
}

fn drawing(tool: Tool) -> Drawing {
    let anchors: Vec<Anchor> = (0..7)
        .map(|index| Anchor {
            time_ms: 1_700_000_000_000 + index * 3_600_000,
            price: 100.0 + index as f64 * 7.0,
        })
        .collect();
    let count = match tool.spec().placement {
        Placement::Points(count) => usize::from(count),
        Placement::Single => 1,
        _ => 3,
    };
    Drawing::sample(tool, 1, &anchors[..count], tool.default_style()).expect("builds")
}

fn frame(
    ctx: &egui::Context,
    dialog: &mut DrawingProperties,
    store: &mut DrawingTemplateStore,
    events: Vec<egui::Event>,
) -> Outcome {
    let input = egui::RawInput {
        screen_rect: Some(egui::Rect::from_min_size(
            egui::Pos2::ZERO,
            vec2(1200.0, 900.0),
        )),
        events,
        ..Default::default()
    };
    let mut outcome = Outcome::Open;
    let mut output = ctx.run_ui(input, |ui| outcome = dialog.show(ui.ctx(), store));
    output.textures_delta.clear();
    outcome
}

fn key(key: Key) -> egui::Event {
    egui::Event::Key {
        key,
        physical_key: None,
        pressed: true,
        repeat: false,
        modifiers: egui::Modifiers::NONE,
    }
}

#[test]
fn a_ruler_and_an_unreadable_row_have_no_properties() {
    let ruler = Drawing::Ruler {
        id: 1,
        a: Anchor {
            time_ms: 0,
            price: 1.0,
        },
        b: Anchor {
            time_ms: 1,
            price: 2.0,
        },
    };
    assert!(DrawingProperties::new(1, &ruler).is_none());
    assert!(DrawingProperties::new(1, &Drawing::Unreadable(serde_json::Value::Null)).is_none());
}

#[test]
fn a_dialog_offers_only_the_pages_its_tool_supports() {
    for tool in Tool::GROUPED {
        let dialog = DrawingProperties::new(1, &drawing(tool)).expect("dialog");
        let tabs = dialog.tabs();
        let caps = tool.caps();
        assert_eq!(
            tabs.contains(&Tab::Style),
            has_style_page(caps),
            "{tool:?} style"
        );
        assert_eq!(
            tabs.contains(&Tab::Text),
            caps.has(Caps::TEXT) || caps.has(Caps::AUTO_TEXT),
            "{tool:?} text"
        );
        assert_eq!(
            tabs.contains(&Tab::Levels),
            caps.has(Caps::LEVELS) || has_fib_levels(tool),
            "{tool:?} levels"
        );
        assert_eq!(
            tabs.contains(&Tab::Inputs),
            has_inputs_page(caps),
            "{tool:?} inputs"
        );
        assert_eq!(
            tabs.contains(&Tab::Coordinates),
            !matches!(tool, Tool::Brush | Tool::Highlighter),
            "{tool:?} coordinates"
        );
        assert!(tabs.contains(&Tab::Visibility), "{tool:?}");
        assert_eq!(dialog.tab, tabs[0], "{tool:?} opens on its first page");
    }
    // The marks have a colour and text but no thickness, pattern or fill to offer.
    let mark = Tool::ArrowMarkUp.caps();
    assert!(mark.has(Caps::COLOR) && !mark.has(Caps::WIDTH) && !mark.has(Caps::FILL));
}

#[test]
fn every_page_of_every_tool_draws_and_leaves_the_style_as_it_was() {
    let ctx = egui::Context::default();
    let mut store = templates();
    for tool in Tool::GROUPED {
        let mut dialog = DrawingProperties::new(1, &drawing(tool)).expect("dialog");
        let mut style = dialog.style();
        style.stroke.color = [255, 0, 0, 255];
        style.text.color = [0, 255, 0, 255];
        dialog.set_style(style);
        let style = dialog.style();
        for tab in dialog.tabs() {
            dialog.tab = tab;
            for _ in 0..2 {
                assert_eq!(
                    frame(&ctx, &mut dialog, &mut store, Vec::new()),
                    Outcome::Open
                );
            }
            assert_eq!(dialog.style(), style, "{tool:?} {tab:?}");
        }
    }
}

#[test]
fn an_image_has_a_picture_page_and_replacing_the_picture_changes_only_the_picture() {
    use crate::model::annotation::image_content::ImageContent;
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::Image)).expect("dialog");
    assert_eq!(dialog.tabs()[0], Tab::Content, "it opens on the picture");
    assert!(!dialog.tabs().contains(&Tab::Text));
    let Some(Geometry::Image(before)) = dialog.draft().geometry().cloned() else {
        panic!("an image");
    };
    let replacement = ImageContent::new("b".repeat(64), "other.png", [64, 64]);
    dialog.replace_picture(&replacement);
    let Some(Geometry::Image(after)) = dialog.draft().geometry() else {
        panic!("an image");
    };
    assert_eq!(after.asset, replacement.asset);
    assert_eq!(after.pixels, [64, 64]);
    assert_eq!(after.at, before.at, "it stays where it was");
    assert_eq!(after.size[0], before.size[0], "and as wide");
    assert!(
        (after.size[1] - after.size[0]).abs() < 0.01,
        "the square picture has a square shape: {:?}",
        after.size
    );
    assert_eq!(after.name, before.name, "the user's name for it is kept");
    assert!(!dialog.take_replace_request());
    dialog.replace_requested = true;
    assert!(dialog.take_replace_request());
    assert!(!dialog.take_replace_request(), "a request is taken once");
}

#[test]
fn escape_cancels_and_return_applies_the_working_copy() {
    let ctx = egui::Context::default();
    let mut store = templates();
    let mut dialog = DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");
    frame(&ctx, &mut dialog, &mut store, Vec::new());
    assert_eq!(
        frame(&ctx, &mut dialog, &mut store, vec![key(Key::Escape)]),
        Outcome::Cancel
    );
    let mut dialog = DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");
    dialog.draft.set_text("edited");
    frame(&ctx, &mut dialog, &mut store, Vec::new());
    let outcome = frame(&ctx, &mut dialog, &mut store, vec![key(Key::Enter)]);
    let Outcome::Apply(applied) = outcome else {
        panic!("{outcome:?}");
    };
    assert_eq!(applied.text(), "edited");
    assert_eq!(applied.id(), 1);
}

#[test]
fn a_press_outside_the_dialog_cancels_whatever_is_open_and_one_in_it_does_not() {
    use crate::ui::render_tests::Clicker;
    /// Opens something with `open`, checks it worked with `changed`, then presses outside once
    /// and expects the press to cancel the dialog rather than commit it.
    fn check(
        what: &str,
        dialog: DrawingProperties,
        mut store: DrawingTemplateStore,
        open: impl FnOnce(&mut Clicker, &mut dyn FnMut(&mut egui::Ui)),
        changed: impl FnOnce(&DrawingProperties),
    ) {
        let mut screen = Clicker::new(eframe::egui::vec2(1200.0, 900.0));
        let outcomes = std::cell::RefCell::new(Vec::new());
        let dialog = std::cell::RefCell::new(dialog);
        let mut body = |ui: &mut eframe::egui::Ui| {
            // As the workspace does, the dialog is gone once it ends.
            if outcomes.borrow().is_empty() {
                match dialog.borrow_mut().show(ui.ctx(), &mut store) {
                    Outcome::Open => {}
                    ended => outcomes.borrow_mut().push(ended),
                }
            }
        };
        for _ in 0..4 {
            screen.frame(Vec::new(), &mut body);
        }
        open(&mut screen, &mut body);
        assert!(
            outcomes.borrow().is_empty(),
            "{what}: pressed in the dialog"
        );
        changed(&dialog.borrow());
        screen.click_at(egui::pos2(20.0, 20.0), &mut body);
        assert_eq!(
            outcomes.borrow().first(),
            Some(&Outcome::Cancel),
            "{what}: one press outside cancels the dialog"
        );
        assert!(!screen.popup_open(), "{what}: nothing is left open");
    }
    let rectangle = || DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");

    check("nothing open", rectangle(), templates(), |_, _| {}, |_| {});

    check(
        "colour picker",
        rectangle(),
        templates(),
        |screen, mut body| {
            screen.click(tr!("Fill color"), &mut body);
            assert!(screen.popup_open());
            // On the picker itself, where it reaches past the dialog or not.
            screen.click(tr!("Fill color"), &mut body);
            screen.click(tr!("Fill color"), &mut body);
        },
        |dialog| assert_eq!(dialog.tab, Tab::Style),
    );

    let mut dialog = rectangle();
    dialog.tab = Tab::Coordinates;
    let before = dialog.draft().anchors()[0].time_ms;
    check(
        "calendar",
        dialog,
        templates(),
        |screen, mut body| {
            let date = screen
                .words()
                .into_iter()
                .find(|word| word.contains("2023"))
                .expect("a date field");
            // The field edits its text when clicked; the calendar glyph on its right opens the popup.
            let calendar = tr!("Date and time, {label}", label = date);
            screen.click(&calendar, &mut body);
            screen.click_text("15", &mut body);
        },
        move |dialog| {
            assert_ne!(
                dialog.draft().anchors()[0].time_ms,
                before,
                "picking a day edits the working copy"
            );
        },
    );

    check(
        "template menu",
        rectangle(),
        templates(),
        |screen, mut body| {
            screen.click(tr!("Template"), &mut body);
            assert!(screen.popup_open());
        },
        |_| {},
    );

    let (dialog, store, _) = prompting("Zone");
    check(
        "replace question",
        dialog,
        store,
        |screen, mut body| {
            screen.click(tr!("Save"), &mut body);
            let title = tr!("Replace “{name}”?", name = "Zone");
            screen.click_text(&title, &mut body);
        },
        |dialog| assert!(dialog.asking_to_replace()),
    );
}

#[test]
fn the_pitchfork_style_switches_the_construction_and_keeps_the_pivots_and_the_look() {
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::Pitchfork)).expect("dialog");
    let pivots = dialog.draft().anchors();
    let mut style = dialog.style();
    style.pitchfork_levels[0].line.enabled = true;
    style.stroke.color = [1, 2, 3, 255];
    dialog.set_style(style);
    for variant in PitchforkVariant::ALL {
        dialog.switch_variant(variant);
        assert_eq!(dialog.tool, variant.tool(), "the dialog follows the tool");
        assert_eq!(dialog.draft().tool(), Some(variant.tool()));
        assert_eq!(dialog.draft().anchors(), pivots);
        assert_eq!(dialog.style(), style, "every level and colour is kept");
    }
    // The dialog still draws every page after the switch.
    let ctx = egui::Context::default();
    let mut store = templates();
    for tab in dialog.tabs() {
        dialog.tab = tab;
        frame(&ctx, &mut dialog, &mut store, Vec::new());
    }
}

#[test]
fn the_levels_and_inputs_pages_edit_the_style_the_drawing_keeps() {
    let mut fork = DrawingProperties::new(1, &drawing(Tool::Pitchfork)).expect("dialog");
    let mut style = fork.style();
    style.pitchfork_levels[1].line.enabled = true;
    style.pitchfork_levels[1].ratio = 0.7;
    style.use_one_color = true;
    fork.set_style(style);
    let json = serde_json::to_string(fork.draft()).unwrap();
    let back: Drawing = serde_json::from_str(&json).unwrap();
    assert_eq!(back.style().unwrap().pitchfork_levels[1].ratio, 0.7);
    assert!(back.style().unwrap().use_one_color);
    // Absurd ratios and deviations are brought into range, never stored.
    let mut regression =
        DrawingProperties::new(1, &drawing(Tool::RegressionTrend)).expect("dialog");
    let mut style = regression.style();
    style.regression.upper_dev = f32::NAN;
    style.regression.lower_dev = -1.0e9;
    style.pitchfork_levels[0].ratio = f32::INFINITY;
    regression.set_style(style);
    let kept = regression.style();
    assert_eq!(kept.regression.upper_dev, 2.0);
    assert_eq!(
        kept.regression.lower_dev,
        -crate::model::drawings::style::MAX_DEVIATION
    );
    assert!(kept.pitchfork_levels[0].ratio.is_finite());
}

#[test]
fn the_coordinates_tab_leaves_out_what_an_anchor_does_not_read() {
    let ctx = egui::Context::default();
    let mut store = templates();
    // A horizontal line has a price and no time; a vertical line the opposite.
    for (tool, price, time) in [
        (Tool::HorizontalLine, true, false),
        (Tool::VerticalLine, false, true),
        (Tool::HorizontalRay, true, true),
        (Tool::RegressionTrend, false, true),
    ] {
        let dialog = DrawingProperties::new(1, &drawing(tool)).expect("dialog");
        let geometry = dialog.draft().geometry().expect("a geometry");
        assert_eq!(geometry.reads(0), (time, price), "{tool:?}");
        let mut dialog = dialog;
        dialog.tab = Tab::Coordinates;
        assert_eq!(
            frame(&ctx, &mut dialog, &mut store, Vec::new()),
            Outcome::Open
        );
    }
    assert_eq!(anchor_label(Tool::HorizontalLine, 0), "Price level");
    assert_eq!(anchor_label(Tool::DisjointChannel, 3), "End of second edge");
    assert_eq!(anchor_label(Tool::ParallelChannel, 2), "Offset point");
    assert_eq!(anchor_label(Tool::SchiffPitchfork, 2), "Point 3");
}

#[test]
fn editing_a_coordinate_moves_that_anchor_and_refreshes_its_text() {
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::Triangle)).expect("dialog");
    let before = dialog.draft().anchors();
    let moved = Anchor {
        time_ms: 1_800_000_000_000,
        price: -12.5,
    };
    dialog.move_anchor(1, moved);
    let after = dialog.draft().anchors();
    assert_eq!(after[0], before[0]);
    assert_eq!(after[1], moved, "negative prices are allowed");
    assert_eq!(after[2], before[2]);
    assert_eq!(dialog.coordinates[1].time, format::timestamp(moved.time_ms));
}

#[test]
fn a_pane_drawing_keeps_its_pane_when_its_value_is_edited() {
    let mut pane = drawing(Tool::TrendLine);
    pane.set_pane(Some(7));
    let mut dialog = DrawingProperties::new(1, &pane).expect("dialog");
    assert!(dialog.tabs().contains(&Tab::Coordinates));
    let moved = Anchor {
        time_ms: 1_800_000_000_000,
        price: 42.5,
    };
    dialog.move_anchor(0, moved);
    assert_eq!(dialog.draft().anchors()[0], moved);
    assert_eq!(dialog.draft().pane(), Some(7));
}

#[test]
fn a_position_stop_follows_a_target_time_edited_in_the_dialog() {
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::LongPosition)).expect("dialog");
    let before = dialog.draft().anchors();
    let target = Anchor {
        time_ms: before[1].time_ms + 3_600_000,
        ..before[1]
    };
    dialog.move_anchor(1, target);
    let after = dialog.draft().anchors();
    assert_eq!(after[1], target);
    assert_eq!(after[2].time_ms, target.time_ms, "the stop stays under it");
    assert_eq!(after[2].price, before[2].price);
}

#[test]
fn a_picked_time_reads_back_as_the_same_utc_minute() {
    use crate::model::portfolio::editor::date_text;
    // The picker writes `date_text(.., 0)`; the dialog reads it with `parse_timestamp`.
    let picked = 1_800_000_060_000;
    assert_eq!(
        degenview_market_core::calendar::parse_timestamp(&date_text(picked, 0)),
        Some(picked)
    );
}

#[test]
fn the_dialog_never_stores_an_out_of_range_style() {
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::Rectangle)).expect("dialog");
    let mut style = dialog.style();
    style.stroke.width = 1.0e9;
    style.text.size = f32::NAN;
    dialog.set_style(style);
    let kept = dialog.style();
    assert_eq!(kept.stroke.width, MAX_STROKE_WIDTH);
    assert!(kept.text.size.is_finite());
    // Text is capped, and a drawing without a text field refuses it.
    dialog.draft.set_text(&"x".repeat(10_000));
    assert!(dialog.draft().text().chars().count() <= dialog.draft().max_text());
    let mut brush = DrawingProperties::new(1, &drawing(Tool::Brush)).expect("brush dialog");
    brush.draft.set_text("ignored");
    assert_eq!(brush.draft().text(), "");
}

#[test]
fn a_saved_style_applies_to_the_draft_and_can_become_the_default() {
    let mut store = templates();
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::Rectangle)).expect("dialog");
    let mut thick = dialog.style();
    thick.stroke.width = 9.0;
    dialog.set_style(thick);
    dialog.draft.set_text("Support zone");
    // Save as a template, as the prompt does.
    let id = store
        .save(
            "Thick zone",
            Tool::Rectangle,
            &dialog.style(),
            Some(dialog.draft().text().to_owned()),
        )
        .unwrap();
    // Back to the built-in look, then apply the template to the draft.
    dialog.set_style(Tool::Rectangle.default_style());
    dialog.set_draft_text_for_test("");
    assert!(dialog.style().stroke.width != 9.0 && dialog.draft().text().is_empty());
    let template = store.book().get(id).expect("saved").clone();
    assert!(template.apply_to(&mut dialog.draft));
    assert_eq!(dialog.style().stroke.width, 9.0);
    assert_eq!(dialog.draft().text(), "Support zone");
    // Making it the default changes what a new rectangle starts with, nothing already drawn.
    store.set_default(Tool::Rectangle, &dialog.style()).unwrap();
    assert_eq!(
        crate::model::drawings::template::style_for(Tool::Rectangle, store.defaults())
            .stroke
            .width,
        9.0
    );
    assert_eq!(
        drawing(Tool::Rectangle).style().unwrap().stroke.width,
        Tool::Rectangle.default_style().stroke.width
    );
}

#[test]
fn a_template_saved_from_a_drawing_carries_its_text_to_an_empty_drawing() {
    let mut store = templates();
    let mut source = DrawingProperties::new(1, &drawing(Tool::Rectangle)).expect("dialog");
    let mut thick = source.style();
    thick.stroke.width = 7.0;
    source.set_style(thick);
    source.draft.set_text("Demand zone");
    source.prompt = Some(Prompt {
        rename: None,
        name: "Demand".to_owned(),
        error: None,
        focus: false,
        replace: None,
    });
    source.submit_prompt(&mut store);
    assert!(source.prompt.is_none());
    let saved = store.book().for_tool(Tool::Rectangle);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].name, "Demand");
    assert_eq!(saved[0].text.as_deref(), Some("Demand zone"));
    assert_eq!(saved[0].style.stroke.width, 7.0);

    let template = saved[0].clone();
    let mut target = DrawingProperties::new(2, &drawing(Tool::Rectangle)).expect("dialog");
    assert_eq!(target.draft.text(), "");
    assert!(template.apply_to(&mut target.draft));
    assert_eq!(target.draft.text(), "Demand zone");
    assert_eq!(target.style().stroke.width, 7.0);
}

#[test]
fn a_template_replaces_the_drawings_text_unless_it_saved_none() {
    let mut store = templates();
    let mut saved = |name: &str, width: f32, text: Option<&str>| {
        let mut style = Tool::Rectangle.default_style();
        style.stroke.width = width;
        let id = store
            .save(name, Tool::Rectangle, &style, text.map(str::to_owned))
            .unwrap();
        store.book().get(id).unwrap().clone()
    };
    let support = saved("Support", 3.0, Some("Support"));
    let plain = saved("Plain", 7.0, Some(""));
    let before_text_was_saved = saved("Old", 5.0, None);

    for (template, expected) in [
        (&support, "Support"),
        (&plain, ""),
        (&before_text_was_saved, "My note"),
    ] {
        let mut dialog = DrawingProperties::new(1, &drawing(Tool::Rectangle)).expect("dialog");
        dialog.draft.set_text("My note");
        dialog.apply_template(template);
        assert_eq!(dialog.draft.text(), expected, "{}", template.name);
        assert_eq!(dialog.style().stroke.width, template.style.stroke.width);
    }
}

/// The window is exactly as wide as the sheet says on every tab of every tool, and the sheet is
/// wide enough for its tab bar: five tabs used to push the window past the page, cutting the bar
/// and the content off.
#[test]
fn every_tool_s_sheet_is_as_wide_as_its_tab_bar_and_its_window() {
    use crate::ui::render_tests::Screen;
    let mut widest = 0.0_f32;
    let mut screen = Screen::new(vec2(1200.0, 900.0));
    for tool in Tool::GROUPED {
        let Some(mut dialog) = DrawingProperties::new(1, &drawing(tool)) else {
            continue;
        };
        let mut store = templates();
        let tabs = dialog.tabs();
        for tab in tabs {
            dialog.tab = tab;
            for _ in 0..2 {
                screen.run(Vec::new(), |ui| {
                    dialog.show(ui.ctx(), &mut store);
                });
            }
            let window = screen
                .ctx
                .memory(|memory| memory.area_rect(Id::unique(("drawing-properties", 1_u64))))
                .expect("the dialog is shown");
            assert!(
                // The frame's hairline is one point either side.
                (window.width() - dialog.width - 2.0).abs() < 1.0,
                "{tool:?} {tab:?}: the window is {} wide, the sheet {}",
                window.width(),
                dialog.width
            );
        }
        let items: Vec<kit::TabItem<Tab>> = dialog
            .tabs()
            .iter()
            .map(|&tab| dialog.tab_item(tab))
            .collect();
        if items.len() > 1 {
            screen.run(Vec::new(), |ui| {
                let bar = kit::tab_bar_regular_width(ui, &items);
                assert!(
                    bar + 2.0 * TAB_BAR_MARGIN <= dialog.width + 0.5,
                    "{tool:?}: a {bar} wide tab bar in a {} wide sheet",
                    dialog.width
                );
            });
        }
        widest = widest.max(dialog.width);
    }
    assert!(
        widest > WIDTH,
        "no tool needed a wider sheet: is the check live?"
    );
}

/// The dialog opens in the middle of the screen, not off its right edge, and it is still a window
/// the user can drag away from there.
#[test]
fn the_dialog_opens_centered_on_the_screen() {
    use crate::ui::render_tests::Screen;
    let mut store = templates();
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::TrendLine)).expect("dialog");
    let mut screen = Screen::new(vec2(1200.0, 900.0));
    // The first frame only measures the window; the second places it at its real size.
    for _ in 0..2 {
        screen.run(Vec::new(), |ui| {
            dialog.show(ui.ctx(), &mut store);
        });
    }
    let content = screen.ctx.content_rect();
    let window = screen
        .ctx
        .memory(|memory| memory.area_rect(Id::unique(("drawing-properties", dialog.draft().id()))))
        .expect("the dialog is shown");
    let off = window.center() - content.center();
    assert!(
        off.length() <= 1.0,
        "the dialog is centred at {:?}, the screen at {:?}",
        window.center(),
        content.center()
    );

    // Still a window: drag it by its header and it stays where it was put.
    let grab = window.left_top() + vec2(40.0, 24.0);
    let delta = vec2(120.0, 80.0);
    let button = |pos, pressed| egui::Event::PointerButton {
        pos,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    for events in [
        vec![egui::Event::PointerMoved(grab)],
        vec![button(grab, true)],
        vec![egui::Event::PointerMoved(grab + delta * 0.5)],
        vec![egui::Event::PointerMoved(grab + delta)],
        vec![button(grab + delta, false)],
        Vec::new(),
        Vec::new(),
    ] {
        screen.run(events, |ui| {
            dialog.show(ui.ctx(), &mut store);
        });
    }
    let id = Id::unique(("drawing-properties", dialog.draft().id()));
    let dragged = screen
        .ctx
        .memory(|memory| memory.area_rect(id))
        .expect("the dialog is still shown");
    let moved = dragged.min - window.min;
    assert!(
        (moved - delta).length() <= 1.5,
        "the window moved by {moved:?}, not {delta:?}"
    );

    // And it does not snap back to the centre on the frame after the drag.
    screen.run(Vec::new(), |ui| {
        dialog.show(ui.ctx(), &mut store);
    });
    let settled = screen
        .ctx
        .memory(|memory| memory.area_rect(id))
        .expect("the dialog is still shown");
    assert!(
        (settled.min - dragged.min).length() <= 0.5,
        "the window stayed where it was dragged"
    );
}

/// A press outside the dialog puts it away, and that press is not the chart's: the click that
/// dismisses the dialog must not also select or place a drawing behind it.
#[test]
fn a_press_outside_the_dialog_closes_it_and_the_chart_does_not_get_it() {
    use crate::ui::render_tests::Clicker;
    let mut store = templates();
    let mut dialog = DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");
    let drawing_id = dialog.draft().id();
    let mut screen = Clicker::new(vec2(1200.0, 900.0));
    let mut open = true;
    let mut ended = None;
    let mut chart_clicks = 0;
    // The dialog over a full-screen clickable stand-in for the chart.
    let mut body = |ui: &mut egui::Ui| {
        let (_, behind) = ui.allocate_exact_size(ui.available_size(), egui::Sense::click());
        if behind.clicked() {
            chart_clicks += 1;
        }
        if open {
            match dialog.show(ui.ctx(), &mut store) {
                Outcome::Open => {}
                outcome => {
                    ended = Some(outcome);
                    open = false;
                }
            }
        }
    };
    for _ in 0..2 {
        screen.frame(Vec::new(), &mut body);
    }
    let window = screen
        .ctx()
        .memory(|memory| memory.area_rect(Id::unique(("drawing-properties", drawing_id))))
        .expect("the dialog is shown");
    let outside = egui::pos2((window.left() - 12.0).max(4.0), window.center().y);
    assert!(!window.contains(outside), "the press is outside the dialog");

    screen.click_at(outside, &mut body);
    // The dialog is gone, so the chart under it answers the next click again: no ghost layer
    // left over the chart by the one that took the dismissing press.
    screen.click_at(outside, &mut body);
    assert_eq!(
        ended,
        Some(Outcome::Cancel),
        "a press outside dismisses the dialog"
    );
    assert_eq!(
        chart_clicks, 1,
        "the dismissing click was not the chart's, and a later one is"
    );
}

/// The click that opens the dialog can arrive as a press and a release in the same frame, as it
/// does with touch, tap-to-click, or a slow frame. That first frame must not read the press as one
/// outside the window and cancel the dialog it has just opened.
#[test]
fn the_click_that_opens_the_dialog_does_not_cancel_it() {
    let ctx = egui::Context::default();
    let mut store = templates();
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::TrendLine)).expect("dialog");
    let outside = egui::pos2(40.0, 60.0);
    let button = |pressed| egui::Event::PointerButton {
        pos: outside,
        button: egui::PointerButton::Primary,
        pressed,
        modifiers: egui::Modifiers::NONE,
    };
    let tap = vec![
        egui::Event::PointerMoved(outside),
        button(true),
        button(false),
    ];
    assert_eq!(
        frame(&ctx, &mut dialog, &mut store, tap),
        Outcome::Open,
        "the click that opens the dialog stays the opening click"
    );
    let window = ctx
        .memory(|memory| memory.area_rect(Id::unique(("drawing-properties", dialog.draft().id()))))
        .expect("the dialog is shown");
    assert!(!window.contains(outside), "the press is outside the window");

    // A press outside on a later frame is the dismissal it looks like.
    let press = vec![egui::Event::PointerMoved(outside), button(true)];
    assert_eq!(frame(&ctx, &mut dialog, &mut store, press), Outcome::Cancel);
}

/// A press inside the dialog is the dialog's, as OK, Cancel and the pages need.
#[test]
fn a_press_inside_the_dialog_leaves_it_open() {
    use crate::ui::render_tests::Clicker;
    let mut store = templates();
    let mut dialog = DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");
    let drawing_id = dialog.draft().id();
    let mut screen = Clicker::new(vec2(1200.0, 900.0));
    let mut ended = None;
    let mut body = |ui: &mut egui::Ui| match dialog.show(ui.ctx(), &mut store) {
        Outcome::Open => {}
        outcome => ended = Some(outcome),
    };
    for _ in 0..2 {
        screen.frame(Vec::new(), &mut body);
    }
    let window = screen
        .ctx()
        .memory(|memory| memory.area_rect(Id::unique(("drawing-properties", drawing_id))))
        .expect("the dialog is shown");

    screen.click_at(window.center(), &mut body);
    // And the window is above the layer that takes the outside press: its own controls work.
    screen.click_text(tr!("Visibility"), &mut body);
    assert_eq!(dialog.tab, Tab::Visibility, "the window still takes clicks");
    assert_eq!(ended, None, "a press inside leaves the dialog up");
}

/// A click in a picker opened from the dialog is the picker's: it does not dismiss the dialog as
/// a press outside would.
#[test]
fn a_click_in_a_picker_opened_from_the_dialog_keeps_the_dialog() {
    use crate::ui::render_tests::Clicker;
    let mut store = templates();
    let mut dialog = DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");
    dialog.tab = Tab::Style;
    let drawing_id = dialog.draft().id();
    let mut screen = Clicker::new(vec2(1200.0, 900.0));
    let mut ended = None;
    let mut body = |ui: &mut egui::Ui| match dialog.show(ui.ctx(), &mut store) {
        Outcome::Open => {}
        outcome => ended = Some(outcome),
    };
    for _ in 0..2 {
        screen.frame(Vec::new(), &mut body);
    }
    screen.click(tr!("Fill color"), &mut body);
    assert!(screen.popup_open(), "the well opened its picker");
    let window = screen
        .ctx()
        .memory(|memory| memory.area_rect(Id::unique(("drawing-properties", drawing_id))))
        .expect("the dialog is shown");
    let pick = screen.center_of(tr!("Saturation and brightness"));
    assert!(
        !window.contains(pick),
        "the picker is outside the dialog at {pick:?}, so only its own guard keeps the dialog up"
    );
    screen.click_at(pick, &mut body);
    assert!(screen.popup_open(), "the click stayed in the picker");
    assert_eq!(ended, None, "a click in the picker is not a press outside");
}

/// A dialog for a rectangle drawn 9 thick, whose "Save as template" prompt holds `name`, and a
/// store that already has the template "Zone" with the built-in look and the text "Zone note".
fn prompting(name: &str) -> (DrawingProperties, DrawingTemplateStore, u64) {
    let mut store = templates();
    let id = store
        .save(
            "Zone",
            Tool::Rectangle,
            &Tool::Rectangle.default_style(),
            Some("Zone note".to_owned()),
        )
        .unwrap();
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::Rectangle)).expect("dialog");
    let mut thick = dialog.style();
    thick.stroke.width = 9.0;
    dialog.set_style(thick);
    dialog.draft.set_text("Resistance");
    dialog.prompt = Some(Prompt {
        rename: None,
        name: name.to_owned(),
        error: None,
        focus: false,
        replace: None,
    });
    (dialog, store, id)
}

#[test]
fn saving_under_a_name_in_use_asks_before_replacing_it() {
    let ctx = egui::Context::default();
    let (mut dialog, mut store, id) = prompting(" zone ");
    let before = store.book().get(id).unwrap().style;
    let before_text = store.book().get(id).unwrap().text.clone();
    dialog.submit_prompt(&mut store);
    assert!(dialog.asking_to_replace());
    assert_eq!(store.book().saved().len(), 1);
    assert_eq!(
        store.book().get(id).unwrap().style,
        before,
        "nothing is replaced unasked"
    );
    assert_eq!(store.book().get(id).unwrap().text, before_text);
    // Escape answers the question and leaves the dialog and the typed name as they were.
    frame(&ctx, &mut dialog, &mut store, Vec::new());
    let outcome = frame(&ctx, &mut dialog, &mut store, vec![key(Key::Escape)]);
    assert_eq!(outcome, Outcome::Open);
    assert!(!dialog.asking_to_replace());
    assert_eq!(
        dialog.prompt.as_ref().map(|p| p.name.as_str()),
        Some(" zone ")
    );
    assert_eq!(store.book().get(id).unwrap().style, before);
    assert_eq!(store.book().get(id).unwrap().text, before_text);
}

#[test]
fn replacing_a_template_keeps_its_name_and_takes_the_drawings_style_and_text() {
    let ctx = egui::Context::default();
    let (mut dialog, mut store, id) = prompting("ZONE");
    dialog.draft.set_text("Zone words");
    dialog.submit_prompt(&mut store);
    frame(&ctx, &mut dialog, &mut store, Vec::new());
    // Return answers the question; it does not also apply the dialog.
    let outcome = frame(&ctx, &mut dialog, &mut store, vec![key(Key::Enter)]);
    assert_eq!(outcome, Outcome::Open);
    assert!(dialog.prompt.is_none());
    assert_eq!(store.book().saved().len(), 1);
    let template = store.book().get(id).unwrap();
    assert_eq!(template.name, "Zone");
    assert_eq!(template.style.stroke.width, 9.0);
    assert_eq!(template.text.as_deref(), Some("Zone words"));
    // A new session reads the replaced text too.
    assert_eq!(
        store.book().get(id).unwrap().text.as_deref(),
        Some("Zone words")
    );
}

#[test]
fn a_new_name_saves_without_asking_and_a_rename_onto_a_used_name_is_refused() {
    let (mut dialog, mut store, id) = prompting("Other");
    dialog.submit_prompt(&mut store);
    assert!(!dialog.asking_to_replace());
    assert_eq!(store.book().saved().len(), 2);
    assert_eq!(
        store
            .book()
            .named(Tool::Rectangle, "Other")
            .unwrap()
            .text
            .as_deref(),
        Some("Resistance")
    );
    // Renaming onto a name in use would silently drop that template: it stays an error.
    dialog.prompt = Some(Prompt {
        rename: Some(id),
        name: "other".to_owned(),
        error: None,
        focus: false,
        replace: None,
    });
    dialog.submit_prompt(&mut store);
    assert!(!dialog.asking_to_replace());
    assert!(dialog.prompt.as_ref().is_some_and(|p| p.error.is_some()));
    assert_eq!(store.book().get(id).unwrap().name, "Zone");
}

/// The name prompt, then the question about replacing a template, as pictures. Run by hand with
/// `DEGENVIEW_GALLERY_DIR` set.
#[test]
#[ignore = "writes images for a person to look at"]
fn gallery_of_the_replace_question() {
    use crate::ui::render_tests::{Screen, gallery_dir};
    if gallery_dir().is_none() {
        return;
    }
    let (mut dialog, mut store, _) = prompting("zone");
    let mut screen = Screen::new(vec2(640.0, 760.0));
    for (name, asking) in [
        ("dialog-template-prompt", false),
        ("dialog-template-replace", true),
    ] {
        if asking {
            dialog.submit_prompt(&mut store);
        }
        let mut last = None;
        for _ in 0..4 {
            last = Some(screen.run(Vec::new(), |ui| {
                dialog.show(ui.ctx(), &mut store);
            }));
        }
        screen.save(name, last.expect("a frame"));
    }
}

/// The new tools' pages as pictures. Run by hand with `DEGENVIEW_GALLERY_DIR` set.
#[test]
#[ignore = "writes images for a person to look at"]
fn gallery_of_the_new_pages() {
    use crate::ui::render_tests::{Screen, gallery_dir};
    if gallery_dir().is_none() {
        return;
    }
    for (name, tool, tab) in [
        ("dialog-pitchfork-style", Tool::SchiffPitchfork, Tab::Style),
        ("dialog-pitchfork-levels", Tool::Pitchfork, Tab::Levels),
        (
            "dialog-regression-inputs",
            Tool::RegressionTrend,
            Tab::Inputs,
        ),
        ("dialog-regression-style", Tool::RegressionTrend, Tab::Style),
        ("dialog-channel-style", Tool::ParallelChannel, Tab::Style),
        ("dialog-trend-line-text", Tool::TrendLine, Tab::Text),
        ("dialog-vertical-text", Tool::VerticalLine, Tab::Text),
        ("dialog-horizontal-style", Tool::HorizontalLine, Tab::Style),
        ("dialog-info-style", Tool::InfoLine, Tab::Style),
        (
            "dialog-flat-coordinates",
            Tool::FlatChannel,
            Tab::Coordinates,
        ),
        ("dialog-fib-style", Tool::FibRetracement, Tab::Style),
        ("dialog-fib-levels", Tool::FibRetracement, Tab::Levels),
        ("dialog-fan-levels", Tool::FibSpeedFan, Tab::Levels),
        ("dialog-fan-style", Tool::FibSpeedFan, Tab::Style),
        ("dialog-circles-style", Tool::FibCircles, Tab::Style),
        ("dialog-spiral-style", Tool::FibSpiral, Tab::Style),
        ("dialog-gann-square-levels", Tool::GannSquare, Tab::Levels),
        ("dialog-gann-square-style", Tool::GannSquare, Tab::Style),
        ("dialog-gann-fan-levels", Tool::GannFan, Tab::Levels),
        ("dialog-gann-box-style", Tool::GannBox, Tab::Style),
        (
            "dialog-fib-coordinates",
            Tool::FibRetracement,
            Tab::Coordinates,
        ),
        ("dialog-xabcd-style", Tool::XabcdPattern, Tab::Style),
        ("dialog-xabcd-inputs", Tool::XabcdPattern, Tab::Inputs),
        ("dialog-xabcd-text", Tool::XabcdPattern, Tab::Text),
        ("dialog-impulse-inputs", Tool::ElliottImpulse, Tab::Inputs),
        ("dialog-impulse-style", Tool::ElliottImpulse, Tab::Style),
        (
            "dialog-head-shoulders-coordinates",
            Tool::HeadAndShoulders,
            Tab::Coordinates,
        ),
        ("dialog-time-cycles-style", Tool::TimeCycles, Tab::Style),
        ("dialog-long-inputs", Tool::LongPosition, Tab::Inputs),
        ("dialog-long-style", Tool::LongPosition, Tab::Style),
        (
            "dialog-forecast-inputs",
            Tool::PositionForecast,
            Tab::Inputs,
        ),
        ("dialog-bars-inputs", Tool::BarsPattern, Tab::Inputs),
        ("dialog-ghost-inputs", Tool::GhostFeed, Tab::Inputs),
        ("dialog-vwap-inputs", Tool::AnchoredVwap, Tab::Inputs),
        (
            "dialog-profile-inputs",
            Tool::FixedRangeVolumeProfile,
            Tab::Inputs,
        ),
        (
            "dialog-measure-inputs",
            Tool::DateAndPriceRange,
            Tab::Inputs,
        ),
        (
            "dialog-price-range-coordinates",
            Tool::PriceRange,
            Tab::Coordinates,
        ),
    ] {
        let mut dialog = DrawingProperties::new(1, &drawing(tool)).expect("dialog");
        dialog.tab = tab;
        let mut store = templates();
        let mut screen = Screen::new(vec2(640.0, 760.0));
        let mut last = None;
        for _ in 0..4 {
            last = Some(screen.run(Vec::new(), |ui| {
                dialog.show(ui.ctx(), &mut store);
            }));
        }
        screen.save(name, last.expect("a frame"));
    }
}

/// The dialog's pages in the pseudo-locale, in both themes: their words come through `tr!`, so
/// none shows without brackets, and the longer text fits the sheet: no label is cut. With
/// `DEGENVIEW_GALLERY_DIR` set the pictures are written out to look at.
#[test]
fn the_dialog_draws_in_the_pseudo_locale() {
    use crate::i18n::{Locale, tr, with_locale};
    use crate::ui::render_tests::{Screen, gallery_dir};
    use crate::ui::theme::{AppTheme, RestoreDefaultTheme};
    let _theme = RestoreDefaultTheme;
    with_locale(Locale::PSEUDO, || {
        for (name, tool, tab, expected) in [
            (
                "trend-line-style",
                Tool::TrendLine,
                Tab::Style,
                vec![tr!("Template"), tr!("Thickness"), tr!("Arrowheads")],
            ),
            (
                "long-inputs",
                Tool::LongPosition,
                Tab::Inputs,
                vec![tr!("Account"), tr!("Lot size"), tr!("Leverage")],
            ),
            (
                "fib-levels",
                Tool::FibRetracement,
                Tab::Levels,
                vec![tr!("Restore defaults"), tr!("Add level")],
            ),
            (
                "text",
                Tool::Rectangle,
                Tab::Text,
                vec![tr!("Font"), tr!("Text color"), tr!("Bold")],
            ),
        ] {
            for (theme_name, app_theme) in [("dark", AppTheme::Dark), ("light", AppTheme::Light)] {
                let mut dialog = DrawingProperties::new(1, &drawing(tool)).expect("dialog");
                dialog.tab = tab;
                let mut store = templates();
                let mut screen = Screen::new(vec2(900.0, 900.0));
                crate::ui::theme::apply(&screen.ctx, app_theme);
                let mut last = None;
                for _ in 0..4 {
                    last = Some(screen.run(Vec::new(), |ui| {
                        dialog.show(ui.ctx(), &mut store);
                    }));
                }
                let last = last.expect("a frame");
                let shown = Screen::words(&last);
                for word in expected.iter().chain(&[tr!("OK"), tr!("Cancel")]) {
                    assert!(word.starts_with('['), "{word} is not in the pseudo-locale");
                    assert!(
                        shown.iter().any(|text| text == word),
                        "{name} {theme_name}: {word} is not drawn: {shown:?}"
                    );
                }
                assert_eq!(
                    Screen::truncated_text(&last),
                    Vec::<String>::new(),
                    "{name} {theme_name}: a label was cut"
                );
                if gallery_dir().is_some() {
                    screen.save(&format!("drawing-dialog-pseudo-{name}-{theme_name}"), last);
                }
            }
        }
    });
}

#[test]
fn escape_in_the_text_box_leaves_the_box_before_the_dialog() {
    use crate::ui::kit::focus::testing::type_into;
    let ctx = egui::Context::default();
    let mut store = templates();
    let mut dialog = DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");
    dialog.tab = Tab::Text;

    type_into(&ctx, Id::unique("drawing-text"), Some("note"), |events| {
        frame(&ctx, &mut dialog, &mut store, events);
    });
    let escape = vec![key(Key::Escape)];
    assert_eq!(frame(&ctx, &mut dialog, &mut store, escape), Outcome::Open);
    assert_eq!(dialog.draft.text(), "note");
}

#[test]
fn escape_in_a_number_field_leaves_the_field_before_the_dialog() {
    use crate::ui::kit::focus::testing::type_into;
    let ctx = egui::Context::default();
    let mut store = templates();
    let mut dialog = DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");
    dialog.tab = Tab::Coordinates;
    let before = dialog.draft.anchors()[0].price;
    let edit = Id::unique(("drawing-price", dialog.draft.id(), 0_usize)).with("edit");

    type_into(&ctx, edit, Some("5"), |events| {
        frame(&ctx, &mut dialog, &mut store, events);
    });
    let escape = vec![key(Key::Escape)];
    assert_eq!(frame(&ctx, &mut dialog, &mut store, escape), Outcome::Open);
    assert_eq!(
        frame(&ctx, &mut dialog, &mut store, Vec::new()),
        Outcome::Open
    );
    assert_eq!(dialog.draft.anchors()[0].price, before);
    let escape = vec![key(Key::Escape)];
    assert_eq!(
        frame(&ctx, &mut dialog, &mut store, escape),
        Outcome::Cancel
    );
}

#[test]
fn escape_closes_an_open_popup_before_the_dialog() {
    use crate::ui::render_tests::Clicker;
    let mut store = templates();
    let mut dialog = DrawingProperties::new(3, &drawing(Tool::Rectangle)).expect("dialog");
    dialog.tab = Tab::Style;
    let mut screen = Clicker::new(eframe::egui::vec2(1200.0, 900.0));
    let mut outcomes = Vec::new();
    let mut body = |ui: &mut eframe::egui::Ui| match dialog.show(ui.ctx(), &mut store) {
        Outcome::Open => {}
        ended => outcomes.push(ended),
    };
    screen.frame(Vec::new(), &mut body);
    screen.frame(Vec::new(), &mut body);
    screen.click(tr!("Fill color"), &mut body);
    assert!(screen.popup_open());

    screen.frame(vec![key(Key::Escape)], &mut body);
    screen.frame(Vec::new(), &mut body);
    assert!(!screen.popup_open(), "Esc closes the picker");
    screen.frame(vec![key(Key::Escape)], &mut body);
    assert_eq!(outcomes, [Outcome::Cancel], "only the second Esc cancels");
}

#[test]
fn only_a_look_chosen_in_the_dialog_is_new() {
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::Rectangle)).expect("dialog");
    dialog.draft.set_text("edited");
    assert!(!dialog.has_new_look(), "text is no look");
    let mut style = dialog.style();
    style.stroke.width = 4.0;
    dialog.set_style(style);
    assert!(dialog.has_new_look());
}

#[test]
fn forgetting_the_default_is_not_undone_by_ok() {
    let mut store = templates();
    let mut dialog = DrawingProperties::new(1, &drawing(Tool::Rectangle)).expect("dialog");
    let mut style = dialog.style();
    style.stroke.width = 4.0;
    dialog.set_style(style);
    store.set_default(Tool::Rectangle, &style).expect("set");

    dialog.forget_default(&mut store).expect("forget");
    assert!(store.defaults().is_empty());
    assert!(!dialog.has_new_look(), "OK must not bring it back");

    // A look chosen after forgetting is a new choice.
    style.stroke.width = 3.0;
    dialog.set_style(style);
    assert!(dialog.has_new_look());
}
