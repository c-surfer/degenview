//! Shared drawing helpers for the DegenView mark in the Styled snapshot's title strip: the app
//! icon as a texture, a round picture, and ink chosen against the canvas. The fork deliberately
//! draws no DegenView mark on a chart (see FORK_RULES.md); the chart never calls this module.

use eframe::egui::{
    self, Color32, ColorImage, CornerRadius, Painter, Pos2, Rect, TextureOptions, epaint, pos2,
};
use std::sync::{Arc, OnceLock};

#[cfg(test)]
mod tests;

/// The mark's picture: the application's icon, the beta-marked copy with `beta-badge`.
#[cfg(feature = "beta-badge")]
const APP_ICON: &[u8] = include_bytes!("../../../../assets/brand/app_icon_beta.png");
#[cfg(not(feature = "beta-badge"))]
const APP_ICON: &[u8] = include_bytes!("../../../../assets/brand/app_icon.png");

/// The icon, decoded once.
fn app_icon() -> &'static Arc<ColorImage> {
    static ICON: OnceLock<Arc<ColorImage>> = OnceLock::new();
    ICON.get_or_init(|| {
        let decoded = image::load_from_memory_with_format(APP_ICON, image::ImageFormat::Png)
            .expect("the application icon is a PNG")
            .to_rgba8();
        let size = [decoded.width() as usize, decoded.height() as usize];
        Arc::new(ColorImage::from_rgba_unmultiplied(size, decoded.as_raw()))
    })
}

/// The icon as a texture of `ctx`, uploaded once and kept with it.
pub(in crate::ui) fn icon_texture(ctx: &egui::Context) -> egui::TextureId {
    let key = egui::Id::unique("degenview-app-icon-texture");
    // Not loaded inside `data_mut`: the texture manager is behind the same lock.
    if let Some(texture) = ctx.data(|data| data.get_temp::<egui::TextureHandle>(key)) {
        return texture.id();
    }
    let texture = ctx.load_texture(
        "degenview-app-icon",
        egui::ImageData::Color(Arc::clone(app_icon())),
        TextureOptions::LINEAR,
    );
    let id = texture.id();
    ctx.data_mut(|data| data.insert_temp(key, texture));
    id
}

/// Text that reads on `fill`: near black on a light canvas, near white on a dark one.
pub(in crate::ui) fn ink_on(fill: Color32) -> Color32 {
    let luminance = (0.2126 * f32::from(fill.r())
        + 0.7152 * f32::from(fill.g())
        + 0.0722 * f32::from(fill.b()))
        / 255.0;
    if luminance > 0.55 {
        Color32::from_rgb(0x14, 0x17, 0x1c)
    } else {
        Color32::from_rgb(0xf4, 0xf6, 0xf8)
    }
}

/// A picture in a circle: `image` loaded as a texture of the painter's context.
pub(in crate::ui) fn paint_round_image(
    painter: &Painter,
    rect: Rect,
    name: &str,
    image: &Arc<ColorImage>,
    tint: Color32,
) {
    let texture = painter.ctx().load_texture(
        name,
        egui::ImageData::Color(Arc::clone(image)),
        TextureOptions::LINEAR,
    );
    paint_round_texture(painter, rect, texture.id(), tint);
}

/// The texture `texture` of the painter's context, in a circle.
pub(in crate::ui) fn paint_round_texture(
    painter: &Painter,
    rect: Rect,
    texture: egui::TextureId,
    tint: Color32,
) {
    painter.add(
        epaint::RectShape::filled(rect, CornerRadius::same((rect.width() / 2.0) as u8), tint)
            .with_texture(texture, Rect::from_min_max(Pos2::ZERO, pos2(1.0, 1.0))),
    );
}
