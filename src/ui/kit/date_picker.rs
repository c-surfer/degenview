//! A date-and-time field with a calendar pop-over, in the macOS compact `DatePicker` style:
//! a field showing the moment, and a month grid with a time stepper under it.
//!
//! The moment is held as the editor's `YYYY-MM-DD HH:MM` text in the zone the caller names (the
//! portfolio editor's local time, a drawing's UTC), so a field nobody touched keeps whatever
//! exact instant it opened with. The calendar arithmetic is pure and
//! tested; only `show` paints.

use crate::i18n::tr;
use crate::model::portfolio::editor::{date_text, parse_date_text};
use crate::ui::accessibility;
use crate::ui::icons::{self, Icon};
use crate::ui::kit::{self, MEDIUM, REGULAR, SEMIBOLD, time_text::date_time_text};
use crate::ui::theme;
use degenview_market_core::calendar::{civil_from_days, days_from_civil};
use eframe::egui::{
    self, Color32, CursorIcon, Galley, Id, PopupCloseBehavior, Pos2, Rect, Sense, Stroke,
    StrokeKind, Ui, Vec2, pos2, vec2,
};
use std::sync::Arc;

const CELL: Vec2 = Vec2::new(34.0, 28.0);
const POPOVER_WIDTH: f32 = 7.0 * CELL.x;
/// The time row: each stepper's width and the colon's space, where the hour stepper sits when the
/// words around it leave room, and the least space between a word and a stepper.
const STEPPER_WIDTH: f32 = 62.0;
const COLON_WIDTH: f32 = 14.0;
const STEPPER_LEFT: f32 = 69.0;
const TIME_GAP: f32 = 8.0;
/// A stepper's space before its digits and the space its arrows take after them.
const STEPPER_LEAD: f32 = 11.0;
const STEPPER_ARROWS: f32 = 22.0;
/// The narrowest a stepper gets: any narrower and the two digits break onto two lines.
const STEPPER_MIN: f32 = STEPPER_LEAD + 19.0 + STEPPER_ARROWS;

// MARK: Calendar arithmetic

/// A calendar day.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Day {
    pub year: i64,
    pub month: i64,
    pub day: i64,
}

/// Local calendar fields of an instant, `utc_offset_secs` east of UTC.
#[cfg(test)]
pub fn fields(epoch_ms: i64, utc_offset_secs: i64) -> (Day, i64, i64) {
    let local = epoch_ms.div_euclid(1_000) + utc_offset_secs;
    let (year, month, day) = civil_from_days(local.div_euclid(86_400));
    let rest = local.rem_euclid(86_400);
    (Day { year, month, day }, rest / 3_600, rest % 3_600 / 60)
}

/// The instant of a local day and clock time (seconds zero).
#[cfg(test)]
pub fn instant(day: Day, hour: i64, minute: i64, utc_offset_secs: i64) -> i64 {
    (days_from_civil(day.year, day.month, day.day) * 86_400 + hour * 3_600 + minute * 60
        - utc_offset_secs)
        * 1_000
}

/// The month's six weeks, Monday first: each day with whether it belongs to the month.
/// Days of the neighbouring months fill the first and last rows.
pub fn month_grid(year: i64, month: i64) -> [[(Day, bool); 7]; 6] {
    let first = days_from_civil(year, month, 1);
    // 1970-01-01 was a Thursday: Monday-first column 3.
    let leading = (first + 3).rem_euclid(7);
    let mut grid = [[(
        Day {
            year,
            month,
            day: 1,
        },
        false,
    ); 7]; 6];
    for (slot, cell) in grid.iter_mut().flatten().enumerate() {
        let (y, m, d) = civil_from_days(first - leading + slot as i64);
        *cell = (
            Day {
                year: y,
                month: m,
                day: d,
            },
            y == year && m == month,
        );
    }
    grid
}

/// The month `delta` months from `(year, month)`.
pub fn shift_month(year: i64, month: i64, delta: i64) -> (i64, i64) {
    let index = year * 12 + month - 1 + delta;
    (index.div_euclid(12), index.rem_euclid(12) + 1)
}

/// `value` moved by `delta` within `0..modulus`, wrapping.
pub fn step(value: i64, delta: i64, modulus: i64) -> i64 {
    (value + delta).rem_euclid(modulus)
}

// MARK: Field

/// How tall the closed field is.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Look {
    /// The roomy 41 pt field of a form.
    Roomy,
    /// 24 pt with the corner and border of the settings sheets' text fields and menu pickers.
    Compact,
}

/// The time zone a picker reads and writes its text in.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum DateZone {
    /// A fixed offset, seconds east of UTC.
    Fixed(i64),
    /// The active chart time zone (`model::timezone::effective_offset_secs`), with daylight
    /// saving resolved for the instant meant.
    Chart,
}

/// Resolves a wall-clock time written as epoch milliseconds in the chart zone, with DST:
/// an ambiguous time (the autumn fold) takes its earlier occurrence; a time that does not exist
/// (the spring gap) is pushed forward by the offset jump, so it lands on a real local time.
fn resolve_local_ms(local_ms: i64) -> i64 {
    let offset_ms = |at: i64| crate::model::timezone::effective_offset_secs(at) * 1_000;
    let first_offset = offset_ms(local_ms);
    let first = local_ms - first_offset;
    let second_offset = offset_ms(first);
    let candidate = local_ms - second_offset;
    if candidate + offset_ms(candidate) == local_ms {
        candidate
    } else {
        candidate + (second_offset - first_offset)
    }
}

impl DateZone {
    /// Seconds east of UTC at `epoch_ms`.
    pub fn offset_at(self, epoch_ms: i64) -> i64 {
        match self {
            Self::Fixed(offset) => offset,
            Self::Chart => crate::model::timezone::effective_offset_secs(epoch_ms),
        }
    }

    /// Reads `YYYY-MM-DD HH:MM[:SS]` in this zone. The chart zone resolves DST in two passes (the
    /// offset at the wall-clock estimate first, then the offset at the instant it gives) and
    /// normalises gaps forward and folds to the earlier instant.
    pub fn parse(self, text: &str) -> Option<i64> {
        match self {
            Self::Fixed(offset) => parse_date_text(text, offset),
            Self::Chart => {
                let local_ms = parse_date_text(text, 0)?;
                Some(resolve_local_ms(local_ms))
            }
        }
    }

    /// `epoch_ms` as `YYYY-MM-DD HH:MM`, with `:SS` when the seconds are not zero.
    pub fn format(self, epoch_ms: i64) -> String {
        let (day, hour, minute, second) = self.fields_seconds(epoch_ms);
        if second != 0 {
            format!("{} {hour:02}:{minute:02}:{second:02}", day_text(day))
        } else {
            date_text(epoch_ms, self.offset_at(epoch_ms))
        }
    }

