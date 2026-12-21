//! Settings ▸ Appearance: the app theme, picked from small previews of a window in each theme.

use crate::i18n::{Locale, Preference, tr};
use crate::model::tab::title::TabTitleStyle;
use crate::model::timezone::ChartTimezone;
use crate::model::tool_rail::ToolRailStyle;
use crate::model::watchlist::daily_change::DailyChange;
use crate::ui::icons::{self, Icon};
use crate::ui::kit;
use crate::ui::theme::{self, AppTheme};
use eframe::egui::{
    self, Color32, CornerRadius, Pos2, Rect, Sense, Stroke, StrokeKind, Vec2, pos2,
};

const PREVIEW_HEIGHT: f32 = 92.0;
const TAB_PREVIEW_HEIGHT: f32 = 64.0;
const TILE_GAP: f32 = 12.0;
/// The width of each tab-title tile and the largest a theme tile takes; extra room stays empty.
const TILE_WIDTH: f32 = 170.0;
/// The space between a tile's edge and its picture, and between its picture and its name.
const TILE_PADDING: f32 = 10.0;
/// One line of a tile's name: the icon and the round mark are centred on it.
const LABEL_LINE: f32 = 18.0;
/// What the round mark at the right end of a name, and the icon at the left, take of its width.
const MARK_ROOM: f32 = 22.0;
const ICON_ROOM: f32 = 20.0;
/// The narrowest a theme tile may be before the grid wraps; at the Settings window's minimum width
/// the four themes then sit in two rows of two instead of overflowing the page.
const MIN_TILE_WIDTH: f32 = 100.0;

/// The theme tiles. Returns the theme picked this frame.
pub fn body(ui: &mut egui::Ui, current: AppTheme) -> Option<AppTheme> {
    let mut picked = None;
    super::window::section(
        ui,
        tr!("Theme"),
        Some(crate::platform::system_theme_hint()),
        |ui| {
            let grid = theme_grid(ui.available_width(), AppTheme::ALL.len());
            let labels: Vec<TileLabel> = AppTheme::ALL
                .into_iter()
                .map(|theme| {
                    TileLabel::new_with_width(ui, theme.title(), Some(icon(theme)), grid.tile_width)
                })
                .collect();
            let rects = allocate_theme_tiles(ui, PREVIEW_HEIGHT, &labels, grid);
            for (index, theme) in AppTheme::ALL.into_iter().enumerate() {
                if tile(ui, rects[index], theme, &labels[index], theme == current) {
                    picked = Some(theme);
                }
            }
        },
    );
    picked.filter(|theme| *theme != current)
}

/// How chart tabs name themselves. Returns the choice made this frame. TradingView's own
/// setting is a layout name in place of the symbol; the price shown with the symbol is this
/// app's addition. Each choice is a tile with a miniature tab strip showing what it makes of a
/// tab, as the theme tiles above show a window.
pub fn tabs(ui: &mut egui::Ui, current: TabTitleStyle) -> Option<TabTitleStyle> {
    let mut picked = None;
    super::window::section(
        ui,
        tr!("Tabs"),
        Some(tr!(
            "What a chart tab shows. The layout name and the price follow the tab's focused chart."
        )),
        |ui| {
            let styles = [
                TabTitleStyle::Full,
                TabTitleStyle::SymbolOnly,
                TabTitleStyle::LayoutOnly,
            ];
            let labels: Vec<TileLabel> = styles
                .into_iter()
                .map(|style| TileLabel::new(ui, style.label(), None))
                .collect();
            let row = allocate_tile_row(ui, TAB_PREVIEW_HEIGHT, &labels);
            for (index, style) in styles.into_iter().enumerate() {
                let rect = tile_rect(row, index);
                if tab_tile(ui, rect, style, &labels[index], style == current) {
                    picked = Some(style);
                }
            }
            if current != TabTitleStyle::default() {
                ui.add_space(10.0);
                let restore = ui.add(
                    egui::Label::new(
                        egui::RichText::new(tr!("Restore default"))
                            .size(kit::size::SUBHEADLINE + 1.0)
                            .underline()
                            .color(theme::text_secondary()),
                    )
                    .sense(Sense::click()),
                );
                if restore
                    .on_hover_cursor(egui::CursorIcon::PointingHand)
                    .clicked()
                {
                    picked = Some(TabTitleStyle::default());
                }
            }
        },
    );
    picked.filter(|style| *style != current)
}

