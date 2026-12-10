//! The chart cards of the grid: rounded, bordered panes separated by the space between them.

use crate::ui::theme;
use eframe::egui::{self, Color32, Margin, Stroke, StrokeKind, Ui};

/// Space between a card's edge and its inner content, keeping plots and controls inside the
/// rounded border.
pub const PADDING: i8 = 3;

/// The space between two cards, and between a card and the grid's edge, drawn as the panel behind
/// them: half of it comes off each side of a card.
pub const GAP: f32 = 6.0;

/// Corner radius for every grid card.
pub const CORNER_RADIUS: f32 = 6.0;

/// How strongly an outline's colour shows: enough to find the card, not to compete with it.
const OUTLINE_STRENGTH: f32 = 0.65;

/// Returns the 1 px border stroke for a grid card: dimmed accent/replay when `outline` is set,
/// or the default theme border otherwise.
fn border_stroke(outline: Option<Color32>) -> Stroke {
    let color = match outline {
        Some(color) => color.gamma_multiply(OUTLINE_STRENGTH),
        None => theme::border(),
    };
    Stroke::new(1.0, color)
}

/// Draws one card inside `ui`, inset by half a [`GAP`] so neighbours keep [`GAP`] between them,
/// with `contents` inside it. `outline` marks the card out (focus, replay).
pub fn show<R>(ui: &mut Ui, outline: Option<Color32>, contents: impl FnOnce(&mut Ui) -> R) -> R {
    let drawn = egui::Frame::new()
        .fill(theme::surface())
        .corner_radius(CORNER_RADIUS)
        .inner_margin(Margin::same(PADDING))
        .show(ui, contents);
    // A frame lays itself out from egui's rounded available rect, so its own far edge — the
    // right or the bottom — can stand up to 1/64 pt past the one the caller clipped the card
    // to. An inside stroke is snapped outward to a physical pixel, and at a width where the
    // clip's edge falls just short of one, that snapped pixel is the one the clip's scissor
    // cuts away: the whole edge vanished. The border belongs to the part of the card that is
    // seen.
    let card = drawn.response.rect.intersect(ui.clip_rect());
    ui.painter().rect_stroke(
        card,
        CORNER_RADIUS,
        border_stroke(outline),
        StrokeKind::Inside,
    );
    drawn.inner
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::snapshot::raster::{self, Scene};
    use eframe::egui::epaint::ImageDelta;
    use eframe::egui::{
        ColorImage, Context, Pos2, RawInput, Rect, Sense, TextureId, TextureOptions, UiBuilder,
        pos2, vec2,
    };

    #[test]
    fn card_metrics_match_spec() {
        assert_eq!(PADDING, 3);
        assert_eq!(CORNER_RADIUS, 6.0);
        assert_eq!(GAP, 6.0);
    }

    #[test]
    fn border_stroke_uses_theme_border_by_default_and_multiplies_outline() {
        let default_stroke = border_stroke(None);
        assert_eq!(default_stroke.width, 1.0);
        assert_eq!(default_stroke.color, theme::border());

        let accent = Color32::from_rgb(80, 160, 240);
        let focused_stroke = border_stroke(Some(accent));
        assert_eq!(focused_stroke.width, 1.0);
        assert_eq!(
            focused_stroke.color,
            accent.gamma_multiply(OUTLINE_STRENGTH)
        );
    }

    /// The colour of the first and of the last pixel column a card clipped to `right` points is
    /// drawn in, at the middle of its height, as [`show`] leaves them at `ppp`.
    fn outline_columns(ppp: f32, right: f32, outline: Color32) -> (Color32, Color32) {
        let ctx = Context::default();
        ctx.set_pixels_per_point(ppp);
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(right + 10.0, 120.0));
        let input = RawInput {
            screen_rect: Some(screen),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let card = Rect::from_min_max(pos2(10.0, 10.0), pos2(right, 110.0));
            let mut child = ui.new_child(UiBuilder::new().max_rect(card));
            child.shrink_clip_rect(card);
            show(&mut child, Some(outline), |ui| {
                ui.allocate_exact_size(ui.available_size(), Sense::hover());
            });
        });
        let scale = output.pixels_per_point;
        let mut textures = std::mem::take(&mut output.textures_delta);
        // Untextured meshes sample egui's first texture, whose first texel is white.
        textures.set.insert(
            TextureId::Managed(0),
            vec![ImageDelta::full(
                ColorImage::filled([1, 1], Color32::WHITE),
                TextureOptions::NEAREST,
            )]
            .into(),
        );
        let size = (
            (screen.width() * scale) as u32,
            (screen.height() * scale) as u32,
        );
        let scene = Scene::new(
            ctx.tessellate(std::mem::take(&mut output.shapes), scale),
            textures,
            scale,
            size,
            Color32::BLACK,
        );
        let image = raster::rasterize(&scene).expect("a card to draw");
        let row = (55.0 * scale) as usize * image.size[0];
        let column = |x: f32| image.pixels[row + (x * scale).round() as usize];
        (column(10.0), column(right - scale.recip()))
    }

    /// An inside stroke is snapped outwards to a physical pixel, so an edge whose card stood a
    /// fraction of a point past its clip was cut away whole: the right side vanished at some
    /// widths while the left, the top and the bottom stayed.
    #[test]
    fn the_outline_shows_on_both_sides_at_every_width() {
        let accent = Color32::from_rgb(80, 160, 240);
        let surface = theme::surface();
        // Each of these puts the frame's own rect a physical pixel past the clip at one scale:
        // 500.49 at 1×, 402.7969 at 1.25×, 400.999 at 1.5×, 400.249 at 2×. The last one keeps
        // its edge anyway — at that scale the core of the 1 px stroke is a whole pixel wide —
        // and the rest of the widths fall on a pixel already.
        let widths = [
            400.249, 400.999, 401.0, 402.7969, 403.5, 412.75, 500.49, 500.5,
        ];
        let mut undrawn = Vec::new();
        let mut uneven = Vec::new();
        for ppp in [1.0, 1.25, 1.5, 2.0] {
            for right in widths {
                let (left, right_edge) = outline_columns(ppp, right, accent);
                if left == surface {
                    undrawn.push(format!("{right} pt at {ppp}x: left {left:?}"));
                } else if right_edge != left {
                    uneven.push(format!(
                        "{right} pt at {ppp}x: {right_edge:?} beside {left:?}"
                    ));
                }
            }
        }
        assert!(
            undrawn.is_empty() && uneven.is_empty(),
            "the outline is missing on the left in {undrawn:#?} and on the right in {uneven:#?}"
        );
    }
}