    /// Local calendar fields of `epoch_ms` in this zone.
    pub fn fields(self, epoch_ms: i64) -> (Day, i64, i64) {
        let (day, hour, minute, _) = self.fields_seconds(epoch_ms);
        (day, hour, minute)
    }

    /// Local calendar fields including seconds.
    pub fn fields_seconds(self, epoch_ms: i64) -> (Day, i64, i64, i64) {
        let local = epoch_ms.div_euclid(1_000) + self.offset_at(epoch_ms);
        let (year, month, day) = civil_from_days(local.div_euclid(86_400));
        let rest = local.rem_euclid(86_400);
        (
            Day { year, month, day },
            rest / 3_600,
            rest % 3_600 / 60,
            rest % 60,
        )
    }

    /// The instant of a local day and clock time (seconds zero) in this zone.
    pub fn instant(self, day: Day, hour: i64, minute: i64) -> i64 {
        self.instant_hms(day, hour, minute, 0)
    }

    /// The instant of a local day and clock time with seconds in this zone.
    pub fn instant_hms(self, day: Day, hour: i64, minute: i64, second: i64) -> i64 {
        match self {
            Self::Fixed(offset) => insertion_instant(day, hour, minute, second, offset),
            Self::Chart => {
                let local_ms = (days_from_civil(day.year, day.month, day.day) * 86_400
                    + hour * 3_600
                    + minute * 60
                    + second)
                    * 1_000;
                resolve_local_ms(local_ms)
            }
        }
    }
}

fn insertion_instant(day: Day, hour: i64, minute: i64, second: i64, offset: i64) -> i64 {
    (days_from_civil(day.year, day.month, day.day) * 86_400 + hour * 3_600 + minute * 60 + second
        - offset)
        * 1_000
}

/// Reads a bare `YYYY-MM-DD` date, with no time or trailing text.
pub fn parse_day_text(text: &str) -> Option<Day> {
    let text = text.trim();
    let bytes = text.as_bytes();
    let shaped = bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(index, byte)| matches!(index, 4 | 7) || byte.is_ascii_digit());
    if !shaped {
        return None;
    }
    let local_ms = parse_date_text(text, 0)?;
    let (year, month, day) = civil_from_days(local_ms.div_euclid(1_000).div_euclid(86_400));
    Some(Day { year, month, day })
}

/// `day` as `YYYY-MM-DD`.
pub fn day_text(day: Day) -> String {
    format!("{:04}-{:02}-{:02}", day.year, day.month, day.day)
}

fn popup_id(id: Id) -> Id {
    id.with("popup")
}

/// The calendar's open flag. It lives in egui's temporary data, not in the popup memory egui
/// saves with the app: a calendar left open when the app or its sheet went away must never be
/// open again when the field next appears.
fn open_key(id: Id) -> Id {
    id.with("calendar-open")
}

/// Whether the picker `id` has its calendar open.
pub fn is_open(ctx: &egui::Context, id: Id) -> bool {
    ctx.data(|data| data.get_temp::<bool>(open_key(id)))
        .unwrap_or(false)
}

/// Closes the picker's calendar.
pub fn close(ctx: &egui::Context, id: Id) {
    ctx.data_mut(|data| data.insert_temp(open_key(id), false));
}

/// Formats `epoch_ms` with its seconds in the chart zone, as the date picker shows an edited
/// text that has seconds.
fn date_time_seconds_text(epoch_ms: i64, utc_offset_secs: i64) -> String {
    let date = crate::ui::kit::time_text::date_text(epoch_ms + utc_offset_secs * 1_000);
    let seconds = (epoch_ms.div_euclid(1_000) + utc_offset_secs).rem_euclid(86_400);
    format!(
        "{date} {:02}:{:02}:{:02}",
        seconds / 3_600,
        seconds % 3_600 / 60,
        seconds % 60
    )
}

/// Whether `YYYY-MM-DD HH:MM:SS` carries seconds.
fn text_has_seconds(text: &str) -> bool {
    text.split_whitespace()
        .nth(1)
        .is_some_and(|time| time.matches(':').count() >= 2)
}