/// Width of the language pull-down: the longest language name and its chevrons.
const LANGUAGE_PICKER_WIDTH: f32 = 220.0;

/// The language card: "Same as the system" and each language by its own name. Draws nothing
/// while there is only one language to pick. `current` is the saved choice, which the next start
/// uses. Returns the choice made this frame.
pub fn language(ui: &mut egui::Ui, current: Preference) -> Option<Preference> {
    let languages = Locale::selectable();
    if languages.len() < 2 {
        return None;
    }
    ui.add_space(22.0);
    let choices: Vec<Preference> = std::iter::once(Preference::System)
        .chain(languages.into_iter().map(Preference::Fixed))
        .collect();
    let name = |choice: &Preference| match choice {
        Preference::System => tr!("Same as the system").to_owned(),
        Preference::Fixed(locale) => locale.native_name().to_owned(),
    };
    let labels: Vec<String> = choices.iter().map(name).collect();
    let selected = choices
        .iter()
        .position(|choice| *choice == current)
        .unwrap_or(usize::MAX);
    let mut picked = None;
    super::window::section(ui, tr!("Language"), None, |ui| {
        super::card::card_reserving(
            ui,
            Icon::Globe,
            tr!("Interface language"),
            None,
            LANGUAGE_PICKER_WIDTH,
            |ui| {
                // A saved language this build does not offer (a copied database) is still named.
                let hint = name(&current);
                if let Some(index) = kit::menu_picker_hinted(
                    ui,
                    LANGUAGE_PICKER_WIDTH,
                    &labels,
                    selected,
                    true,
                    &hint,
                ) {
                    picked = Some(choices[index]);
                }
            },
        );
    });
    picked.filter(|choice| *choice != current)
}

/// Width of the chart time-zone pull-down: the longest zone label and its chevrons.
const TIMEZONE_PICKER_WIDTH: f32 = 220.0;

/// The chart time-zone card: "Same as system" and fixed UTC offsets. Returns the choice made this
/// frame.
pub fn timezone(ui: &mut egui::Ui, current: ChartTimezone) -> Option<ChartTimezone> {
    ui.add_space(22.0);
    let labels: Vec<String> = ChartTimezone::ALL
        .iter()
        .map(|tz| tz.label().to_owned())
        .collect();
    let selected = ChartTimezone::ALL
        .iter()
        .position(|tz| *tz == current)
        .unwrap_or(0);
    let mut picked = None;
    super::window::section(ui, tr!("Time zone"), None, |ui| {
        super::card::card_reserving(
            ui,
            Icon::Clock,
            tr!("Chart time zone"),
            Some(tr!("Time zone shown on chart scales and tooltips.")),
            TIMEZONE_PICKER_WIDTH,
            |ui| {
                if let Some(index) =
                    kit::menu_picker(ui, TIMEZONE_PICKER_WIDTH, &labels, selected, true)
                {
                    picked = Some(ChartTimezone::ALL[index]);
                }
            },
        );
    });
    picked.filter(|choice| *choice != current)
}

/// Width of the toolbar icon style pull-down.
const TOOL_RAIL_PICKER_WIDTH: f32 = 220.0;

/// The icon style card: "Default" and "Compact". Returns the choice made this frame.
pub fn tool_rail_style(ui: &mut egui::Ui, current: ToolRailStyle) -> Option<ToolRailStyle> {
    ui.add_space(22.0);
    let labels: Vec<String> = ToolRailStyle::ALL
        .iter()
        .map(|style| style.label().to_owned())
        .collect();
    let selected = ToolRailStyle::ALL
        .iter()
        .position(|style| *style == current)
        .unwrap_or(0);
    let mut picked = None;
    super::window::section(ui, tr!("Icon style"), None, |ui| {
        super::card::card_reserving(
            ui,
            Icon::Sliders,
            tr!("Icon style"),
            Some(tr!("Size and spacing of the left drawing toolbar.")),
            TOOL_RAIL_PICKER_WIDTH,
            |ui| {
                if let Some(index) =
                    kit::menu_picker(ui, TOOL_RAIL_PICKER_WIDTH, &labels, selected, true)
                {
                    picked = Some(ToolRailStyle::ALL[index]);
                }
            },
        );
    });
    picked.filter(|choice| *choice != current)
}

