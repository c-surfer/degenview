//! The buttons of a card's header in the grid, the same on a market chart and on a portfolio card:
//! the star and the cross together in the top right corner, as the fork's compact pair (18 px).

use super::{ChartCardAction, WatchlistMembership};
use crate::i18n::tr;
use crate::ui::icons::{self, Icon};
use crate::ui::theme;
use eframe::egui::{self, Color32, Vec2};

/// The centre of a header's first row, from the header's top. A market chart's drag handle, its
/// name and these buttons all stand on it.
pub(in crate::ui) const TITLE_LINE: f32 = 13.0;
/// The side of each button: the compact size the fork's headers use.
pub(in crate::ui) const SIZE: f32 = 18.0;
/// Between the star and the cross.
const BTN_GAP: f32 = 2.0;
/// Between the group and what stands left of it.
const AFTER: f32 = 4.0;
/// Right of the cross, and above it: the same, so the corner reads even.
const INSET: f32 = TITLE_LINE - SIZE / 2.0;

/// How far the pair reaches into a header from its right edge, the gap after it included.
pub(in crate::ui) fn buttons_reach(closable: bool) -> f32 {
    buttons_width(closable) + INSET + AFTER
}

/// The width of the buttons themselves, without their right inset.
fn buttons_width(closable: bool) -> f32 {
    SIZE + if closable { BTN_GAP + SIZE } else { 0.0 }
}

/// Draws the star and, on a card that can be removed, the cross into a header's right-to-left end.
/// Returns whether the cross was clicked. `ink` is the colour the title reads in on the chart
/// background, so a starred card on a light chart in a dark app stays readable. `controls` receives
/// the buttons' rects for the chart's pointer-over-control check.
pub(in crate::ui) struct HeaderButtons<'a> {
    pub is_favorite: bool,
    pub ink: Color32,
    pub tip: &'a str,
    pub closable: bool,
    pub watchlists: &'a [WatchlistMembership],
    pub action: &'a mut ChartCardAction,
    pub controls: Option<&'a mut Vec<egui::Rect>>,
}

pub(in crate::ui) fn buttons(ui: &mut egui::Ui, buttons: HeaderButtons<'_>) -> bool {
    let HeaderButtons {
        is_favorite,
        ink,
        tip,
        closable,
        watchlists,
        action,
        controls,
    } = buttons;
    ui.spacing_mut().item_spacing.x = AFTER;
    let width = buttons_width(closable) + INSET;
    let mut rects = Vec::new();
    let removed = ui
        .allocate_ui_with_layout(
            Vec2::new(width, ui.available_height()),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.add_space(INSET);
                ui.allocate_ui_with_layout(
                    Vec2::new(width, SIZE),
                    egui::Layout::right_to_left(egui::Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(INSET);
                        let mut removed = false;
                        if closable {
                            let cross = cross_button(ui);
                            rects.push(cross.rect);
                            removed = cross.clicked();
                        }
                        ui.add_space(BTN_GAP);
                        let star_response = star(ui, is_favorite, ink, tip, watchlists, action);
                        rects.push(star_response.rect);
                        removed
                    },
                )
                .inner
            },
        )
        .inner;
    if let Some(controls) = controls {
        controls.extend(rects);
    }
    removed
}

/// Draws only the cross of a card that can be removed, into a header's right-to-left end (the
/// preview has no star). Returns it, when the card has one.
pub(in crate::ui) fn corner(
    ui: &mut egui::Ui,
    closable: bool,
    controls: Option<&mut Vec<egui::Rect>>,
) -> Option<egui::Response> {
    if !closable {
        return None;
    }
    ui.spacing_mut().item_spacing.x = AFTER;
    let width = buttons_width(true) + INSET;
    let cross = ui
        .allocate_ui_with_layout(
            Vec2::new(width, ui.available_height()),
            egui::Layout::top_down(egui::Align::Min),
            |ui| {
                ui.add_space(INSET);
                ui.allocate_ui_with_layout(
                    Vec2::new(width, SIZE),
                    egui::Layout::right_to_left(egui::Align::Min),
                    |ui| {
                        ui.spacing_mut().item_spacing.x = 0.0;
                        ui.add_space(INSET);
                        cross_button(ui)
                    },
                )
                .inner
            },
        )
        .inner;
    if let Some(controls) = controls {
        controls.push(cross.rect);
    }
    Some(cross)
}

fn cross_button(ui: &mut egui::Ui) -> egui::Response {
    icons::button(
        ui,
        Icon::Xmark,
        SIZE,
        theme::text_secondary(),
        tr!("Remove Chart"),
    )
    // A header is drawn over the plot, whose crosshair cursor would show here.
    .on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// The star beside a card's title: a click adds the card to the watchlist or takes it off, as `tip`
/// says, and a right-click picks the lists.
fn star(
    ui: &mut egui::Ui,
    is_favorite: bool,
    ink: Color32,
    tip: &str,
    watchlists: &[WatchlistMembership],
    action: &mut ChartCardAction,
) -> egui::Response {
    let (icon, color) = if is_favorite {
        (Icon::StarFill, ink)
    } else {
        (Icon::Star, theme::text_secondary())
    };
    let star =
        icons::button(ui, icon, SIZE, color, tip).on_hover_cursor(egui::CursorIcon::PointingHand);
    star.context_menu(|ui| {
        ui.label(egui::RichText::new(tr!("Add to Watchlist")).small().weak());
        for list in watchlists {
            let mut included = list.contains_market;
            if ui.checkbox(&mut included, &list.name).changed() {
                action.watchlist_change = Some((list.id, included));
                ui.close();
            }
        }
    });
    if star.clicked() {
        action.toggle_favorite = true;
    }
    star
}