/// A closed picker field that edits its text when clicked: Enter or leaving the field commits a
/// valid value, Esc puts the old one back. The calendar icon on the right is returned as its own
/// clickable response. Returns `(calendar_icon, edited)`.
#[allow(clippy::too_many_arguments)]
fn editable_field(
    ui: &mut Ui,
    id: Id,
    text: &mut String,
    display_label: &str,
    accessible: String,
    hint: &str,
    width: f32,
    look: Look,
    error: bool,
    open: bool,
    valid: impl Fn(&str) -> bool,
) -> (egui::Response, bool) {
    let compact = look == Look::Compact;
    let height = if compact { 24.0 } else { 41.0 };
    let (radius, text_size, icon_size, inset) = if compact {
        (6.0, 12.0, 12.0, 8.0)
    } else {
        (8.0, kit::size::BODY, 14.0, 10.0)
    };
    let edit_id = id.with("edit");
    let buffer_key = id.with("buffer");
    let select_key = id.with("select-all");
    let focused = ui.memory(|memory| memory.has_focus(edit_id));
    let buffer_now = ui.data(|data| data.get_temp::<String>(buffer_key));
    // egui takes the focus off a field on the very press of Esc (and on Tab) before it is drawn,
    // so a buffer left from the previous frame is editing too: that frame must still see
    // `lost_focus` and spend Esc or commit the blur.
    let editing = focused || buffer_now.is_some();
    let valid_now = if let Some(buffer) = buffer_now.as_deref() {
        valid(buffer)
    } else {
        valid(text)
    };
    let (rect, _) = ui.allocate_exact_size(vec2(width, height), Sense::hover());
    let icon_rect = Rect::from_center_size(
        pos2(rect.right() - inset - icon_size / 2.0, rect.center().y),
        Vec2::splat(icon_size + 8.0),
    );
    let text_rect = Rect::from_min_max(rect.min, pos2(icon_rect.left() - 2.0, rect.max.y));
    let (stroke_width, stroke_color) = if error || !valid_now {
        (1.5, theme::down())
    } else if open {
        (1.5, theme::text_secondary())
    } else if compact {
        (1.0, kit::field_frame(false).stroke.color)
    } else {
        (1.0, theme::separator().gamma_multiply(0.6))
    };
    let fill = if compact {
        kit::field_frame(false).fill
    } else if ui.rect_contains_pointer(rect) {
        theme::quaternary(0.75)
    } else {
        theme::quaternary(0.5)
    };
    ui.painter().rect_filled(rect, radius, fill);
    ui.painter().rect_stroke(
        rect,
        radius,
        Stroke::new(stroke_width, stroke_color),
        StrokeKind::Inside,
    );
    let mut edited = false;
    if editing {
        let mut buffer = buffer_now.unwrap_or_else(|| text.clone());
        let field_width = (text_rect.width() - inset).max(0.0);
        let response = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .max_rect(text_rect.shrink2(vec2(inset, 0.0)))
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    kit::plain_field(
                        ui,
                        edit_id,
                        &mut buffer,
                        hint,
                        text_size,
                        REGULAR,
                        field_width,
                    )
                },
            )
            .inner;
        let flagged = ui
            .data(|data| data.get_temp::<bool>(select_key))
            .unwrap_or(false);
        if flagged {
            ui.data_mut(|data| data.remove::<bool>(select_key));
        }
        let select_all = response.gained_focus() || flagged;
        if select_all {
            let mut edit = egui::TextEdit::load_state(ui.ctx(), edit_id).unwrap_or_default();
            edit.cursor
                .set_char_range(Some(egui::text::CCursorRange::two(
                    egui::text::CCursor::new(0),
                    egui::text::CCursor::new(buffer.chars().count()),
                )));
            edit.store(ui.ctx(), edit_id);
        }
        let entered = response.has_focus()
            && ui.input_mut(|input| input.consume_key(egui::Modifiers::NONE, egui::Key::Enter));
        if entered {
            if valid(&buffer) {
                let next = buffer.trim().to_owned();
                if *text != next {
                    *text = next;
                    edited = true;
                }
            }
            response.surrender_focus();
        }
        let cancelled = crate::ui::kit::focus::left_by_escape(&response);
        if !entered && !cancelled && response.lost_focus() && valid(&buffer) {
            let next = buffer.trim().to_owned();
            if *text != next {
                *text = next;
                edited = true;
            }
        }
        if response.has_focus() {
            ui.data_mut(|data| data.insert_temp(buffer_key, buffer));
        } else {
            ui.data_mut(|data| data.remove::<String>(buffer_key));
        }
    } else {
        ui.data_mut(|data| data.remove::<String>(buffer_key));
        let galley = kit::galley(
            ui,
            display_label,
            text_size,
            REGULAR,
            theme::text_primary(),
            (text_rect.width() - inset).max(0.0),
        );
        ui.painter().galley(
            pos2(rect.left() + inset, rect.center().y - galley.size().y / 2.0),
            galley,
            Color32::PLACEHOLDER,
        );
        let text_response = ui
            .interact(text_rect, id.with("text"), Sense::click())
            .on_hover_cursor(CursorIcon::Text);
        if text_response.clicked() {
            ui.data_mut(|data| {
                data.insert_temp(buffer_key, text.clone());
                data.insert_temp(select_key, true);
            });
            ui.memory_mut(|memory| memory.request_focus(edit_id));
        }
    }
    let icon_response = ui
        .interact(icon_rect, id.with("calendar"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    if icon_response.hovered() {
        ui.painter()
            .rect_filled(icon_rect.shrink(2.0), 5.0, theme::ink(14));
    }
    icons::paint(
        ui.painter(),
        Rect::from_center_size(
            pos2(rect.right() - inset - icon_size / 2.0, rect.center().y),
            Vec2::splat(icon_size),
        ),
        Icon::Calendar,
        theme::text_secondary(),
    );
    let icon_response = accessibility::label(icon_response, accessible);
    (icon_response, edited)
}

/// The field and its pop-over. `text` is `YYYY-MM-DD HH:MM` in the zone `utc_offset_secs`; returns whether the
/// picker changed it. `error` outlines the field in red.
pub fn show(
    ui: &mut Ui,
    id: Id,
    text: &mut String,
    utc_offset_secs: i64,
    width: f32,
    look: Look,
    error: bool,
) -> bool {
    show_zoned(
        ui,
        id,
        text,
        DateZone::Fixed(utc_offset_secs),
        width,
        look,
        error,
    )
}

/// [`show`] in `zone`; the chart's own time zone with DST for [`DateZone::Chart`].
pub fn show_zoned(
    ui: &mut Ui,
    id: Id,
    text: &mut String,
    zone: DateZone,
    width: f32,
    look: Look,
    error: bool,
) -> bool {
    show_zoned_with_time(ui, id, text, zone, width, look, error, true)
}

/// [`show_zoned`], with the time of day either editable and shown in the popover (`with_time`) or
/// ignored on a daily-or-higher timeframe: a date-only field and a calendar without time steppers.
#[allow(clippy::too_many_arguments)]
pub fn show_zoned_with_time(
    ui: &mut Ui,
    id: Id,
    text: &mut String,
    zone: DateZone,
    width: f32,
    look: Look,
    error: bool,
    with_time: bool,
) -> bool {
    let parsed = zone.parse(text);
    let open = is_open(ui.ctx(), id);
    let label = match parsed {
        Some(ms) => {
            let offset = zone.offset_at(ms);
            if with_time {
                if text_has_seconds(text) {
                    date_time_seconds_text(ms, offset)
                } else {
                    date_time_text(ms, offset)
                }
            } else {
                crate::ui::kit::time_text::date_text(ms + offset * 1_000)
            }
        }
        None => text.clone(),
    };
    let accessible = if with_time {
        tr!("Date and time, {label}", label = label)
    } else {
        tr!("Date, {date}", date = label)
    };
    let hint = if with_time {
        "YYYY-MM-DD HH:MM"
    } else {
        "YYYY-MM-DD"
    };
    let validator = zone;
    let (icon, edited) = editable_field(
        ui,
        id,
        text,
        &label,
        accessible,
        hint,
        width,
        look,
        error,
        open,
        move |candidate| validator.parse(candidate).is_some(),
    );
    let popup_changed = match zone {
        DateZone::Fixed(offset) if with_time => show_popover(ui, id, &icon, text, offset),
        DateZone::Chart if with_time => show_popover_zoned(ui, id, &icon, text, zone),
        _ => show_popover_zoned_with_time(ui, id, &icon, text, zone, with_time),
    };
    edited || popup_changed
}

/// A date-only field with a calendar pop-over, in `zone` for "today". `text` is `YYYY-MM-DD`.
pub fn show_date_zoned(
    ui: &mut Ui,
    id: Id,
    text: &mut String,
    zone: DateZone,
    width: f32,
    look: Look,
    error: bool,
) -> bool {
    let open = is_open(ui.ctx(), id);
    let label = parse_day_text(text)
        .map(|day| crate::i18n::datetime::date(day.year, day.month, day.day))
        .unwrap_or_else(|| text.clone());
    let (icon, edited) = editable_field(
        ui,
        id,
        text,
        &label,
        tr!("Date, {date}", date = label),
        "YYYY-MM-DD",
        width,
        look,
        error,
        open,
        |candidate| parse_day_text(candidate).is_some(),
    );
    edited || show_date_popover_zoned(ui, id, &icon, text, zone)
}

/// The calendar-only pop-over under `anchor` for a `YYYY-MM-DD` text, toggled by a click on it.
pub fn show_date_popover_zoned(
    ui: &mut Ui,
    id: Id,
    anchor: &egui::Response,
    text: &mut String,
    zone: DateZone,
) -> bool {
    let popup_id = popup_id(id);
    let mut open = is_open(ui.ctx(), id);
    if anchor.clicked() {
        open = !open;
    }
    let month_key = popup_id.with("month");
    if !open {
        ui.data_mut(|data| data.remove::<(i64, i64)>(month_key));
    }
    let today = zone.fields(crate::clock::now_ms()).0;
    let selected = parse_day_text(text).unwrap_or(today);
    let mut changed = false;
    egui::Popup::from_response(anchor)
        .id(popup_id)
        .open_bool(&mut open)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(kit::menu_frame().inner_margin(egui::Margin::same(12)))
        .gap(4.0)
        .show(|ui| {
            let shown = ui
                .data_mut(|data| data.get_temp::<(i64, i64)>(month_key))
                .unwrap_or((selected.year, selected.month));
            if let Some(day) = popover_day(ui, month_key, shown, selected, today) {
                *text = day_text(day);
                changed = true;
            }
        });
    ui.data_mut(|data| data.insert_temp(open_key(id), open && !changed));
    changed
}

/// The month grid of the date-only pop-over; returns the day clicked.
fn popover_day(
    ui: &mut Ui,
    month_key: Id,
    shown: (i64, i64),
    selected: Day,
    today: Day,
) -> Option<Day> {
    let mut year_month = shown;
    let picked = month_view(ui, month_key, &mut year_month, |day| day == selected, today);
    let (year, month) = year_month;
    ui.data_mut(|data| data.insert_temp(month_key, (year, month)));
    picked
}

/// The calendar pop-over under `anchor`, which toggles it when clicked: for a control that is not
/// the field (a pill in a toolbar). Returns whether the pop-over changed `text`.
pub fn show_popover(
    ui: &mut Ui,
    id: Id,
    anchor: &egui::Response,
    text: &mut String,
    utc_offset_secs: i64,
) -> bool {
    show_popover_zoned_with_time(ui, id, anchor, text, DateZone::Fixed(utc_offset_secs), true)
}

/// [`show_popover`] in `zone`.
pub fn show_popover_zoned(
    ui: &mut Ui,
    id: Id,
    anchor: &egui::Response,
    text: &mut String,
    zone: DateZone,
) -> bool {
    show_popover_zoned_with_time(ui, id, anchor, text, zone, true)
}

/// [`show_popover_zoned`] showing the time row only when `with_time` is true; without it the
/// popover is a calendar-only picker and writes a bare `YYYY-MM-DD` date.
pub fn show_popover_zoned_with_time(
    ui: &mut Ui,
    id: Id,
    anchor: &egui::Response,
    text: &mut String,
    zone: DateZone,
    with_time: bool,
) -> bool {
    let response = anchor;
    let parsed = zone.parse(text);
    let popup_id = popup_id(id);
    let mut open = is_open(ui.ctx(), id);
    if response.clicked() {
        open = !open;
    }
    let now = parsed.unwrap_or_else(crate::clock::now_ms);
    let month_key = popup_id.with("month");
    if !open {
        ui.data_mut(|data| data.remove::<(i64, i64)>(month_key));
    }
    let mut changed = false;
    egui::Popup::from_response(response)
        .id(popup_id)
        .open_bool(&mut open)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(kit::menu_frame().inner_margin(egui::Margin::same(12)))
        .gap(4.0)
        .show(|ui| {
            let selected = zone.fields(now).0;
            let shown = ui
                .data_mut(|data| data.get_temp::<(i64, i64)>(month_key))
                .unwrap_or((selected.year, selected.month));
            if with_time {
                if let Some(moment) = popover(ui, month_key, shown, now, zone) {
                    *text = zone.format(moment);
                    changed = true;
                }
            } else {
                let today = zone.fields(crate::clock::now_ms()).0;
                if let Some(day) = popover_day(ui, month_key, shown, selected, today) {
                    *text = day_text(day);
                    changed = true;
                }
            }
        });
    ui.data_mut(|data| {
        let closed = !with_time && changed;
        data.insert_temp(open_key(id), open && !closed)
    });
    changed
}

/// A month's header with its chevrons, the weekday initials and its days, `selected` ones filled.
/// `shown` is the (year, month) on view, which the chevrons and a pick move; returns the day
/// clicked.
fn month_view(
    ui: &mut Ui,
    month_key: Id,
    shown: &mut (i64, i64),
    selected: impl Fn(Day) -> bool,
    today: Day,
) -> Option<Day> {
    ui.set_width(POPOVER_WIDTH);
    ui.spacing_mut().item_spacing = Vec2::ZERO;
    let mut picked = None;
    let (mut year, mut month) = *shown;

    // Month header: the name, and chevrons to either side of it.
    let (header, _) = ui.allocate_exact_size(vec2(POPOVER_WIDTH, 26.0), Sense::hover());
    let title = kit::galley(
        ui,
        &crate::i18n::datetime::month_year(year, month),
        kit::size::BODY,
        SEMIBOLD,
        theme::text_primary(),
        POPOVER_WIDTH - 80.0,
    );
    ui.painter().galley(
        pos2(
            header.left() + 6.0,
            header.center().y - title.size().y / 2.0,
        ),
        title,
        Color32::PLACEHOLDER,
    );
    for (index, delta) in [-1_i64, 1].into_iter().enumerate() {
        let button = Rect::from_center_size(
            pos2(
                header.right() - 52.0 + index as f32 * 28.0 + 14.0,
                header.center().y,
            ),
            Vec2::splat(24.0),
        );
        let response = ui
            .interact(button, month_key.with(("shift", delta)), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        if response.hovered() {
            ui.painter().rect_filled(button, 6.0, theme::ink(18));
        }
        paint_chevron(ui, button.center(), delta < 0, theme::text_secondary());
        if response.clicked() {
            (year, month) = shift_month(year, month, delta);
        }
    }
    ui.add_space(6.0);

    // Weekday initials.
    let (weekdays, _) = ui.allocate_exact_size(vec2(POPOVER_WIDTH, 20.0), Sense::hover());
    for index in 0..7 {
        let initial = crate::i18n::datetime::weekday_initial(index);
        let galley = kit::galley(
            ui,
            &initial,
            kit::size::CAPTION,
            MEDIUM,
            theme::text_tertiary(),
            CELL.x,
        );
        ui.painter().galley(
            pos2(
                weekdays.left() + (index as f32 + 0.5) * CELL.x - galley.size().x / 2.0,
                weekdays.center().y - galley.size().y / 2.0,
            ),
            galley,
            Color32::PLACEHOLDER,
        );
    }

    // The days.
    for week in month_grid(year, month) {
        let (row, _) = ui.allocate_exact_size(vec2(POPOVER_WIDTH, CELL.y + 2.0), Sense::hover());
        for (index, (day, in_month)) in week.into_iter().enumerate() {
            let cell = Rect::from_center_size(
                pos2(row.left() + (index as f32 + 0.5) * CELL.x, row.center().y),
                vec2(CELL.x - 2.0, CELL.y),
            );
            let response = ui
                .interact(
                    cell,
                    month_key.with((day.year, day.month, day.day)),
                    Sense::click(),
                )
                .on_hover_cursor(CursorIcon::PointingHand);
            let is_selected = selected(day);
            let is_today = day == today;
            let color = if is_selected {
                theme::selected_plate()
            } else {
                Color32::TRANSPARENT
            };
            if is_selected {
                ui.painter().rect_filled(cell, 7.0, color);
            } else if response.hovered() {
                ui.painter().rect_filled(cell, 7.0, theme::ink(18));
            }
            if is_today && !is_selected {
                ui.painter().rect_stroke(
                    cell,
                    7.0,
                    Stroke::new(1.0, theme::text_secondary()),
                    StrokeKind::Inside,
                );
            }
            let text_color = if is_selected {
                theme::on_selected_plate()
            } else if in_month {
                theme::text_primary()
            } else {
                theme::text_tertiary()
            };
            let galley = kit::galley(
                ui,
                &day.day.to_string(),
                kit::size::BODY - 1.0,
                if is_selected || is_today {
                    SEMIBOLD
                } else {
                    REGULAR
                },
                text_color,
                CELL.x,
            );
            ui.painter().galley(
                cell.center() - galley.size() / 2.0,
                galley,
                Color32::PLACEHOLDER,
            );
            if response.clicked() {
                picked = Some(day);
                year = day.year;
                month = day.month;
            }
        }
    }
    *shown = (year, month);
    picked
}

/// The month pop-over under `anchor` for picking a week: the week from `monday` is filled, and
/// "Today" goes back to `today`. Returns the day picked.
pub fn show_week_popover(
    ui: &mut Ui,
    id: Id,
    anchor: &egui::Response,
    monday: Day,
    today: Day,
) -> Option<Day> {
    let popup_id = popup_id(id);
    let mut open = is_open(ui.ctx(), id);
    if anchor.clicked() {
        open = !open;
    }
    let month_key = popup_id.with("month");
    if !open {
        ui.data_mut(|data| data.remove::<(i64, i64)>(month_key));
    }
    let first = days_from_civil(monday.year, monday.month, monday.day);
    let in_week =
        |day: Day| (first..first + 7).contains(&days_from_civil(day.year, day.month, day.day));
    let mut picked = None;
    egui::Popup::from_response(anchor)
        .id(popup_id)
        .open_bool(&mut open)
        .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
        .frame(kit::menu_frame().inner_margin(egui::Margin::same(12)))
        .gap(4.0)
        .show(|ui| {
            let mut shown = ui
                .data_mut(|data| data.get_temp::<(i64, i64)>(month_key))
                .unwrap_or((monday.year, monday.month));
            picked = month_view(ui, month_key, &mut shown, in_week, today);
            ui.add_space(8.0);
            if kit::neutral_button(ui, tr!("Today"), false, true, false, POPOVER_WIDTH).clicked() {
                picked = Some(today);
                shown = (today.year, today.month);
            }
            ui.data_mut(|data| data.insert_temp(month_key, shown));
        });
    ui.data_mut(|data| data.insert_temp(open_key(id), open && picked.is_none()));
    picked
}

/// What the pop-over shows for `shown` (year, month); returns the new moment when one is
/// picked or the time is stepped.
fn popover(ui: &mut Ui, month_key: Id, shown: (i64, i64), now: i64, zone: DateZone) -> Option<i64> {
    let (selected, hour, minute, second) = zone.fields_seconds(now);
    let (today, ..) = zone.fields(crate::clock::now_ms());
    let mut year_month = shown;
    let mut picked = month_view(ui, month_key, &mut year_month, |day| day == selected, today)
        .map(|day| zone.instant_hms(day, hour, minute, second));
    let (mut year, mut month) = year_month;
    ui.add_space(8.0);
    let (rule, _) = ui.allocate_exact_size(vec2(POPOVER_WIDTH, 1.0), Sense::hover());
    ui.painter().hline(
        rule.x_range(),
        rule.center().y,
        Stroke::new(1.0, theme::separator()),
    );
    ui.add_space(10.0);

    // Time: hour and minute steppers, and "Now".
    let (row, _) = ui.allocate_exact_size(vec2(POPOVER_WIDTH, 30.0), Sense::hover());
    let time = time_row(ui, row);
    let middle = row.center().y;
    ui.painter().galley(
        pos2(time.label_left, middle - time.label.size().y / 2.0),
        time.label,
        Color32::PLACEHOLDER,
    );
    let (hour_rect, minute_rect) = (time.hour, time.minute);
    let colon = kit::galley(
        ui,
        ":",
        kit::size::BODY,
        SEMIBOLD,
        theme::text_secondary(),
        20.0,
    );
    ui.painter().galley(
        pos2(
            (hour_rect.right() + minute_rect.left()) / 2.0 - colon.size().x / 2.0,
            middle - colon.size().y / 2.0,
        ),
        colon,
        Color32::PLACEHOLDER,
    );
    let new_hour = stepper(ui, month_key.with("hour"), hour_rect, hour, 24);
    let new_minute = stepper(ui, month_key.with("minute"), minute_rect, minute, 60);
    if new_hour != hour || new_minute != minute {
        // A day picked in this same frame (a click that also ended a typed hour) is kept.
        let day = picked.map_or(selected, |moment| zone.fields(moment).0);
        picked = Some(zone.instant_hms(day, new_hour, new_minute, second));
    }
    let now_response = ui
        .interact(time.now_button, month_key.with("now"), Sense::click())
        .on_hover_cursor(CursorIcon::PointingHand);
    ui.painter().galley(
        pos2(time.now_left, middle - time.now.size().y / 2.0),
        time.now,
        Color32::PLACEHOLDER,
    );
    if now_response.clicked() {
        let moment = crate::clock::now_ms();
        let (day, hour, minute, second) = zone.fields_seconds(moment);
        picked = Some(zone.instant_hms(day, hour, minute, second));
        (year, month) = (day.year, day.month);
    }

    ui.data_mut(|data| data.insert_temp(month_key, (year, month)));
    picked
}

/// The parts of the time row: the two words and where they start, the steppers between them, and
/// what a click on "Now" lands on.
struct TimeRow {
    label: Arc<Galley>,
    label_left: f32,
    hour: Rect,
    minute: Rect,
    now: Arc<Galley>,
    now_left: f32,
    now_button: Rect,
}

/// Lays the time row out in `row` from how wide its words are in the app's language: the steppers
/// keep their usual place and size while they clear both words, and move or narrow when not. Only
/// words too long for the narrowest steppers (the pseudo-locale's) cost the label its end.
fn time_row(ui: &Ui, row: Rect) -> TimeRow {
    let word = |text: &str, weight, color, most| {
        kit::galley(ui, text, kit::size::BODY, weight, color, most)
    };
    let label_left = row.left() + 6.0;
    // What the two words have between them with both steppers at their narrowest.
    let spare = row.width() - 6.0 - 2.0 - 2.0 * TIME_GAP - COLON_WIDTH - 2.0 * STEPPER_MIN;
    let now = word(tr!("Now"), MEDIUM, theme::SYSTEM_ACCENT, STEPPER_WIDTH);
    let label = word(
        tr!("Time"),
        REGULAR,
        theme::text_secondary(),
        spare - now.size().x,
    );
    let now_left = row.right() - 2.0 - now.size().x;
    let start = label_left + label.size().x + TIME_GAP;
    let end = now_left - TIME_GAP;
    let width = ((end - start - COLON_WIDTH) / 2.0).min(STEPPER_WIDTH);
    let block = 2.0 * width + COLON_WIDTH;
    let left = (row.left() + STEPPER_LEFT).min(end - block).max(start);
    let stepper = |x: f32| Rect::from_min_size(pos2(x, row.top()), vec2(width, row.height()));
    let (hour, minute) = (stepper(left), stepper(left + width + COLON_WIDTH));
    let now_button = Rect::from_min_max(pos2(now_left - 4.0, row.top()), row.max);
    TimeRow {
        label,
        label_left,
        hour,
        minute,
        now,
        now_left,
        now_button,
    }
}

/// A two-digit number you can type, with up and down arrows at its right edge, like a macOS
/// stepper. Typed digits are read when the field loses focus or on Return; the scroll wheel and
/// the arrow keys (while hovered) step it too. Returns the new value.
fn stepper(ui: &mut Ui, id: Id, rect: Rect, value: i64, modulus: i64) -> i64 {
    ui.painter().rect_filled(rect, 7.0, theme::quaternary(0.5));
    let edit_id = id.with("edit");
    let text_key = id.with("text");
    let focused = ui.memory(|memory| memory.has_focus(edit_id));
    ui.painter().rect_stroke(
        rect,
        7.0,
        if focused {
            Stroke::new(1.5, theme::text_secondary())
        } else {
            Stroke::new(1.0, theme::separator().gamma_multiply(0.6))
        },
        StrokeKind::Inside,
    );
    let shown = format!("{value:02}");
    let mut text = if focused {
        ui.data(|data| data.get_temp::<String>(text_key))
            .unwrap_or_else(|| shown.clone())
    } else {
        shown.clone()
    };
    let field = Rect::from_min_max(
        pos2(rect.left() + STEPPER_LEAD, rect.top()),
        pos2(rect.right() - STEPPER_ARROWS, rect.bottom()),
    );
    let response = ui
        .scope_builder(
            egui::UiBuilder::new()
                .max_rect(field)
                .layout(egui::Layout::left_to_right(egui::Align::Center)),
            |ui| {
                kit::plain_field(
                    ui,
                    edit_id,
                    &mut text,
                    "",
                    kit::size::BODY,
                    REGULAR,
                    field.width(),
                )
            },
        )
        .inner;
    text.retain(|c| c.is_ascii_digit());
    text.truncate(2);
    if response.gained_focus()
        && let Some(mut edit) = egui::TextEdit::load_state(ui.ctx(), edit_id)
    {
        // Select the number so typing replaces it.
        edit.cursor
            .set_char_range(Some(egui::text::CCursorRange::two(
                egui::text::CCursor::new(0),
                egui::text::CCursor::new(text.chars().count()),
            )));
        edit.store(ui.ctx(), edit_id);
    }
    // Esc drops what was typed and is spent here, so the calendar around the field stays.
    let cancelled = crate::ui::kit::focus::left_by_escape(&response);
    let mut typed = None;
    if !cancelled && response.lost_focus() && text != shown {
        typed = text
            .parse::<i64>()
            .ok()
            .filter(|number| (0..modulus).contains(number));
    }
    if response.has_focus() {
        ui.data_mut(|data| data.insert_temp(text_key, text));
    } else {
        ui.data_mut(|data| data.remove::<String>(text_key));
    }
    let value = typed.unwrap_or(value);
    let mut value = value;
    let arrows = Rect::from_min_max(pos2(rect.right() - 22.0, rect.top()), rect.max);
    for (direction, half) in [(1_i64, 0.0_f32), (-1, 1.0)] {
        let zone = Rect::from_min_size(
            pos2(arrows.left(), arrows.top() + half * rect.height() / 2.0),
            vec2(arrows.width(), rect.height() / 2.0),
        );
        let response = ui
            .interact(zone, id.with(direction), Sense::click())
            .on_hover_cursor(CursorIcon::PointingHand);
        if response.hovered() {
            ui.painter()
                .rect_filled(zone.shrink(2.0), 4.0, theme::ink(18));
        }
        paint_triangle(ui, zone.center(), direction > 0, theme::text_secondary());
        if response.clicked() {
            value = step(value, direction, modulus);
        }
    }
    let hovered = ui
        .interact(rect, id.with("field"), Sense::hover())
        .hovered();
    if hovered {
        let (scroll, up, down) = ui.input_mut(|input| {
            (
                input.smooth_scroll_delta.y,
                input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
            )
        });
        if up {
            value = step(value, 1, modulus);
        }
        if down {
            value = step(value, -1, modulus);
        }
        if scroll.abs() >= 4.0 {
            value = step(value, if scroll > 0.0 { 1 } else { -1 }, modulus);
            ui.input_mut(|input| input.smooth_scroll_delta.y = 0.0);
        }
    }
    value
}

fn paint_triangle(ui: &Ui, center: Pos2, up: bool, color: Color32) {
    let (half_width, half_height) = (3.0, 2.0);
    let points = if up {
        vec![
            pos2(center.x - half_width, center.y + half_height),
            pos2(center.x + half_width, center.y + half_height),
            pos2(center.x, center.y - half_height),
        ]
    } else {
        vec![
            pos2(center.x - half_width, center.y - half_height),
            pos2(center.x + half_width, center.y - half_height),
            pos2(center.x, center.y + half_height),
        ]
    };
    ui.painter()
        .add(egui::Shape::convex_polygon(points, color, Stroke::NONE));
}

/// A `‹` or `›` drawn as two strokes.
fn paint_chevron(ui: &Ui, center: Pos2, left: bool, color: Color32) {
    let direction = if left { -1.0 } else { 1.0 };
    let tip = pos2(center.x + 2.0 * direction, center.y);
    let stroke = Stroke::new(1.6, color);
    ui.painter().line_segment(
        [pos2(center.x - 2.0 * direction, center.y - 4.5), tip],
        stroke,
    );
    ui.painter().line_segment(
        [tip, pos2(center.x - 2.0 * direction, center.y + 4.5)],
        stroke,
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 2026-10-02 13:26 at UTC+2.
    fn moment() -> i64 {
        instant(
            Day {
                year: 2026,
                month: 10,
                day: 2,
            },
            13,
            26,
            2 * 3_600,
        )
    }

    #[test]
    fn escape_out_of_a_typed_hour_drops_it_and_goes_no_further() {
        let id = Id::unique("hour");
        let (values, left_over) = crate::ui::kit::focus::testing::type_then_press(
            id.with("edit"),
            Some("09"),
            egui::Key::Escape,
            |ui| {
                let rect = Rect::from_min_size(ui.max_rect().min, vec2(60.0, 28.0));
                Some(stepper(ui, id, rect, 13, 24))
            },
        );
        assert!(values.iter().all(|value| *value == 13), "{values:?}");
        assert!(!left_over);
    }

    /// The words of the time row differ in width by language: the steppers must clear both, and a
    /// press on the minute's arrows must not be one on "Now".
    #[test]
    fn the_time_rows_words_and_steppers_never_overlap_in_any_language() {
        let ctx = egui::Context::default();
        crate::ui::theme::install_offscreen(&ctx);
        for locale in crate::i18n::Locale::all() {
            crate::i18n::with_locale(locale, || {
                let mut output = ctx.run_ui(egui::RawInput::default(), |ui| {
                    let row = Rect::from_min_size(pos2(10.0, 10.0), vec2(POPOVER_WIDTH, 30.0));
                    let time = time_row(ui, row);
                    let tag = tr!("Now");
                    // Every language people read shows both words whole.
                    if locale != crate::i18n::Locale::PSEUDO {
                        assert!(
                            !time.now.elided && !time.label.elided,
                            "{tag}: a word is cut"
                        );
                    }
                    assert!(
                        time.label_left + time.label.size().x < time.hour.left(),
                        "{tag}: the label reaches the hour"
                    );
                    assert!(time.hour.right() < time.minute.left(), "{tag}");
                    assert!(
                        time.minute.right() <= time.now_button.left(),
                        "{tag}: Now covers the minute's arrows"
                    );
                    assert!(time.minute.right() < time.now_left, "{tag}");
                    let digits =
                        kit::galley(ui, "88", kit::size::BODY, REGULAR, Color32::WHITE, 100.0);
                    let field = time.hour.width() - STEPPER_LEAD - STEPPER_ARROWS;
                    assert!(
                        field > digits.size().x + 1.0,
                        "{tag}: no room for two digits"
                    );
                });
                output.textures_delta.clear();
            });
        }
    }

    #[test]
    fn instants_round_trip_through_local_fields() {
        let offset = 2 * 3_600;
        let (day, hour, minute) = fields(moment(), offset);
        assert_eq!(
            (day.year, day.month, day.day, hour, minute),
            (2026, 10, 2, 13, 26)
        );
        // The same instant is an hour earlier in UTC.
        assert_eq!(fields(moment(), 0).1, 11);
        // A zone west of UTC can still be on the previous calendar day.
        let (day, hour, _) = fields(instant(day, 0, 5, -5 * 3_600), -5 * 3_600);
        assert_eq!((day.day, hour), (2, 0));
    }

    #[test]
    fn the_chart_zone_parses_and_formats_with_daylight_saving() {
        use crate::model::timezone::{ChartTimezone, with_timezone};
        with_timezone(ChartTimezone::NewYork, || {
            let zone = DateZone::Chart;
            // 12:00 in New York is 17:00 UTC in winter (EST, UTC-5) and 16:00 UTC in summer
            // (EDT, UTC-4).
            let winter = zone.parse("2026-01-15 12:00").expect("winter");
            assert_eq!(
                winter,
                DateZone::Fixed(-5 * 3_600)
                    .parse("2026-01-15 12:00")
                    .unwrap()
            );
            let summer = zone.parse("2026-07-01 12:00").expect("summer");
            assert_eq!(
                summer,
                DateZone::Fixed(-4 * 3_600)
                    .parse("2026-07-01 12:00")
                    .unwrap()
            );
            assert_eq!(zone.format(winter), "2026-01-15 12:00");
            assert_eq!(zone.format(summer), "2026-07-01 12:00");
            let (day, hour, minute) = zone.fields(summer);
            assert_eq!(
                (day.year, day.month, day.day, hour, minute),
                (2026, 7, 1, 12, 0)
            );
            assert_eq!(zone.instant(day, 12, 0), summer);
        });
    }

    #[test]
    fn the_chart_zone_normalises_dst_gaps_forward_and_folds_to_the_earlier_instant() {
        use crate::model::timezone::{ChartTimezone, with_timezone};
        with_timezone(ChartTimezone::NewYork, || {
            let zone = DateZone::Chart;
            // Spring forward (2026-03-08 02:00 -> 03:00): 02:30 does not exist locally and is
            // normalised forward by the offset jump to 03:30 EDT.
            let gap = zone.parse("2026-03-08 02:30").expect("gap");
            assert_eq!(
                gap,
                DateZone::Fixed(-4 * 3_600)
                    .parse("2026-03-08 03:30")
                    .unwrap()
            );
            assert_eq!(zone.format(gap), "2026-03-08 03:30");
            let (day, hour, minute, second) = zone.fields_seconds(gap);
            assert_eq!((day.month, day.day, hour, minute, second), (3, 8, 3, 30, 0));

            // Fall back (2026-11-01 02:00 -> 01:00): 01:30 happens twice; the earlier (EDT, -4)
            // occurrence is chosen deterministically.
            let fold = zone.parse("2026-11-01 01:30").expect("fold");
            assert_eq!(
                fold,
                DateZone::Fixed(-4 * 3_600)
                    .parse("2026-11-01 01:30")
                    .unwrap()
            );
            assert_ne!(
                fold,
                DateZone::Fixed(-5 * 3_600)
                    .parse("2026-11-01 01:30")
                    .unwrap()
            );
            assert_eq!(zone.format(fold), "2026-11-01 01:30");
        });
    }

    #[test]
    fn the_chart_zone_keeps_seconds_when_written() {
        use crate::model::timezone::{ChartTimezone, with_timezone};
        with_timezone(ChartTimezone::Utc, || {
            let zone = DateZone::Chart;
            let ms = zone.parse("2026-07-01 12:34:56").expect("seconds");
            assert_eq!(zone.format(ms), "2026-07-01 12:34:56");
            let (day, hour, minute, second) = zone.fields_seconds(ms);
            assert_eq!((day.day, hour, minute, second), (1, 12, 34, 56));
        });
    }

    #[test]
    fn parse_day_text_accepts_only_a_bare_iso_date() {
        assert_eq!(
            parse_day_text("2026-01-01"),
            Some(Day {
                year: 2026,
                month: 1,
                day: 1
            })
        );
        assert_eq!(parse_day_text(" 2026-01-01 "), parse_day_text("2026-01-01"));
        assert_eq!(parse_day_text("2026-01-01 12:34"), None);
        assert_eq!(parse_day_text("2026-01-01T12:34"), None);
        assert_eq!(parse_day_text("2026-1-1"), None);
        assert_eq!(parse_day_text("2026-13-01"), None);
    }

    fn draw_frame(
        clicker: &mut crate::ui::render_tests::Clicker,
        id: Id,
        text: &mut String,
        left_over: &mut bool,
        events: Vec<egui::Event>,
    ) {
        clicker.frame(events, &mut |ui| {
            crate::ui::kit::date_picker::show(ui, id, text, 0, 180.0, Look::Compact, false);
            *left_over |= ui.input(|input| input.key_pressed(egui::Key::Escape));
        });
    }

    fn edit_field_then_key(
        text: &mut String,
        typed: &str,
        key: Option<(egui::Key, egui::Modifiers)>,
    ) -> bool {
        use crate::ui::render_tests::Clicker;
        let id = Id::unique("date-picker-edit-test");
        let parsed = DateZone::Fixed(0).parse(text).expect("initial");
        let label = date_time_text(parsed, 0);
        let accessible = tr!("Date and time, {label}", label = label);
        let mut clicker = Clicker::new(Vec2::new(400.0, 200.0));
        let mut left_over = false;
        draw_frame(&mut clicker, id, text, &mut left_over, Vec::new());
        draw_frame(&mut clicker, id, text, &mut left_over, Vec::new());
        let icon = clicker.center_of(&accessible);
        let at = pos2(icon.x - 80.0, icon.y);
        clicker.click_at(at, &mut |ui| {
            crate::ui::kit::date_picker::show(ui, id, text, 0, 180.0, Look::Compact, false);
            left_over |= ui.input(|input| input.key_pressed(egui::Key::Escape));
        });
        draw_frame(
            &mut clicker,
            id,
            text,
            &mut left_over,
            vec![egui::Event::Text(typed.to_owned())],
        );
        if let Some((key, modifiers)) = key {
            draw_frame(
                &mut clicker,
                id,
                text,
                &mut left_over,
                vec![egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers,
                }],
            );
        }
        draw_frame(&mut clicker, id, text, &mut left_over, Vec::new());
        left_over
    }

    #[test]
    fn escape_in_the_old_show_reverts_and_is_spent() {
        let mut text = "2026-01-01 12:00".to_owned();
        let left_over = edit_field_then_key(
            &mut text,
            "2026-01-02 09:30",
            Some((egui::Key::Escape, egui::Modifiers::NONE)),
        );
        assert_eq!(text, "2026-01-01 12:00");
        assert!(!left_over, "Esc was consumed by the field");
    }

    #[test]
    fn shift_tab_in_the_old_show_commits_the_edit() {
        let mut text = "2026-01-01 12:00".to_owned();
        edit_field_then_key(
            &mut text,
            "2026-01-02 09:30",
            Some((egui::Key::Tab, egui::Modifiers::SHIFT)),
        );
        assert_eq!(text, "2026-01-02 09:30");
    }

    #[test]
    fn the_editor_text_and_the_calendar_agree() {
        let offset = -3 * 3_600;
        let text = date_text(moment(), offset);
        assert_eq!(text, "2026-10-02 08:26");
        assert_eq!(parse_date_text(&text, offset), Some(moment()));
    }

    #[test]
    fn the_grid_starts_on_monday_and_spills_into_neighbours() {
        // October 2026 begins on a Thursday: three September days lead.
        let grid = month_grid(2026, 10);
        let first = grid[0];
        assert_eq!(
            (first[0].0.month, first[0].0.day, first[0].1),
            (9, 28, false)
        );
        assert_eq!(
            (first[3].0.month, first[3].0.day, first[3].1),
            (10, 1, true)
        );
        let in_month = grid.iter().flatten().filter(|(_, inside)| *inside).count();
        assert_eq!(in_month, 31);
        // Consecutive days all the way down.
        let days: Vec<i64> = grid
            .iter()
            .flatten()
            .map(|(day, _)| days_from_civil(day.year, day.month, day.day))
            .collect();
        assert!(days.windows(2).all(|pair| pair[1] == pair[0] + 1));
    }

    #[test]
    fn a_month_starting_on_monday_has_no_leading_days() {
        // June 2026 begins on a Monday.
        let grid = month_grid(2026, 6);
        assert_eq!(
            (grid[0][0].0.month, grid[0][0].0.day, grid[0][0].1),
            (6, 1, true)
        );
    }

    #[test]
    fn months_and_clock_fields_wrap() {
        assert_eq!(shift_month(2026, 1, -1), (2025, 12));
        assert_eq!(shift_month(2026, 12, 1), (2027, 1));
        assert_eq!(shift_month(2026, 6, -18), (2024, 12));
        assert_eq!(step(23, 1, 24), 0);
        assert_eq!(step(0, -1, 24), 23);
        assert_eq!(step(59, 1, 60), 0);
        assert_eq!(step(5, -1, 60), 4);
    }
}
