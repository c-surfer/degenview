//! The values tooltip on long press: when a press becomes it, what it lists, where it goes, and
//! that it leaves the press alone otherwise.

use super::canvas_tests::{Harness, SIZE, gather, series, wait_for_run};
use super::values_tooltip::{BEARISH, BULLISH, Hold};
use super::*;
use crate::model::{ChartCanvas, CursorMode, Drawing, Tool};

const LONG: f64 = 0.6;

/// A chart with the pointer on its plot and the crosshair there, the button not yet down.
fn hovering() -> Harness {
    let mut harness = Harness::new(ChartCanvas::default());
    harness.crosshair = Some(CrosshairInfo {
        frozen: false,
        owner_id: 1,
        x_fraction: 0.5,
        time: None,
        level: Some(HoverLevel::Price(230.0)),
    });
    harness.pointer = Some(plot_point());
    harness.draw();
    harness
}

fn plot_point() -> Pos2 {
    Pos2::new(SIZE.x * 0.5, SIZE.y * 0.4)
}

fn press(harness: &mut Harness) {
    harness.button = Some(true);
    harness.frame();
}

fn release(harness: &mut Harness) {
    harness.button = Some(false);
    harness.frame();
}

/// Holds the button down for `seconds` without moving, a frame at a time.
fn wait(harness: &mut Harness, seconds: f64) {
    harness.clock += seconds;
    harness.draw();
}

fn texts(harness: &mut Harness) -> Vec<String> {
    let frame = harness.frame();
    gather(&frame.0)
        .texts
        .into_iter()
        .map(|(_, text, _)| text)
        .collect()
}

#[test]
fn holding_still_shows_the_tooltip_and_letting_go_drops_it() {
    let mut harness = hovering();
    press(&mut harness);
    assert_eq!(
        harness.card.hold,
        Hold::Waiting {
            origin: plot_point(),
            since: harness.clock
        }
    );
    wait(&mut harness, 0.2);
    assert!(!harness.card.shows_values_tooltip(), "not yet");
    wait(&mut harness, LONG);
    assert!(harness.card.shows_values_tooltip());
    assert!(
        harness.card.values_hold_claims_drag(),
        "the press is the tooltip's"
    );
    release(&mut harness);
    assert_eq!(harness.card.hold, Hold::Idle);
    assert!(!harness.card.values_hold_claims_drag());
}

#[test]
fn a_press_that_moves_is_a_drag_and_never_the_tooltip() {
    let mut harness = hovering();
    press(&mut harness);
    harness.pointer = Some(plot_point() + Vec2::new(40.0, 0.0));
    harness.frame();
    assert_eq!(harness.card.hold, Hold::Spent);
    wait(&mut harness, LONG * 3.0);
    assert!(!harness.card.shows_values_tooltip());
    release(&mut harness);
    assert_eq!(harness.card.hold, Hold::Idle);
}

#[test]
fn a_small_tremor_is_still_a_still_hand() {
    let mut harness = hovering();
    press(&mut harness);
    harness.pointer = Some(plot_point() + Vec2::new(3.0, 2.0));
    harness.frame();
    wait(&mut harness, LONG);
    assert!(harness.card.shows_values_tooltip());
}

#[test]
fn with_the_option_off_nothing_shows() {
    let mut harness = hovering();
    harness.card.set_values_tooltip(false);
    press(&mut harness);
    wait(&mut harness, LONG * 2.0);
    assert_eq!(harness.card.hold, Hold::Idle, "never even waits");
    assert!(!harness.card.shows_values_tooltip());
}

#[test]
fn the_modes_that_use_the_press_never_show_it() {
    for mode in [CursorMode::Demonstration, CursorMode::Eraser] {
        let mut harness = hovering();
        harness.card.set_cursor_mode(mode);
        press(&mut harness);
        wait(&mut harness, LONG * 2.0);
        assert!(!harness.card.shows_values_tooltip(), "{mode:?}");
    }
    for mode in [CursorMode::Cross, CursorMode::Dot, CursorMode::Arrow] {
        let mut harness = hovering();
        harness.card.set_cursor_mode(mode);
        press(&mut harness);
        wait(&mut harness, LONG);
        assert!(harness.card.shows_values_tooltip(), "{mode:?}");
    }
}

