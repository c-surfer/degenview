//! The toolbar's chart grid menu: the presets, one for each number of charts, each drawn small,
//! and beside them what the tab's charts share (`ui::workspace::link_charts`).

use crate::i18n::tr_n;
use crate::model::ChartSyncSettings;
use crate::ui::kit;
use crate::ui::theme;
use crate::ui::workspace::link_charts;
use degenview_chart_core::grid;
use eframe::egui::{self, Color32, Rect, Response, Sense, Stroke, Ui, Vec2, pos2, vec2};

/// The room between the two columns, with the rule down its middle.
const DIVIDER: f32 = 11.0;
/// Above the first preset and under the last, beside the link column: what the column leaves
/// there itself, so the two read level.
const PRESET_INSET: f32 = 4.0;

/// What the menu needs of the tab.
#[derive(Clone, Debug)]
pub struct GridMenu {
    /// The preset the grid is in, if it is in one.
    pub current: Option<grid::Preset>,
    /// The most charts a preset may ask for.
    pub most: usize,
    /// `None` with fewer than two market charts: there is nothing to link.
    pub link: Option<Linking>,
}

/// What the link column shows.
#[derive(Clone, Debug)]
pub struct Linking {
    pub sync: ChartSyncSettings,
    /// Charts that cannot take part in time linking, by title.
    pub excluded: Vec<String>,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Pick {
    Preset(grid::Preset),
    Sync(ChartSyncSettings),
}

/// Draws the menu hanging off `response`, and returns what was picked. A preset ends the menu; a
/// switch leaves it open.
pub fn show(ui: &Ui, response: &Response, menu: &GridMenu) -> Option<Pick> {
    // The button is drawn every frame: measure only once the menu is wanted.
    let id = egui::Popup::default_response_id(response);
    if !response.clicked() && !egui::Popup::is_id_open(ui.ctx(), id) {
        return None;
    }
    let labels =
        grid::PRESETS.map(|preset| tr_n!(preset.charts(), "{count} chart", "{count} charts"));
    // The em space stands in for the check at the end of the current row when measuring.
    let rows: Vec<(&str, Option<&str>)> = labels
        .iter()
        .map(|label| (label.as_str(), Some("\u{2003}")))
        .collect();
    let presets = kit::menu_width_for_rows(ui, &rows, 0.0) - kit::MENU_FRAME_MARGIN;
    let width = presets
        + menu
            .link
            .as_ref()
            .map_or(0.0, |_| DIVIDER + link_charts::width(ui));
    let popup = kit::menu_popup(response)
        .align(egui::RectAlign::BOTTOM)
        .gap(4.0)
        .width(width + kit::MENU_FRAME_MARGIN);
    // How tall the link column stood last frame: the presets are spread down it.
    let remembered = response.id.with("grid-menu-column");
    let height: f32 = match menu.link {
        Some(_) => ui.data(|data| data.get_temp(remembered)).unwrap_or(0.0),
        None => 0.0,
    };
    let mut pick = None;
    kit::show_popup(response, popup, |ui| {
        ui.set_width(width);
        ui.spacing_mut().item_spacing = Vec2::ZERO;
        ui.horizontal_top(|ui| {
            let rows = ui.vertical(|ui| {
                ui.set_width(presets);
                if height > 0.0 {
                    ui.add_space(PRESET_INSET);
                }
                for (index, (preset, label)) in grid::PRESETS.into_iter().zip(&labels).enumerate() {
                    if index > 0 {
                        ui.add_space(preset_gap(height));
                    }
                    let glyph = |painter: &egui::Painter, rect: Rect, color: Color32| {
                        preset_glyph(painter, rect, preset, color);
                    };
                    let row = kit::MenuRow {
                        glyph: Some(&glyph),
                        current: menu.current == Some(preset),
                        enabled: preset.charts() <= menu.most,
                        ..kit::MenuRow::new(label)
                    };
                    if kit::menu_row(ui, row).clicked() {
                        pick = Some(Pick::Preset(preset));
                        ui.close();
                    }
                }
            });
            let Some(link) = &menu.link else {
                return;
            };
            let (gap, _) = ui.allocate_exact_size(vec2(DIVIDER, 0.0), Sense::hover());
            let column = ui.vertical(|ui| link_charts::show(ui, link.sync, &link.excluded));
            if let Some(sync) = column.inner {
                pick = Some(Pick::Sync(sync));
            }
            let drawn = column.response.rect.height();
            if drawn != height {
                ui.data_mut(|data| data.insert_temp(remembered, drawn));
                ui.ctx().request_repaint();
            }
            let bottom = column
                .response
                .rect
                .bottom()
                .max(rows.response.rect.bottom());
            ui.painter().vline(
                gap.center().x,
                gap.top()..=bottom,
                Stroke::new(1.0, theme::separator()),
            );
        });
    });
    pick
}

/// The room between two presets that takes them down a column `height` tall; none without one.
fn preset_gap(height: f32) -> f32 {
    let rows = grid::PRESETS.len() as f32;
    let free = height - 2.0 * PRESET_INSET - rows * kit::MENU_ROW_HEIGHT;
    (free / (rows - 1.0)).max(0.0)
}

/// A preset's shape in a menu row's icon slot: a rounded hairline frame with one filled card for
/// each chart of the preset, the cards one gap in from the frame and from each other.
///
/// Every edge is measured on the screen's own pixel grid, so the frame keeps its one point of width
/// (two device pixels on a doubled screen) and no line smears across two.
fn preset_glyph(painter: &egui::Painter, rect: Rect, preset: grid::Preset, color: Color32) {
    /// The frame's hairline, and the room kept between it and the cards and between two cards.
    const HAIRLINE: f32 = 1.0;
    const GAP: f32 = 1.0;

    let scale = painter.ctx().pixels_per_point();
    let px = |at: f32| (at * scale).round() as i32;
    let point = |at: i32| at as f32 / scale;
    let (hairline, gap) = (px(HAIRLINE).max(1), px(GAP).max(1));
    let frame = Rect::from_min_max(
        pos2(point(px(rect.left())), point(px(rect.top()))),
        pos2(point(px(rect.right())), point(px(rect.bottom()))),
    );
    painter.rect_stroke(
        frame,
        2.0,
        Stroke::new(HAIRLINE, color),
        egui::StrokeKind::Inside,
    );
    let (left, top) = (
        px(frame.left()) + hairline + gap,
        px(frame.top()) + hairline + gap,
    );
    let (right, bottom) = (
        px(frame.right()) - hairline - gap,
        px(frame.bottom()) - hairline - gap,
    );
    // The cards are the shape's share of the room left inside the frame; the faint ink leaves the
    // frame, and so the preset's outline, the stronger mark.
    let ink = color.gamma_multiply(0.72);
    let cards = split(left, right, &preset.column_shares(), gap);
    for (column, (across, across_end)) in cards.into_iter().enumerate() {
        let heights = vec![1; preset.rows()[column]];
        for (down, down_end) in split(top, bottom, &heights, gap) {
            if across_end > across && down_end > down {
                painter.rect_filled(
                    Rect::from_min_max(
                        pos2(point(across), point(down)),
                        pos2(point(across_end), point(down_end)),
                    ),
                    0.0,
                    ink,
                );
            }
        }
    }
}

/// `shares` runs from `from` to `to`, `gap` pixels apart, each edge on a whole pixel: the runs meet
/// the pixel grid exactly instead of landing between two of its lines.
fn split(from: i32, to: i32, shares: &[u32], gap: i32) -> Vec<(i32, i32)> {
    let count = shares.len() as i32;
    let total: u64 = shares.iter().map(|&share| u64::from(share.max(1))).sum();
    let room = to - from - gap * (count - 1);
    if count == 0 || total == 0 || room < count {
        return Vec::new();
    }
    let at = |cum: u64| from + (f64::from(room) * cum as f64 / total as f64).round() as i32;
    let mut before = 0;
    shares
        .iter()
        .enumerate()
        .map(|(index, &share)| {
            let start = before;
            before += u64::from(share.max(1));
            let edge = gap * index as i32;
            (at(start) + edge, at(before) + edge)
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use eframe::egui::{Pos2, Shape};

    /// A button that owns the menu, and where each text was drawn in the last frame.
    struct Rig {
        ctx: egui::Context,
        time: f64,
        menu: GridMenu,
        button: Pos2,
        /// Where the open menu was drawn.
        popup: Option<Rect>,
        words: Vec<(String, Pos2)>,
    }

    impl Rig {
        fn new(link: Option<Linking>) -> Self {
            Self {
                ctx: egui::Context::default(),
                time: 0.0,
                menu: GridMenu {
                    current: None,
                    most: 6,
                    link,
                },
                button: Pos2::ZERO,
                popup: None,
                words: Vec::new(),
            }
        }

        fn frame(&mut self, events: Vec<egui::Event>) -> Option<Pick> {
            self.time += 0.1;
            let raw = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(900.0, 700.0))),
                time: Some(self.time),
                events,
                ..Default::default()
            };
            let (menu, mut pick, mut button) = (self.menu.clone(), None, Pos2::ZERO);
            let mut popup = None;
            let mut output = self.ctx.clone().run_ui(raw, |ui| {
                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    ui.add_space(600.0);
                    let response = ui.button("grid");
                    button = response.rect.center();
                    pick = show(ui, &response, &menu).or(pick);
                    let id = egui::Popup::default_response_id(&response);
                    popup = ui.ctx().memory(|memory| memory.area_rect(id));
                });
            });
            output.textures_delta.clear();
            self.button = button;
            self.popup = popup;
            self.words = output
                .shapes
                .iter()
                .filter_map(|clipped| match &clipped.shape {
                    Shape::Text(text) => Some((
                        text.galley.text().to_owned(),
                        text.pos + text.galley.size() / 2.0,
                    )),
                    _ => None,
                })
                .collect();
            pick
        }

        fn click(&mut self, at: Pos2) -> Option<Pick> {
            let button = |pressed| egui::Event::PointerButton {
                pos: at,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            let mut pick = self.frame(vec![egui::Event::PointerMoved(at)]);
            pick = self.frame(vec![button(true)]).or(pick);
            pick = self.frame(vec![button(false)]).or(pick);
            for _ in 0..3 {
                pick = self.frame(Vec::new()).or(pick);
            }
            pick
        }

        fn open(&mut self) {
            self.frame(Vec::new());
            assert_eq!(self.click(self.button), None, "opening picks nothing");
        }

        fn at(&self, word: &str) -> Option<Pos2> {
            self.words
                .iter()
                .find(|(text, _)| text == word)
                .map(|&(_, at)| at)
        }
    }

    fn linking() -> Linking {
        Linking {
            sync: ChartSyncSettings::default(),
            excluded: Vec::new(),
        }
    }

    #[test]
    fn the_link_switches_stand_right_of_the_presets_and_leave_the_menu_open() {
        let mut rig = Rig::new(Some(linking()));
        rig.open();
        let preset = rig.at("4 charts").expect("the presets");
        let switch = rig.at("Sync zoom level").expect("the link column");
        assert!(switch.x > preset.x, "{switch:?} is right of {preset:?}");

        let mut wanted = ChartSyncSettings::default();
        wanted.horizontal_zoom = !wanted.horizontal_zoom;
        assert_eq!(rig.click(switch), Some(Pick::Sync(wanted)));
        assert!(rig.at("4 charts").is_some(), "still open");

        let preset_pick = Pick::Preset(grid::PRESETS[3]);
        assert_eq!(rig.click(preset), Some(preset_pick));
        assert!(rig.at("4 charts").is_none(), "a preset ends the menu");
    }

    #[test]
    fn a_tab_with_nothing_to_link_has_only_the_presets() {
        let mut rig = Rig::new(None);
        rig.open();
        assert!(rig.at("4 charts").is_some());
        assert_eq!(rig.at("Sync zoom level"), None);
    }

    #[test]
    fn the_menu_hangs_centred_under_its_button() {
        let mut rig = Rig::new(Some(linking()));
        rig.open();
        let popup = rig.popup.expect("open");
        assert!(
            (popup.center().x - rig.button.x).abs() <= 1.0,
            "{popup:?} under {:?}",
            rig.button
        );
    }

    #[test]
    fn the_presets_reach_down_the_link_column() {
        let mut rig = Rig::new(Some(linking()));
        rig.open();
        let heading = rig.at("Link charts").expect("the heading");
        let note = rig
            .at("Vertical scales remain independent.")
            .expect("the note");
        let first = rig.at("1 chart").expect("the first preset");
        let last = rig.at("6 charts").expect("the last preset");
        assert!((first.y - heading.y).abs() <= 4.0, "{first:?} {heading:?}");
        assert!((last.y - note.y).abs() <= 8.0, "{last:?} {note:?}");
    }

    /// A frame large enough to hold a glyph, at the scale the context is set to.
    fn screen_frame() -> egui::RawInput {
        egui::RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(240.0, 200.0))),
            ..Default::default()
        }
    }

    /// What one preset's glyph painted in one frame: each rectangle's shape, its stroke and fill.
    fn glyph_shapes(
        ctx: &egui::Context,
        slot: Rect,
        preset: grid::Preset,
    ) -> Vec<(Rect, Stroke, Color32)> {
        let mut output = ctx.run_ui(screen_frame(), |ui| {
            preset_glyph(ui.painter(), slot, preset, Color32::WHITE);
        });
        output.textures_delta.clear();
        output
            .shapes
            .into_iter()
            .filter_map(|clipped| match clipped.shape {
                Shape::Rect(shape) => Some((shape.rect, shape.stroke, shape.fill)),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn the_preset_glyphs_keep_to_their_slot_on_the_pixel_grid() {
        // A slot whose origin sits between the pixels, so the glyph has to snap its edges.
        let slot = Rect::from_min_size(pos2(10.25, 10.5), Vec2::splat(12.0));
        for pixels_per_point in [1.5, 2.0] {
            let ctx = egui::Context::default();
            ctx.set_pixels_per_point(pixels_per_point);
            // The scale takes hold at the start of the next pass.
            let mut frame = ctx.run_ui(screen_frame(), |_| {});
            frame.textures_delta.clear();
            let scale = ctx.pixels_per_point();
            assert!(
                (scale - pixels_per_point).abs() < 1e-6,
                "drawn at {scale} pixels per point"
            );
            let on_grid = |at: f32| ((at * scale).round() - at * scale).abs() < 1e-3;
            for preset in grid::PRESETS {
                let shapes = glyph_shapes(&ctx, slot, preset);
                let (mut frame, mut cards) = (None, Vec::new());
                for (rect, stroke, fill) in shapes {
                    for at in [rect.min.x, rect.min.y, rect.max.x, rect.max.y] {
                        assert!(
                            on_grid(at),
                            "{scale}: {rect:?} of {} charts sits between the pixels",
                            preset.charts()
                        );
                    }
                    if stroke.width > 0.0 {
                        assert!(
                            frame.replace((rect, stroke.width)).is_none(),
                            "{scale}: {} charts have one frame",
                            preset.charts()
                        );
                    } else if fill.a() > 0 {
                        cards.push(rect);
                    }
                }
                let (frame, stroke) = frame.expect("every preset is drawn inside a frame");
                assert_eq!(
                    cards.len(),
                    preset.charts(),
                    "{scale}: a card per chart in {:?}",
                    preset.rows()
                );
                // Snapping rounds outwards by under half a device pixel at most.
                assert!(
                    slot.expand(0.5 / scale).contains_rect(frame),
                    "{scale}: {frame:?} leaves {slot:?}"
                );
                let inner = frame.shrink(stroke);
                for card in &cards {
                    assert!(
                        card.width() > 0.0 && card.height() > 0.0,
                        "{scale}: {card:?} is not a card"
                    );
                    assert!(
                        inner.contains_rect(*card),
                        "{scale}: {card:?} crosses the frame at {inner:?}"
                    );
                }
                // Neighbours keep a whole device pixel between them.
                let apart = |one: f32, other: f32| ((one - other) * scale).abs() >= 1.0 - 1e-3;
                for (index, one) in cards.iter().enumerate() {
                    for other in &cards[index + 1..] {
                        assert!(
                            apart(one.max.x, other.min.x)
                                || apart(other.max.x, one.min.x)
                                || apart(one.max.y, other.min.y)
                                || apart(other.max.y, one.min.y),
                            "{scale}: {one:?} and {other:?} touch"
                        );
                    }
                }
            }
        }
    }
}