/// Room kept for the Daily change picker: its longest choice, "Since the previous close".
const DAILY_CHANGE_RESERVE: f32 = 200.0;

/// The watchlist card: what a crypto or forex market's change is measured from. Returns the choice made
/// this frame.
pub fn daily_change(ui: &mut egui::Ui, current: DailyChange) -> Option<DailyChange> {
    ui.add_space(22.0);
    let labels: Vec<String> = DailyChange::ALL
        .iter()
        .map(|choice| choice.label().to_owned())
        .collect();
    let selected = DailyChange::ALL
        .iter()
        .position(|choice| *choice == current)
        .unwrap_or(0);
    let mut picked = None;
    super::window::section(ui, tr!("Watchlist"), None, |ui| {
        // The picker is as wide as its longest choice, so the hint wraps within what it leaves.
        super::card::card_reserving(
            ui,
            Icon::Percent,
            tr!("Daily change"),
            Some(tr!(
                "What a crypto or forex market's change is measured from. TradingView measures it since the previous daily close: 00:00 UTC for crypto, 17:00 New York for forex."
            )),
            DAILY_CHANGE_RESERVE,
            |ui| {
                if let Some(index) = kit::menu_picker_fitted(ui, 120.0, &labels, selected, true) {
                    picked = Some(DailyChange::ALL[index]);
                }
            },
        );
    });
    picked.filter(|choice| *choice != current)
}

/// The name of the example layout in the miniature tabs. A layout's name is the person's own, not
/// interface text, so it is not translated.
const SAMPLE_LAYOUT: &str = "Default";

/// The words a tab shows in `style`, as they read on a strip: the price is the app's addition.
fn tab_sample(style: TabTitleStyle) -> String {
    match style {
        TabTitleStyle::Full => format!("BTC-USD 73,986 / {SAMPLE_LAYOUT}"),
        TabTitleStyle::SymbolOnly => "BTC-USD".to_owned(),
        TabTitleStyle::LayoutOnly => SAMPLE_LAYOUT.to_owned(),
    }
}