#[test]
fn a_press_that_starts_off_the_plot_or_on_a_drawing_is_not_ours() {
    // Off the plot: on the price axis.
    let mut harness = hovering();
    harness.pointer = Some(Pos2::new(SIZE.x - 20.0, SIZE.y * 0.4));
    harness.draw();
    press(&mut harness);
    wait(&mut harness, LONG * 2.0);
    assert!(!harness.card.shows_values_tooltip(), "the axis");
    release(&mut harness);

    // On a drawing: a rectangle over the whole plot.
    let mut harness = hovering();
    let covering = Drawing::build(
        Tool::Rectangle,
        1,
        &[
            crate::model::Anchor {
                time_ms: 0,
                price: 0.0,
            },
            crate::model::Anchor {
                time_ms: 400 * super::canvas_tests::HOUR,
                price: 10_000.0,
            },
        ],
        Tool::Rectangle.default_style(),
    )
    .expect("a rectangle");
    harness.drawings.push(covering);
    // Selected, so that its inside is a place to press it.
    harness.selected = vec![1];
    harness.draw();
    press(&mut harness);
    wait(&mut harness, LONG * 2.0);
    assert!(
        !harness.card.shows_values_tooltip(),
        "a drawing's press is the drawing's"
    );
}

#[test]
fn the_tooltip_names_the_bar_with_the_values_the_frame_holds() {
    let mut harness = hovering();
    harness.indicators.show_ema = true;
    harness.indicators.show_bollinger = true;
    harness.draw();
    let quiet = texts(&mut harness);
    assert!(
        !quiet.contains(&"Chg".to_owned()),
        "no tooltip before the hold"
    );
    press(&mut harness);
    wait(&mut harness, LONG);
    let shown = texts(&mut harness);
    for label in [
        "O", "H", "L", "C", "Vol", "Chg", "BB upper", "BB basis", "BB lower",
    ] {
        assert!(
            shown.iter().any(|text| text == label),
            "{label} is listed: {shown:?}"
        );
    }
    assert!(
        shown.iter().any(|text| text.starts_with("EMA ")),
        "{shown:?}"
    );
    release(&mut harness);
    assert!(
        !texts(&mut harness).contains(&"Chg".to_owned()),
        "gone with the button"
    );
}

#[test]
fn the_tooltip_stays_inside_the_chart_wherever_the_pointer_is() {
    for at in [
        Pos2::new(SIZE.x * 0.5, SIZE.y * 0.4),
        Pos2::new(SIZE.x - 90.0, SIZE.y - 90.0),
        Pos2::new(40.0, 120.0),
    ] {
        let mut harness = hovering();
        harness.indicators.show_ema = true;
        harness.pointer = Some(at);
        harness.draw();
        press(&mut harness);
        wait(&mut harness, LONG);
        let frame = harness.frame();
        let shown = gather(&frame.0);
        let chart = Rect::from_min_size(Pos2::ZERO, SIZE);
        for (pos, text, _) in &shown.texts {
            if text == "Chg" {
                assert!(
                    chart.contains(*pos),
                    "{text} at {pos:?} for the pointer at {at:?}"
                );
            }
        }
        assert!(
            shown.texts.iter().any(|(_, text, _)| text == "Chg"),
            "{at:?}"
        );
    }
}

#[test]
fn scripts_plots_on_the_chart_and_in_their_panes_are_listed() {
    let mut harness = hovering();
    let overlay = harness.card.add_pine_instance(
        None,
        "Overlay",
        "//@version=6\nindicator(\"Overlay\", overlay = true)\nplot(close, title = \"Close line\")\n",
    );
    let pane = harness.card.add_pine_instance(
        None,
        "Pane",
        "//@version=6\nindicator(\"Pane\")\nplot(open, title = \"Open pane\")\n",
    );
    wait_for_run(&mut harness, overlay);
    wait_for_run(&mut harness, pane);
    harness.draw();
    press(&mut harness);
    wait(&mut harness, LONG);
    let shown = texts(&mut harness);
    for name in ["Close line", "Open pane"] {
        assert!(shown.iter().any(|text| text == name), "{name}: {shown:?}");
    }
}

/// The text of every row of the tooltip and where it was drawn, for a chart with `plots` script
/// plots under the pointer and two panes below the price chart (which make its plot short).
fn crowded(plots: usize, title: &str) -> (Vec<(Pos2, String)>, Rect, Vec<Rect>) {
    let mut harness = hovering();
    let mut source = String::from("//@version=6\nindicator(\"Crowd\", overlay = true)\n");
    for index in 0..plots {
        source.push_str(&format!(
            "plot(close + {index}, title = \"{title}{index}\")\n"
        ));
    }
    let overlay = harness.card.add_pine_instance(None, "Crowd", &source);
    let panes = [
        harness.card.add_pine_instance(
            None,
            "One",
            "//@version=6\nindicator(\"One\")\nplot(close, title = \"One line\")\n",
        ),
        harness.card.add_pine_instance(
            None,
            "Two",
            "//@version=6\nindicator(\"Two\")\nplot(open, title = \"Two line\")\n",
        ),
    ];
    wait_for_run(&mut harness, overlay);
    for pane in panes {
        wait_for_run(&mut harness, pane);
    }
    harness.draw();
    press(&mut harness);
    wait(&mut harness, LONG);
    let frame = harness.frame();
    let plot = harness.card.probe.expect("the chart was drawn").plot;
    let drawn = gather(&frame.0);
    let boxed = theme::chrome().gamma_multiply(0.97);
    let boxes = drawn
        .rects
        .iter()
        .filter(|(_, fill)| *fill == boxed)
        .map(|(rect, _)| *rect)
        .collect();
    let shown = drawn
        .texts
        .into_iter()
        .map(|(at, text, _)| (at, text))
        .collect();
    (shown, plot, boxes)
}

#[test]
fn a_tooltip_with_more_rows_than_the_plot_holds_stops_above_the_next_pane_and_counts_the_rest() {
    let (texts, plot, boxes) = crowded(24, "Plot ");
    assert!(
        boxes
            .iter()
            .all(|boxed| plot.expand(0.5).contains_rect(*boxed)),
        "the box {boxes:?} is not inside the plot {plot:?}"
    );
    let label = |text: &String| text == "Chg" || text.starts_with("Plot ");
    let rows: Vec<_> = texts.iter().filter(|(_, text)| label(text)).collect();
    assert!(!rows.is_empty(), "the tooltip is there: {texts:?}");
    for (at, text) in &rows {
        assert!(
            at.y >= plot.top() && at.y + 11.0 <= plot.bottom() + 0.5,
            "{text} at {at:?} is outside the plot {plot:?}"
        );
    }
    let more = texts
        .iter()
        .find_map(|(_, text)| {
            text.strip_prefix('+')?
                .strip_suffix(" more")?
                .parse::<usize>()
                .ok()
        })
        .expect("the rows that did not fit are counted");
    // Plots 0..24, the bar's rows and the panes' own: what was shown and what was not add up.
    let shown_plots = rows
        .iter()
        .filter(|(_, text)| text.starts_with("Plot "))
        .count();
    assert!(shown_plots < 24, "not every plot fits");
    assert!(
        more >= 24 - shown_plots,
        "{more} hidden of the {shown_plots} plots shown"
    );
}

#[test]
fn a_tooltip_that_fits_has_no_counter_and_a_long_name_is_cut_to_the_plot() {
    let (texts, _, _) = crowded(1, "Plot ");
    assert!(
        !texts.iter().any(|(_, text)| text.ends_with(" more")),
        "nothing was left out: {texts:?}"
    );
    let long = "a very long name of a script plot that goes on and on and on and on and on and on and on and on and on and on and on and on and on and on and on and on and on ";
    let (texts, plot, boxes) = crowded(2, long);
    assert!(
        texts
            .iter()
            .any(|(_, text)| text.starts_with("a very long")),
        "the plots are listed: {texts:?}"
    );
    assert!(!boxes.is_empty(), "the tooltip is drawn");
    assert!(
        boxes
            .iter()
            .all(|boxed| plot.expand(0.5).contains_rect(*boxed)),
        "a long name widened the box {boxes:?} past the plot {plot:?}"
    );
}