/// One tab title style: a miniature tab strip with the title as it would read, and its name.
fn tab_tile(
    ui: &mut egui::Ui,
    rect: Rect,
    style: TabTitleStyle,
    label: &TileLabel,
    selected: bool,
) -> bool {
    let response = ui
        .interact(
            rect,
            egui::Id::unique(("appearance-tab-title", std::mem::discriminant(&style))),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let response = crate::ui::accessibility::label_as(
        response,
        egui::Role::RadioButton,
        tr!("{style} tab title", style = style.label()),
    );
    let painter = ui.painter();
    paint_tile_frame(painter, rect, selected, response.hovered());

    let preview = tile_preview(rect, TAB_PREVIEW_HEIGHT);
    painter.rect_filled(preview, 8.0, theme::background());
    // The strip, and the open tab in it.
    let strip = Rect::from_min_size(preview.min, Vec2::new(preview.width(), 26.0));
    painter.rect_filled(
        strip,
        CornerRadius {
            nw: 8,
            ne: 8,
            sw: 0,
            se: 0,
        },
        theme::ink(8),
    );
    // The tab holds a dot (10 + 6 either side) and 12 at its right end inside the strip's margins.
    let room = strip.width() - 12.0 - (10.0 + 6.0 + 12.0);
    let text = kit::galley_fitted(
        ui,
        &tab_sample(style),
        9.5,
        kit::MEDIUM,
        theme::text_primary(),
        room,
    );
    let tab = Rect::from_min_size(
        strip.min + Vec2::new(6.0, 4.0),
        Vec2::new(
            (10.0 + 6.0 + text.size().x + 12.0).min(strip.width() - 12.0),
            strip.height() - 8.0,
        ),
    );
    painter.rect_filled(tab, 6.0, theme::ink(16));
    painter.circle_filled(
        pos2(tab.left() + 10.0, tab.center().y),
        4.0,
        Color32::from_rgb(247, 147, 26),
    );
    painter.galley(
        pos2(tab.left() + 20.0, tab.center().y - text.size().y / 2.0),
        text,
        Color32::PLACEHOLDER,
    );
    // The chart under it, as faint strokes.
    for (index, length) in [0.62_f32, 0.4, 0.52].into_iter().enumerate() {
        painter.hline(
            preview.left() + 10.0..=preview.left() + 10.0 + (preview.width() - 20.0) * length,
            strip.bottom() + 12.0 + index as f32 * 8.0,
            Stroke::new(2.0, theme::ink(10)),
        );
    }
    painter.rect_stroke(
        preview,
        8.0,
        Stroke::new(1.0, theme::separator()),
        StrokeKind::Inside,
    );

    paint_tile_label(painter, preview, label, selected);
    response.clicked()
}

/// A tile's plate: lightly filled, with a stronger edge when it is the one chosen.
fn paint_tile_frame(painter: &egui::Painter, rect: Rect, selected: bool, hovered: bool) {
    let fill = if selected {
        theme::selected_tint(false)
    } else if hovered {
        kit::primary(0.07)
    } else {
        kit::primary(0.03)
    };
    painter.rect_filled(rect, 12.0, fill);
    painter.rect_stroke(
        rect,
        12.0,
        if selected {
            theme::selected_stroke()
        } else {
            Stroke::new(1.0, kit::primary(0.12))
        },
        StrokeKind::Inside,
    );
}

/// The name under a tile's picture: its words, wrapped at the room the tile has and never cut (a
/// longer language or the pseudo-locale takes more lines, and the row grows to fit them), and the
/// icon that goes with it, if any.
struct TileLabel {
    name: std::sync::Arc<egui::Galley>,
    icon: Option<Icon>,
}

impl TileLabel {
    fn new(ui: &egui::Ui, text: &str, icon: Option<Icon>) -> Self {
        Self::new_with_width(ui, text, icon, TILE_WIDTH)
    }

    fn new_with_width(ui: &egui::Ui, text: &str, icon: Option<Icon>, tile_width: f32) -> Self {
        let room = tile_width - 2.0 * TILE_PADDING - MARK_ROOM - icon.map_or(0.0, |_| ICON_ROOM);
        Self {
            name: kit::paragraph(
                ui,
                text,
                kit::size::SUBHEADLINE,
                kit::SEMIBOLD,
                theme::text_primary(),
                room,
            ),
            icon,
        }
    }

    fn height(&self) -> f32 {
        self.name.size().y.max(LABEL_LINE)
    }
}

/// A row of three tiles tall enough for the tallest name, which the caller lays them out in with
/// [`tile_rect`].
fn allocate_tile_row(ui: &mut egui::Ui, preview_height: f32, labels: &[TileLabel]) -> Rect {
    let name_height = labels
        .iter()
        .map(TileLabel::height)
        .fold(LABEL_LINE, f32::max);
    let width = TILE_WIDTH * 3.0 + TILE_GAP * 2.0;
    let height = TILE_PADDING + preview_height + TILE_PADDING + name_height + TILE_PADDING;
    ui.allocate_exact_size(Vec2::new(width, height), Sense::hover())
        .0
}

/// The `index`th tile of a row from [`allocate_tile_row`].
fn tile_rect(row: Rect, index: usize) -> Rect {
    Rect::from_min_size(
        pos2(
            row.left() + index as f32 * (TILE_WIDTH + TILE_GAP),
            row.top(),
        ),
        Vec2::new(TILE_WIDTH, row.height()),
    )
}

/// The columns and tile width of the theme grid that fits `width`: as many columns as keep a
/// tile at least [`MIN_TILE_WIDTH`] wide, preferring an even split of the themes (one row of
/// four when the page is wide enough, two rows of two at the smallest window).
fn theme_grid(width: f32, count: usize) -> ThemeGrid {
    let count = count.max(1);
    let max_columns = count.min(4);
    let mut candidates: Vec<usize> = (1..=max_columns)
        .filter(|columns| count.is_multiple_of(*columns))
        .collect();
    if !candidates.contains(&max_columns) {
        candidates.push(max_columns);
    }
    candidates.sort_unstable_by(|a, b| b.cmp(a));
    let tile_width = |columns: usize| {
        ((width - TILE_GAP * (columns.saturating_sub(1)) as f32) / columns as f32).max(1.0)
    };
    let columns = candidates
        .into_iter()
        .find(|&columns| columns == 1 || tile_width(columns) >= MIN_TILE_WIDTH)
        .unwrap_or(1);
    ThemeGrid {
        columns,
        tile_width: tile_width(columns).min(TILE_WIDTH),
    }
}

struct ThemeGrid {
    columns: usize,
    tile_width: f32,
}

/// One rect per theme tile, in rows of `grid.columns`, tall enough for the tallest label.
fn allocate_theme_tiles(
    ui: &mut egui::Ui,
    preview_height: f32,
    labels: &[TileLabel],
    grid: ThemeGrid,
) -> Vec<Rect> {
    let name_height = labels
        .iter()
        .map(TileLabel::height)
        .fold(LABEL_LINE, f32::max);
    let tile_height = TILE_PADDING + preview_height + TILE_PADDING + name_height + TILE_PADDING;
    let rows = labels.len().div_ceil(grid.columns);
    let width =
        grid.tile_width * grid.columns as f32 + TILE_GAP * grid.columns.saturating_sub(1) as f32;
    let height = tile_height * rows as f32 + TILE_GAP * rows.saturating_sub(1) as f32;
    let area = ui
        .allocate_exact_size(Vec2::new(width, height), Sense::hover())
        .0;
    (0..labels.len())
        .map(|index| {
            let row = index / grid.columns;
            let column = index % grid.columns;
            Rect::from_min_size(
                pos2(
                    area.left() + column as f32 * (grid.tile_width + TILE_GAP),
                    area.top() + row as f32 * (tile_height + TILE_GAP),
                ),
                Vec2::new(grid.tile_width, tile_height),
            )
        })
        .collect()
}

/// The picture inside a tile, `height` tall.
fn tile_preview(tile: Rect, height: f32) -> Rect {
    Rect::from_min_size(
        tile.min + Vec2::splat(TILE_PADDING),
        Vec2::new(tile.width() - 2.0 * TILE_PADDING, height),
    )
}

/// The name under a tile's picture, with its icon at the left and, at the right end of its first
/// line, the round mark that says which tile is chosen.
fn paint_tile_label(painter: &egui::Painter, preview: Rect, label: &TileLabel, selected: bool) {
    let middle = preview.bottom() + TILE_PADDING + LABEL_LINE / 2.0;
    let mut left = preview.left() + 2.0;
    if let Some(icon) = label.icon {
        let tint = if selected {
            theme::text_primary()
        } else {
            theme::text_secondary()
        };
        icons::paint(
            painter,
            Rect::from_center_size(pos2(preview.left() + 7.0, middle), Vec2::splat(13.0)),
            icon,
            tint,
        );
        left = preview.left() + ICON_ROOM;
    }
    let line = label.name.size().y / label.name.rows.len().max(1) as f32;
    painter.galley(
        pos2(left, middle - line / 2.0),
        label.name.clone(),
        Color32::PLACEHOLDER,
    );
    let mark = Rect::from_center_size(pos2(preview.right() - 7.0, middle), Vec2::splat(14.0));
    if selected {
        icons::paint(painter, mark, Icon::CheckCircleFill, theme::text_primary());
    } else {
        icons::paint(
            painter,
            mark,
            Icon::Circle,
            theme::text_secondary().gamma_multiply(0.6),
        );
    }
}

fn icon(theme: AppTheme) -> Icon {
    match theme {
        AppTheme::System => Icon::CircleLeftHalfFill,
        AppTheme::Light => Icon::SunMaxFill,
        AppTheme::Dark | AppTheme::DarkOld => Icon::MoonFill,
    }
}

/// One theme as a miniature window in that theme (System shows both halves), with its name.
fn tile(ui: &mut egui::Ui, rect: Rect, theme: AppTheme, label: &TileLabel, selected: bool) -> bool {
    let response = ui
        .interact(
            rect,
            egui::Id::unique(("appearance-theme", std::mem::discriminant(&theme))),
            Sense::click(),
        )
        .on_hover_cursor(egui::CursorIcon::PointingHand);
    let response = crate::ui::accessibility::label_as(
        response,
        egui::Role::RadioButton,
        tr!("{theme} theme", theme = theme.title()),
    );
    let painter = ui.painter();
    paint_tile_frame(painter, rect, selected, response.hovered());

    let preview = tile_preview(rect, PREVIEW_HEIGHT);
    match theme {
        AppTheme::Light => mini_window(painter, preview, MiniTone::Light, CornerRadius::same(8)),
        AppTheme::Dark => mini_window(painter, preview, MiniTone::Dark, CornerRadius::same(8)),
        AppTheme::DarkOld => {
            mini_window(painter, preview, MiniTone::OldDark, CornerRadius::same(8))
        }
        AppTheme::System => {
            let (left, right) = preview.split_left_right_at_fraction(0.5);
            mini_window(painter, left, MiniTone::Light, corners(8, true, false));
            mini_window(painter, right, MiniTone::Dark, corners(8, false, true));
        }
    }
    painter.rect_stroke(
        preview,
        8.0,
        Stroke::new(1.0, theme::separator()),
        StrokeKind::Inside,
    );

    paint_tile_label(painter, preview, label, selected);
    response.clicked()
}

fn corners(radius: u8, left: bool, right: bool) -> CornerRadius {
    let left = if left { radius } else { 0 };
    let right = if right { radius } else { 0 };
    CornerRadius {
        nw: left,
        sw: left,
        ne: right,
        se: right,
    }
}

/// Which fixed colours a miniature window uses in the theme tiles.
#[derive(Clone, Copy)]
enum MiniTone {
    Light,
    Dark,
    OldDark,
}

/// A stylised window in fixed light or dark colours: title bar with traffic lights, a rising
/// line chart on a card and two cards under it. `OldDark` shows the old dark palette's surfaces.
fn mini_window(painter: &egui::Painter, rect: Rect, tone: MiniTone, radius: CornerRadius) {
    let gray = |white: f32| {
        let v = (white * 255.0).round() as u8;
        Color32::from_rgb(v, v, v)
    };
    let (background, bar, card) = match tone {
        MiniTone::Light => (gray(0.96), gray(0.88), Color32::WHITE),
        MiniTone::Dark => (gray(0.13), gray(0.2), gray(0.2)),
        MiniTone::OldDark => (
            Color32::from_rgb(18, 22, 25),
            Color32::from_rgb(24, 29, 32),
            Color32::from_rgb(20, 26, 28),
        ),
    };

    painter.rect_filled(rect, radius, background);
    painter.rect_filled(
        Rect::from_min_size(rect.min, Vec2::new(rect.width(), 14.0)),
        CornerRadius {
            nw: radius.nw,
            ne: radius.ne,
            sw: 0,
            se: 0,
        },
        bar,
    );
    for (index, color) in [
        Color32::from_rgb(255, 95, 87),
        Color32::from_rgb(254, 188, 46),
        Color32::from_rgb(40, 200, 64),
    ]
    .into_iter()
    .enumerate()
    {
        painter.circle_filled(
            pos2(
                rect.left() + 6.0 + 2.5 + index as f32 * 8.0,
                rect.top() + 7.0,
            ),
            2.5,
            color.gamma_multiply(0.85),
        );
    }

    let width = rect.width() - 16.0;
    let chart = Rect::from_min_size(rect.min + Vec2::new(8.0, 22.0), Vec2::new(width, 34.0));
    painter.rect_filled(chart, 4.0, card);
    let at = |x: f32, y: f32| Pos2::new(chart.left() + x, chart.top() + y);
    painter.add(egui::Shape::line(
        vec![
            at(4.0, 28.0),
            at(width * 0.3, 20.0),
            at(width * 0.5, 24.0),
            at(width * 0.75, 10.0),
            at(width - 4.0, 14.0),
        ],
        Stroke::new(1.5, Color32::from_rgb(52, 199, 89)),
    ));

    let half = (width - 4.0) / 2.0;
    for index in 0..2 {
        painter.rect_filled(
            Rect::from_min_size(
                rect.min + Vec2::new(8.0 + index as f32 * (half + 4.0), 62.0),
                Vec2::new(half, 22.0),
            ),
            3.0,
            card,
        );
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::render_tests::Clicker;
    use crate::ui::settings::window::{
        INSET, MIN_SIZE, SIDEBAR_WIDTH, SettingsSection, WINDOW_SIZE, page_shell,
    };

    fn page_size() -> Vec2 {
        MIN_SIZE - Vec2::new(SIDEBAR_WIDTH, 0.0)
    }

    /// The content width `page_shell` gives the page inside a window `window_width` wide.
    fn page_content_width(window_width: f32) -> f32 {
        window_width - SIDEBAR_WIDTH - INSET * 2.0 - 8.0
    }

    #[test]
    fn the_theme_tiles_fit_the_smallest_page() {
        let narrow_width = page_content_width(MIN_SIZE.x);
        assert_eq!(narrow_width, 240.0);
        let narrow = theme_grid(narrow_width, AppTheme::ALL.len());
        assert_eq!(narrow.columns, 2, "two rows of two at the smallest page");
        let used = narrow.tile_width * 2.0 + TILE_GAP;
        assert!(used <= narrow_width + 0.01, "{used}");
        assert!(narrow.tile_width >= MIN_TILE_WIDTH);

        let wide_width = page_content_width(WINDOW_SIZE.x);
        let wide = theme_grid(wide_width, AppTheme::ALL.len());
        assert_eq!(wide.columns, 4, "all four themes in one row when they fit");
        let used = wide.tile_width * 4.0 + 3.0 * TILE_GAP;
        assert!(used <= wide_width + 0.01, "{used}");
        assert!(wide.tile_width <= TILE_WIDTH);
    }

    #[test]
    fn the_four_theme_tiles_are_drawn_clickable_and_switch_the_theme_in_the_smallest_window() {
        let _restore = theme::RestoreDefaultTheme;
        let mut clicker = Clicker::new(page_size());
        theme::apply(&clicker.context(), AppTheme::Dark);
        let mut draw = |ui: &mut egui::Ui| {
            let mut page = ui.new_child(egui::UiBuilder::new().max_rect(ui.max_rect()));
            page_shell(
                &mut page,
                SettingsSection::Appearance,
                "Choose how DegenView looks.",
                |ui| {
                    if let Some(picked) = body(ui, theme::choice()) {
                        theme::apply(ui.ctx(), picked);
                    }
                    ui.add_space(22.0);
                    tabs(ui, TabTitleStyle::Full);
                },
            );
        };
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut draw);
        }
        for app_theme in AppTheme::ALL {
            let label = tr!("{theme} theme", theme = app_theme.title());
            let center = clicker.center_of(&label);
            assert!(
                center.x >= 0.0
                    && center.x <= page_size().x
                    && center.y >= 0.0
                    && center.y <= page_size().y,
                "{app_theme:?}: {center:?} is outside {:?}",
                page_size()
            );
        }
        // Starting on Dark, every other choice is clickable and switches the app palette, and
        // returning to Dark works too.
        for target in [
            AppTheme::DarkOld,
            AppTheme::Light,
            AppTheme::System,
            AppTheme::Dark,
        ] {
            let label = tr!("{theme} theme", theme = target.title());
            clicker.click(&label, &mut draw);
            assert_eq!(theme::choice(), target);
        }
    }
}