#[test]
fn long_values_wrap_inside_a_narrow_chart_and_stay_inside_the_box() {
    let mut harness = Harness::new(ChartCanvas::default());
    harness.size = Vec2::new(360.0, 520.0);
    harness.crosshair = Some(CrosshairInfo {
        frozen: false,
        owner_id: 1,
        x_fraction: 0.5,
        time: None,
        level: Some(HoverLevel::Price(230.0)),
    });
    let at = Pos2::new(harness.size.x * 0.5, harness.size.y * 0.4);
    harness.pointer = Some(at);
    // Eleven-digit prices to eight places: a four-price candle row is far wider than the chart.
    let script = "//@version=6\nindicator(\"Wide\", overlay = true)\n\
        plotcandle(close * 1e9, close * 1e9 + 1e8, close * 1e9 - 1e8, close * 1e9 + 12345678.12345678, title = \"Candle\")\n\
        plot(close * 1e9 + 0.12345678, title = \"Big\")\n";
    let id = harness.card.add_pine_instance(None, "Wide", script);
    wait_for_run(&mut harness, id);
    harness.draw();
    press(&mut harness);
    wait(&mut harness, LONG);
    let frame = harness.frame();
    let plot = harness.card.probe.expect("the chart was drawn").plot;
    let drawn = gather(&frame.0);
    let boxed = theme::chrome().gamma_multiply(0.97);
    let boxes: Vec<Rect> = drawn
        .rects
        .iter()
        .filter(|(_, fill)| *fill == boxed)
        .map(|(rect, _)| *rect)
        .collect();
    assert_eq!(boxes.len(), 1, "the tooltip is drawn");
    let boxed = boxes[0];
    assert!(
        plot.expand(0.5).contains_rect(boxed),
        "the box {boxed:?} is not inside the plot {plot:?}"
    );
    // Everything the tooltip wrote, as drawn, lies inside its box: a long value neither runs off
    // the box nor lands on its name.
    let mut written = Vec::new();
    for clipped in &frame.0 {
        collect_text(&clipped.shape, &mut written);
    }
    let rows: Vec<_> = written
        .iter()
        .filter(|(rect, _)| {
            rect.top() >= boxed.top() - 0.5
                && rect.top() <= boxed.bottom()
                && rect.left() < plot.right()
        })
        .collect();
    assert!(rows.len() > 8, "rows were drawn: {rows:?}");
    for (rect, text) in rows {
        assert!(
            boxed.expand(0.5).contains_rect(*rect),
            "{text} is drawn over {rect:?}, outside the box {boxed:?}"
        );
    }
}

/// The rectangle and words of every text in `shape`.
fn collect_text(shape: &Shape, out: &mut Vec<(Rect, String)>) {
    match shape {
        Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect_text(shape, out)),
        Shape::Text(text) => {
            out.push((shape.visual_bounding_rect(), text.galley.text().to_owned()))
        }
        _ => {}
    }
}

/// The tooltip's box and the text of every row in it, with the ink of each text's last section.
fn tooltip_texts(harness: &mut Harness) -> Vec<(String, Color32)> {
    fn find_box(shape: &Shape, fill: Color32) -> Option<Rect> {
        match shape {
            Shape::Rect(rect) if rect.fill == fill => Some(rect.rect),
            Shape::Vec(shapes) => shapes.iter().find_map(|shape| find_box(shape, fill)),
            _ => None,
        }
    }
    fn collect(shape: &Shape, boxed: Rect, out: &mut Vec<(String, Color32)>) {
        match shape {
            Shape::Text(text) => {
                let bounds = Rect::from_min_size(text.pos, text.galley.size());
                if boxed.contains(bounds.center()) {
                    let ink = text
                        .galley
                        .job
                        .sections
                        .last()
                        .map_or(Color32::PLACEHOLDER, |section| section.format.color);
                    out.push((text.galley.text().to_owned(), ink));
                }
            }
            Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, boxed, out)),
            _ => {}
        }
    }
    let (shapes, _) = harness.frame();
    let fill = theme::chrome().gamma_multiply(0.97);
    let boxed = shapes
        .iter()
        .find_map(|clipped| find_box(&clipped.shape, fill))
        .expect("the tooltip box");
    let mut out = Vec::new();
    for clipped in &shapes {
        collect(&clipped.shape, boxed, &mut out);
    }
    out
}

/// Paints the candles of `harness` in `color` (palette and candle overrides alike).
fn colour_candles(harness: &mut Harness, color: [u8; 3]) {
    let appearance = harness.card.appearance_mut();
    appearance.bullish = Some(color);
    appearance.bearish = Some(color);
    let rgba = [color[0], color[1], color[2], 255];
    let candles = &mut appearance.style.candles;
    candles.up_body = Some(rgba);
    candles.down_body = Some(rgba);
    candles.up_border = Some(rgba);
    candles.down_border = Some(rgba);
    candles.up_wick = Some(rgba);
    candles.down_wick = Some(rgba);
}

/// A chart of identical candles with the given open and close, painted in `color`, whose values
/// tooltip is showing: the harness and the tooltip's texts with their inks.
fn tooltip_for_bars(
    open: f64,
    close: f64,
    color: [u8; 3],
    show_ema: bool,
) -> (Harness, Vec<(String, Color32)>) {
    let mut harness = hovering();
    let (high, low) = (open.max(close) + 5.0, open.min(close) - 5.0);
    harness.candles = series(300)
        .into_iter()
        .map(|bar| Kline {
            open,
            high,
            low,
            close,
            volume: 50.0,
            ..bar
        })
        .collect();
    harness.indicators.show_ema = show_ema;
    colour_candles(&mut harness, color);
    harness.draw();
    press(&mut harness);
    wait(&mut harness, LONG);
    let drawn = tooltip_texts(&mut harness);
    (harness, drawn)
}

#[test]
fn the_values_tooltip_names_bars_in_green_or_red_whatever_colour_the_candles_are() {
    for (case, open, close, expected) in [
        ("bullish", 100.0, 110.0, BULLISH),
        ("bearish", 110.0, 100.0, BEARISH),
        ("doji", 100.0, 100.0, BULLISH),
    ] {
        for color in [[0u8; 3], [0, 0, 255]] {
            let (harness, drawn) = tooltip_for_bars(open, close, color, true);
            let price = harness.card.price_format();
            let high = open.max(close) + 5.0;
            let low = open.min(close) - 5.0;
            let values = [
                price.format(open),
                price.format(high),
                price.format(low),
                price.format(close),
                crate::model::watchlist::quote::compact_number(50.0),
                format!("+{} (+0.00%)", price.format(0.0)),
            ];
            let ink_of = |text: &str| {
                drawn
                    .iter()
                    .find_map(|(drawn_text, ink)| (drawn_text == text).then_some(*ink))
            };
            for value in &values {
                let ink = ink_of(value)
                    .unwrap_or_else(|| panic!("{case} {color:?}: {value} not in {drawn:?}"));
                assert_eq!(ink, expected, "{case} {color:?}: {value} is drawn {ink:?}");
            }
            assert!(
                drawn
                    .iter()
                    .all(|(_, ink)| *ink != Color32::from_rgb(color[0], color[1], color[2])),
                "{case} {color:?}: the candle colour leaks into the tooltip: {drawn:?}"
            );
            // Labels stay secondary and the indicator's row stays primary.
            assert_eq!(ink_of("O"), Some(theme::text_secondary()));
            let close_inks: Vec<Color32> = drawn
                .iter()
                .filter(|(text, _)| *text == price.format(close))
                .map(|(_, ink)| *ink)
                .collect();
            assert!(
                close_inks.contains(&expected) && close_inks.contains(&theme::text_primary()),
                "{case} {color:?}: the EMA row keeps the primary ink: {close_inks:?}"
            );
        }
    }
}

#[test]
fn the_values_line_takes_the_drawn_types_colours_and_the_tooltip_green_or_red() {
    const UP: [u8; 4] = [200, 100, 50, 255];
    let up = Color32::from_rgb(200, 100, 50);
    for chart_type in [ChartType::Bars, ChartType::Kagi] {
        let mut harness = hovering();
        harness.card.set_chart_type(chart_type);
        let style = harness.card.chart_style_mut();
        (style.bars.up, style.kagi.up) = (Some(UP), Some(UP));
        (style.bars.down, style.kagi.down) = (Some(UP), Some(UP));
        harness.draw();
        // A values-line item is one text of a label and a value; a tooltip's value stands alone.
        let inked = |harness: &mut Harness, sections: usize, color: Color32| {
            harness.frame().0.iter().any(|clipped| {
                matches!(&clipped.shape, Shape::Text(text)
                    if text.galley.job.sections.len() == sections
                        && text.galley.job.sections[sections - 1].format.color == color)
            })
        };
        assert!(inked(&mut harness, 2, up), "{chart_type:?}: the readout");
        assert!(
            !inked(&mut harness, 1, up),
            "{chart_type:?}: no tooltip yet"
        );
        press(&mut harness);
        wait(&mut harness, LONG);
        assert!(
            inked(&mut harness, 1, BULLISH) || inked(&mut harness, 1, BEARISH),
            "{chart_type:?}: the tooltip takes the bar's direction colour"
        );
        assert!(
            !inked(&mut harness, 1, up),
            "{chart_type:?}: the tooltip ignores the style's bar colour"
        );
    }
}
