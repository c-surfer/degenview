//! The "Go to date" sheet: jump the focused chart to a moment, or frame a range of bars.
//!
//! Dates and times are read in the chart's own time zone (`DateZone::Chart`, with daylight saving).
//! On a daily or higher timeframe the time of day is ignored and bars are matched by their trading
//! date (`Grid::trading_day`, which follows the session/forex day). The sheet is a pure view: the
//! workspace owns the state and applies the outcome to the chart.

use crate::i18n::{datetime, tr, tr_n};
use crate::ui::icons::{self, Icon};
use crate::ui::kit::date_picker::{self, DateZone, Day, Look};
use crate::ui::kit::{self, REGULAR, SEMIBOLD, sheet};
use crate::ui::theme;
use degenview_market_core::calendar::{civil_from_days, days_from_civil};
use degenview_market_core::market::bucket::Grid;
use degenview_market_core::{Kline, Timeframe};
use eframe::egui::{
    self, Align, Color32, CursorIcon, Id, Layout, PopupCloseBehavior, Rect, Sense, Stroke,
    StrokeKind, Ui, Vec2, pos2, vec2,
};

const WIDTH: f32 = 440.0;
const DATE_FIELD_WIDTH: f32 = 228.0;
const TIME_FIELD_WIDTH: f32 = 132.0;
const RANGE_FIELD_WIDTH: f32 = 260.0;
const TIME_MENU_WIDTH: f32 = 112.0;
/// Minutes between the time menu's choices, as TradingView offers them.
const TIME_STEP_MINUTES: i64 = 15;

/// Which page of the sheet is showing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Tab {
    #[default]
    Date,
    Range,
}

/// What the sheet holds while it is open.
#[derive(Clone, Debug)]
pub struct GoToDateState {
    open: bool,
    /// The workspace that opened the sheet; widget ids are keyed by it so two tabs never share
    /// a calendar or a menu.
    owner: u64,
    /// The chart the sheet was opened on; changing it closes the sheet.
    chart_id: Option<u64>,
    chart_symbol: String,
    chart_timeframe: Timeframe,
    tab: Tab,
    /// `YYYY-MM-DD` and `HH:MM[:SS]` in the chart time zone for the single-date page.
    single_date: String,
    single_time: String,
    /// `YYYY-MM-DD[ HH:MM[:SS]]` in the chart time zone for the custom range's ends.
    from_text: String,
    to_text: String,
}

impl Default for GoToDateState {
    fn default() -> Self {
        Self {
            open: false,
            owner: 0,
            chart_id: None,
            chart_symbol: String::new(),
            chart_timeframe: Timeframe::MINUTE_1,
            tab: Tab::Date,
            single_date: String::new(),
            single_time: String::new(),
            from_text: String::new(),
            to_text: String::new(),
        }
    }
}

/// What the view reads of the focused chart.
pub struct GoToDateInput<'a> {
    pub timeframe: Timeframe,
    pub grid: Grid,
    /// The bars the chart draws, after a replay cut and any synthetic construction.
    pub bars: &'a [Kline],
}

/// What the person asked the sheet to do. `day` is the selected local calendar day (days since
/// the epoch) for a non-intraday chart; it is taken straight from the fields, never recovered
/// through an instant that may cross a DST midnight.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum GoToDateOutcome {
    ApplyDate {
        moment_ms: i64,
        day: Option<i64>,
    },
    ApplyRange {
        from_ms: i64,
        to_ms: i64,
        from_day: Option<i64>,
        to_day: Option<i64>,
    },
    Cancel,
}

/// A selected single moment: its instant for intraday charts, and its local day index for daily
/// and higher charts.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct DateTarget {
    moment_ms: i64,
    day: Option<i64>,
}

/// The validated range's ends.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
struct RangeTarget {
    from_ms: i64,
    to_ms: i64,
    from_day: Option<i64>,
    to_day: Option<i64>,
}

/// Reads `HH:MM` or `HH:MM:SS`.
pub fn parse_time_text(text: &str) -> Option<(i64, i64, i64)> {
    let text = text.trim();
    let mut parts = text.split(':');
    let hour = parse_time_part(parts.next()?)?;
    let minute = parse_time_part(parts.next()?)?;
    let second = match parts.next() {
        Some(part) => parse_time_part(part)?,
        None => 0,
    };
    if parts.next().is_some() || hour >= 24 || minute >= 60 || second >= 60 {
        return None;
    }
    Some((hour, minute, second))
}

fn parse_time_part(part: &str) -> Option<i64> {
    (!part.is_empty() && part.len() <= 2 && part.chars().all(|c| c.is_ascii_digit()))
        .then(|| part.parse().ok())
        .flatten()
}

fn format_time_value(hour: i64, minute: i64, second: i64, with_seconds: bool) -> String {
    if with_seconds {
        format!("{hour:02}:{minute:02}:{second:02}")
    } else {
        format!("{hour:02}:{minute:02}")
    }
}

/// Where a selected moment falls among the chart's bars.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum BarLocation {
    NoBars,
    BeforeHistory,
    Bar { index: usize, after_newest: bool },
}

/// The last bar whose open time is at or before `time_ms`, for an intraday chart.
pub fn locate_bar(bars: &[Kline], time_ms: i64) -> BarLocation {
    let Some(first) = bars.first() else {
        return BarLocation::NoBars;
    };
    let Some(last) = bars.last() else {
        return BarLocation::NoBars;
    };
    if time_ms < first.open_time {
        return BarLocation::BeforeHistory;
    }
    let index = bars
        .partition_point(|bar| bar.open_time <= time_ms)
        .saturating_sub(1);
    BarLocation::Bar {
        index,
        after_newest: time_ms > last.close_time,
    }
}

/// The trading days a non-intraday bar covers: `[start, end)` in days since the epoch. A weekly
/// or monthly bar covers every day of its bucket, so a date inside the period matches it and is
/// not mistaken for a date after the newest bar.
pub fn bar_period_days(bar: &Kline, timeframe: Timeframe, grid: Grid) -> (i64, i64) {
    let start = grid.trading_day(bar.open_time);
    let end = grid.trading_day(grid.next_bucket_start_ms(timeframe, bar.open_time));
    (start, if end > start { end } else { start + 1 })
}

/// The last bar whose period contains or starts at or before `day`, on a daily or higher chart.
pub fn locate_bar_by_day(
    bars: &[Kline],
    timeframe: Timeframe,
    grid: Grid,
    day: i64,
) -> BarLocation {
    let Some(first) = bars.first() else {
        return BarLocation::NoBars;
    };
    let Some(last) = bars.last() else {
        return BarLocation::NoBars;
    };
    let (first_start, _) = bar_period_days(first, timeframe, grid);
    if day < first_start {
        return BarLocation::BeforeHistory;
    }
    let index = bars
        .partition_point(|bar| bar_period_days(bar, timeframe, grid).0 <= day)
        .saturating_sub(1);
    let (_, last_end) = bar_period_days(last, timeframe, grid);
    BarLocation::Bar {
        index,
        after_newest: day >= last_end,
    }
}

/// The first and last bars whose open time falls in `from_ms..=to_ms`.
pub fn range_indices(bars: &[Kline], from_ms: i64, to_ms: i64) -> Option<(usize, usize)> {
    if bars.is_empty() || from_ms > to_ms {
        return None;
    }
    let first = bars.partition_point(|bar| bar.open_time < from_ms);
    let end = bars.partition_point(|bar| bar.open_time <= to_ms);
    (first < end).then(|| (first, end - 1))
}

/// The first and last bars whose period overlaps `from_day..=to_day`.
pub fn range_indices_by_day(
    bars: &[Kline],
    timeframe: Timeframe,
    grid: Grid,
    from_day: i64,
    to_day: i64,
) -> Option<(usize, usize)> {
    if bars.is_empty() || from_day > to_day {
        return None;
    }
    let first = bars.partition_point(|bar| bar_period_days(bar, timeframe, grid).1 <= from_day);
    let end = bars.partition_point(|bar| bar_period_days(bar, timeframe, grid).0 <= to_day);
    (first < end).then(|| (first, end - 1))
}

impl GoToDateState {
    pub fn is_open(&self) -> bool {
        self.open
    }

    #[cfg(test)]
    pub fn tab(&self) -> Tab {
        self.tab
    }

    #[cfg(test)]
    pub fn single_date(&self) -> &str {
        &self.single_date
    }

    #[cfg(test)]
    pub fn single_time(&self) -> &str {
        &self.single_time
    }

    /// Whether the sheet still belongs to this chart.
    pub fn matches_target(&self, chart_id: u64, symbol: &str, timeframe: Timeframe) -> bool {
        self.chart_id == Some(chart_id)
            && self.chart_symbol == symbol
            && self.chart_timeframe == timeframe
    }

    fn date_id(&self) -> Id {
        Id::unique(("go-to-date", self.owner, "date"))
    }

    fn range_from_id(&self) -> Id {
        Id::unique(("go-to-date", self.owner, "from"))
    }

    fn range_to_id(&self) -> Id {
        Id::unique(("go-to-date", self.owner, "to"))
    }

    fn time_open_key(&self) -> Id {
        Id::unique(("go-to-date", self.owner, "time-open"))
    }

    fn tabs_id(&self) -> Id {
        Id::unique(("go-to-date-tabs", self.owner))
    }

    /// Opens the sheet on the focused chart's bars.
    #[allow(clippy::too_many_arguments)]
    pub fn open(
        &mut self,
        owner: u64,
        chart_id: u64,
        symbol: &str,
        timeframe: Timeframe,
        grid: Grid,
        bars: &[Kline],
        visible: Option<(i64, i64)>,
        ctx: &egui::Context,
    ) {
        self.owner = owner;
        self.chart_id = Some(chart_id);
        self.chart_symbol = symbol.to_owned();
        self.chart_timeframe = timeframe;
        self.tab = Tab::Date;
        self.close_popovers(ctx);
        let zone = DateZone::Chart;
        let now = crate::clock::now_ms();
        let seed = bars.last().map_or(now, |bar| bar.open_time);
        if timeframe.is_intraday() {
            let (day, hour, minute, second) = zone.fields_seconds(seed);
            self.single_date = date_picker::day_text(day);
            let with_seconds = timeframe.is_subminute() || second != 0;
            self.single_time = format_time_value(hour, minute, second, with_seconds);
        } else {
            let day = bars.last().map_or_else(
                || zone.fields(now).0,
                |bar| day_of_index(grid.trading_day(bar.open_time)),
            );
            self.single_date = date_picker::day_text(day);
            self.single_time = "00:00".to_owned();
        }
        let from_seed = visible
            .map(|(from, _)| from)
            .or_else(|| bars.first().map(|bar| bar.open_time))
            .unwrap_or(seed);
        let to_seed = visible
            .map(|(_, to)| to)
            .or_else(|| bars.last().map(|bar| bar.open_time))
            .unwrap_or(seed);
        self.from_text = format_for_chart(timeframe, grid, from_seed);
        self.to_text = format_for_chart(timeframe, grid, to_seed);
        self.open = true;
    }

    /// Closes every calendar and the time menu, without closing the sheet.
    pub fn close_popovers(&self, ctx: &egui::Context) {
        date_picker::close(ctx, self.date_id());
        date_picker::close(ctx, self.range_from_id());
        date_picker::close(ctx, self.range_to_id());
        ctx.data_mut(|data| data.insert_temp(self.time_open_key(), false));
    }

    /// Closes the sheet and forgets its open popups.
    pub fn close(&mut self, ctx: &egui::Context) {
        self.close_popovers(ctx);
        self.open = false;
    }

    fn single_target(&self, input: &GoToDateInput<'_>, zone: DateZone) -> Option<DateTarget> {
        if input.timeframe.is_intraday() {
            parse_time_text(&self.single_time)?;
            let moment_ms = zone.parse(&format!("{} {}", self.single_date, self.single_time))?;
            Some(DateTarget {
                moment_ms,
                day: None,
            })
        } else {
            let day = date_picker::parse_day_text(&self.single_date)?;
            let day = days_from_civil(day.year, day.month, day.day);
            Some(DateTarget {
                moment_ms: zone.instant(day_of_index(day), 0, 0),
                day: Some(day),
            })
        }
    }

    fn range_target(&self, input: &GoToDateInput<'_>, zone: DateZone) -> Option<RangeTarget> {
        let from_ms = zone.parse(&self.from_text)?;
        let to_ms = zone.parse(&self.to_text)?;
        if input.timeframe.is_intraday() {
            return (from_ms <= to_ms).then_some(RangeTarget {
                from_ms,
                to_ms,
                from_day: None,
                to_day: None,
            });
        }
        let from = day_of_text(&self.from_text)?;
        let to = day_of_text(&self.to_text)?;
        let from_day = days_from_civil(from.year, from.month, from.day);
        let to_day = days_from_civil(to.year, to.month, to.day);
        (from_day <= to_day).then_some(RangeTarget {
            from_ms,
            to_ms,
            from_day: Some(from_day),
            to_day: Some(to_day),
        })
    }

    fn can_apply(&self, input: &GoToDateInput<'_>) -> bool {
        if input.bars.is_empty() {
            return false;
        }
        let zone = DateZone::Chart;
        match self.tab {
            Tab::Date => {
                let Some(target) = self.single_target(input, zone) else {
                    return false;
                };
                if input.timeframe.is_intraday() {
                    !matches!(
                        locate_bar(input.bars, target.moment_ms),
                        BarLocation::NoBars
                    )
                } else {
                    let Some(day) = target.day else {
                        return false;
                    };
                    !matches!(
                        locate_bar_by_day(input.bars, input.timeframe, input.grid, day),
                        BarLocation::NoBars
                    )
                }
            }
            Tab::Range => {
                let Some(target) = self.range_target(input, zone) else {
                    return false;
                };
                if input.timeframe.is_intraday() {
                    range_indices(input.bars, target.from_ms, target.to_ms).is_some()
                } else {
                    let (Some(from), Some(to)) = (target.from_day, target.to_day) else {
                        return false;
                    };
                    range_indices_by_day(input.bars, input.timeframe, input.grid, from, to)
                        .is_some()
                }
            }
        }
    }

    fn request(&self, input: &GoToDateInput<'_>) -> Option<GoToDateOutcome> {
        if !self.can_apply(input) {
            return None;
        }
        let zone = DateZone::Chart;
        match self.tab {
            Tab::Date => self
                .single_target(input, zone)
                .map(|target| GoToDateOutcome::ApplyDate {
                    moment_ms: target.moment_ms,
                    day: target.day,
                }),
            Tab::Range => {
                self.range_target(input, zone)
                    .map(|target| GoToDateOutcome::ApplyRange {
                        from_ms: target.from_ms,
                        to_ms: target.to_ms,
                        from_day: target.from_day,
                        to_day: target.to_day,
                    })
            }
        }
    }
}

/// The day at `index` days since the epoch.
fn day_of_index(index: i64) -> Day {
    let (year, month, day) = civil_from_days(index);
    Day { year, month, day }
}

/// The date part of a `YYYY-MM-DD…` text.
fn day_of_text(text: &str) -> Option<Day> {
    date_picker::parse_day_text(text.split_whitespace().next()?)
}

/// `epoch_ms` as the sheet's text for `timeframe`: a local date and time intraday, the bar's
/// trading date at midnight on daily and higher.
fn format_for_chart(timeframe: Timeframe, grid: Grid, epoch_ms: i64) -> String {
    if timeframe.is_intraday() {
        DateZone::Chart.format(epoch_ms)
    } else {
        date_picker::day_text(day_of_index(grid.trading_day(epoch_ms)))
    }
}

/// Renders the sheet when it is open. Returns what the person chose, if anything.
pub fn show(
    ctx: &egui::Context,
    state: &mut GoToDateState,
    input: &GoToDateInput<'_>,
) -> Option<GoToDateOutcome> {
    if !state.open {
        return None;
    }
    let intraday = input.timeframe.is_intraday();
    let sheet_id = Id::unique("go-to-date-sheet");
    let date_id = state.date_id();
    let from_id = state.range_from_id();
    let to_id = state.range_to_id();
    let time_key = state.time_open_key();
    let tabs_id = state.tabs_id();
    let popup_was_open = date_picker::is_open(ctx, date_id)
        || date_picker::is_open(ctx, from_id)
        || date_picker::is_open(ctx, to_id)
        || ctx
            .data(|data| data.get_temp::<bool>(time_key))
            .unwrap_or(false);
    let ready = state.can_apply(input);
    let enter = kit::focus::default_enter(ctx, sheet_id, ready && !popup_was_open);
    let mut outcome: Option<GoToDateOutcome> = None;
    let mut close = false;

    let ((), escaped) = sheet::show_escapable(ctx, sheet_id, WIDTH, |ui| {
        kit::focus::note_modal(ui, sheet_id);
        ui.add_space(sheet::INSET as f32);
        sheet::inset(ui, |ui| {
            header(ui, &mut close);
        });
        ui.add_space(16.0);
        let items = [
            kit::TabItem {
                value: Tab::Date,
                title: tr!("Date"),
                icon: Icon::Calendar,
                count: 0,
            },
            kit::TabItem {
                value: Tab::Range,
                title: tr!("Custom range"),
                icon: Icon::Sliders,
                count: 0,
            },
        ];
        let previous_tab = state.tab;
        ui.vertical_centered(|ui| {
            kit::tab_bar_regular(ui, tabs_id, &items, &mut state.tab);
        });
        if state.tab != previous_tab {
            state.close_popovers(ui.ctx());
        }
        ui.add_space(16.0);
        sheet::inset(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 10.0;
            match state.tab {
                Tab::Date => date_page(ui, state, input, intraday),
                Tab::Range => range_page(ui, state, input, intraday),
            }
            ui.add_space(2.0);
            let zone_name = crate::model::timezone::active_timezone().label();
            hint_line(ui, &tr!("Chart time zone: {zone}", zone = zone_name));
            if !intraday {
                hint_line(ui, tr!("Time is ignored on daily and higher timeframes."));
            }
        });
        ui.add_space(8.0);
        sheet::footer(ui, |ui| {
            if kit::sheet_button(ui, tr!("Go to date"), true, ready).clicked()
                && let Some(request) = state.request(input)
            {
                outcome = Some(request);
            }
            if kit::sheet_button(ui, tr!("Cancel"), false, true).clicked() {
                outcome = Some(GoToDateOutcome::Cancel);
            }
        });
    });
    // A calendar or the time menu was open when the Esc arrived: that Esc belonged to the popup
    // and has already closed it, so the sheet stays up for the next one.
    if close || (escaped && !popup_was_open) {
        outcome = Some(GoToDateOutcome::Cancel);
    }
    if outcome.is_none() && enter {
        outcome = state.request(input);
    }
    outcome
}

fn header(ui: &mut Ui, close: &mut bool) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        let button = 24.0 + 8.0;
        let width = (ui.available_width() - button).max(0.0);
        let title = tr!("Go to date");
        let subtitle = tr!("Jump to a date or a range on the chart");
        let text_width = (width - 46.0 - 14.0).max(0.0);
        let title_height = kit::paragraph(
            ui,
            title,
            kit::size::TITLE2 + 1.0,
            SEMIBOLD,
            theme::text_primary(),
            text_width,
        )
        .size()
        .y;
        let subtitle_height = kit::paragraph(
            ui,
            subtitle,
            kit::size::SUBHEADLINE + 1.0,
            REGULAR,
            theme::text_secondary(),
            text_width,
        )
        .size()
        .y;
        let height = 46.0_f32.max(title_height + 3.0 + subtitle_height);
        ui.allocate_ui_with_layout(
            vec2(width, height),
            Layout::left_to_right(Align::Center),
            |ui| {
                ui.set_width(width);
                sheet::header(
                    ui,
                    Icon::CalendarArrow,
                    title,
                    subtitle,
                    theme::text_secondary(),
                );
            },
        );
        if icons::button(ui, Icon::Xmark, 24.0, theme::text_secondary(), tr!("Close")).clicked() {
            *close = true;
        }
    });
}

fn field_label(ui: &mut Ui, text: &str) {
    ui.label(kit::text(
        text,
        kit::size::CAPTION + 0.5,
        SEMIBOLD,
        theme::text_secondary(),
    ));
}

fn date_page(ui: &mut Ui, state: &mut GoToDateState, input: &GoToDateInput<'_>, intraday: bool) {
    let zone = DateZone::Chart;
    let valid_date = date_picker::parse_day_text(&state.single_date).is_some();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 12.0;
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            field_label(ui, tr!("Date"));
            let date_id = state.date_id();
            date_picker::show_date_zoned(
                ui,
                date_id,
                &mut state.single_date,
                zone,
                DATE_FIELD_WIDTH,
                Look::Compact,
                !valid_date,
            );
        });
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 6.0;
            field_label(ui, tr!("Time"));
            time_field(
                ui,
                state.time_open_key(),
                &mut state.single_time,
                intraday,
                input.timeframe.is_subminute(),
            );
        });
    });
    ui.add_space(2.0);
    if !valid_date {
        warning_line(ui, tr!("Enter a valid date."));
        return;
    }
    if intraday && parse_time_text(&state.single_time).is_none() {
        warning_line(ui, tr!("Enter a valid time."));
        return;
    }
    if input.bars.is_empty() {
        warning_line(ui, tr!("The chart has no bars loaded."));
        return;
    }
    let Some(target) = state.single_target(input, zone) else {
        warning_line(ui, tr!("Enter a valid date and time."));
        return;
    };
    let location = if intraday {
        locate_bar(input.bars, target.moment_ms)
    } else {
        match target.day {
            Some(day) => locate_bar_by_day(input.bars, input.timeframe, input.grid, day),
            None => BarLocation::NoBars,
        }
    };
    match location {
        BarLocation::NoBars => warning_line(ui, tr!("The chart has no bars loaded.")),
        BarLocation::BeforeHistory => warning_line(
            ui,
            tr!("Earlier than the loaded history; the oldest bar will be shown."),
        ),
        BarLocation::Bar {
            index,
            after_newest,
        } => {
            let moment_text = bar_moment_text(input, input.bars[index].open_time);
            if after_newest {
                warning_line(
                    ui,
                    tr!(
                        "Later than the newest bar; snaps to the newest bar at {moment}",
                        moment = moment_text
                    ),
                );
            } else {
                preview_line(
                    ui,
                    tr!("Snaps to the bar at {moment}", moment = moment_text),
                );
            }
        }
    }
}

fn range_page(ui: &mut Ui, state: &mut GoToDateState, input: &GoToDateInput<'_>, intraday: bool) {
    let zone = DateZone::Chart;
    let from_parsed = zone.parse(&state.from_text).is_some();
    let to_parsed = zone.parse(&state.to_text).is_some();
    let from_id = state.range_from_id();
    let to_id = state.range_to_id();
    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = 6.0;
        field_label(ui, tr!("From"));
        date_picker::show_zoned_with_time(
            ui,
            from_id,
            &mut state.from_text,
            zone,
            RANGE_FIELD_WIDTH,
            Look::Compact,
            !from_parsed,
            intraday,
        );
        ui.add_space(2.0);
        field_label(ui, tr!("To"));
        date_picker::show_zoned_with_time(
            ui,
            to_id,
            &mut state.to_text,
            zone,
            RANGE_FIELD_WIDTH,
            Look::Compact,
            !to_parsed,
            intraday,
        );
    });
    ui.add_space(2.0);
    if !from_parsed || !to_parsed {
        warning_line(ui, tr!("Enter a valid date and time."));
        return;
    }
    let (Some(from_ms), Some(to_ms)) = (zone.parse(&state.from_text), zone.parse(&state.to_text))
    else {
        warning_line(ui, tr!("Enter a valid date and time."));
        return;
    };
    if input.bars.is_empty() {
        warning_line(ui, tr!("The chart has no bars loaded."));
        return;
    }
    let from_day =
        day_of_text(&state.from_text).map(|day| days_from_civil(day.year, day.month, day.day));
    let to_day =
        day_of_text(&state.to_text).map(|day| days_from_civil(day.year, day.month, day.day));
    let valid_order = if intraday {
        from_ms <= to_ms
    } else {
        matches!((from_day, to_day), (Some(from), Some(to)) if from <= to)
    };
    if !valid_order {
        warning_line(ui, tr!("The start must be on or before the end."));
        return;
    }
    let Some((from_day, to_day)) = from_day.zip(to_day) else {
        warning_line(ui, tr!("Enter a valid date and time."));
        return;
    };
    let matched = if intraday {
        range_indices(input.bars, from_ms, to_ms)
    } else {
        range_indices_by_day(input.bars, input.timeframe, input.grid, from_day, to_day)
    };
    let Some((first, last)) = matched else {
        warning_line(ui, tr!("No bars in this range."));
        return;
    };
    let count = last - first + 1;
    preview_line(
        ui,
        tr_n!(
            count,
            "{count} bar in this range",
            "{count} bars in this range"
        ),
    );
    let first_bar = &input.bars[0];
    let last_bar = &input.bars[input.bars.len() - 1];
    if intraday {
        if from_ms < first_bar.open_time {
            warning_line(ui, tr!("The range starts before the loaded history."));
        }
        if to_ms > last_bar.close_time {
            warning_line(ui, tr!("The range ends after the newest bar."));
        }
    } else {
        let first_start = bar_period_days(first_bar, input.timeframe, input.grid).0;
        let last_end = bar_period_days(last_bar, input.timeframe, input.grid).1;
        if from_day < first_start {
            warning_line(ui, tr!("The range starts before the loaded history."));
        }
        if to_day >= last_end {
            warning_line(ui, tr!("The range ends after the newest bar."));
        }
    }
}

fn bar_moment_text(input: &GoToDateInput<'_>, epoch_ms: i64) -> String {
    if input.timeframe.is_intraday() {
        let offset = DateZone::Chart.offset_at(epoch_ms);
        kit::time_text::date_time_text(epoch_ms, offset)
    } else {
        let day = day_of_index(input.grid.trading_day(epoch_ms));
        datetime::date(day.year, day.month, day.day)
    }
}

fn hint_line(ui: &mut Ui, text: &str) {
    ui.add(
        egui::Label::new(kit::text(
            text,
            kit::size::CAPTION + 0.5,
            REGULAR,
            theme::text_tertiary(),
        ))
        .wrap(),
    );
}

fn preview_line(ui: &mut Ui, text: String) {
    line_with_icon(ui, text, Icon::Check, theme::text_secondary());
}

fn warning_line(ui: &mut Ui, text: impl Into<String>) {
    line_with_icon(ui, text.into(), Icon::TriangleFill, kit::ORANGE);
}

fn line_with_icon(ui: &mut Ui, text: String, icon: Icon, color: Color32) {
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 6.0;
        let (rect, _) = ui.allocate_exact_size(Vec2::splat(14.0), Sense::hover());
        icons::paint(ui.painter(), rect, icon, color);
        ui.add(
            egui::Label::new(kit::text(
                &text,
                kit::size::CAPTION + 0.5,
                REGULAR,
                theme::text_secondary(),
            ))
            .wrap(),
        );
    });
}

/// The `HH:MM[:SS]` field: editable from the keyboard (Enter or leaving commits, Esc reverts) with
/// a menu of quarter-hour presets behind the chevron. Disabled on daily and higher charts.
fn time_field(
    ui: &mut Ui,
    open_key: Id,
    value: &mut String,
    enabled: bool,
    with_seconds: bool,
) -> bool {
    let popup_id = open_key.with("popup");
    let edit_id = open_key.with("edit");
    let buffer_key = open_key.with("buffer");
    let select_key = open_key.with("select-all");
    let mut open = ui
        .data(|data| data.get_temp::<bool>(open_key))
        .unwrap_or(false);
    let focused = ui.memory(|memory| memory.has_focus(edit_id));
    let buffer_now = ui.data(|data| data.get_temp::<String>(buffer_key));
    let editing = focused || buffer_now.is_some();
    let valid_now = buffer_now.as_deref().map_or_else(
        || parse_time_text(value).is_some(),
        |text| parse_time_text(text).is_some(),
    );
    let (rect, _) = ui.allocate_exact_size(vec2(TIME_FIELD_WIDTH, 24.0), Sense::hover());
    let icon_rect = Rect::from_center_size(
        pos2(rect.right() - 14.0, rect.center().y),
        Vec2::splat(24.0),
    );
    let text_rect = Rect::from_min_max(rect.min, pos2(icon_rect.left() - 2.0, rect.max.y));
    let frame = kit::field_frame(false);
    ui.painter().rect_filled(rect, 6.0, frame.fill);
    let stroke_color = if !enabled {
        theme::separator().gamma_multiply(0.6)
    } else if !valid_now {
        theme::down()
    } else if open {
        theme::text_secondary()
    } else {
        frame.stroke.color
    };
    let stroke_width = if enabled && (!valid_now || open) {
        1.5
    } else {
        1.0
    };
    ui.painter().rect_stroke(
        rect,
        6.0,
        Stroke::new(stroke_width, stroke_color),
        StrokeKind::Inside,
    );
    let text_color = if enabled {
        theme::text_primary()
    } else {
        theme::text_tertiary()
    };
    let mut changed = false;
    if !enabled {
        ui.data_mut(|data| data.remove::<String>(buffer_key));
        let galley = kit::galley(
            ui,
            value,
            kit::size::CALLOUT,
            REGULAR,
            text_color,
            TIME_FIELD_WIDTH - 16.0 - 24.0,
        );
        ui.painter().galley(
            pos2(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0),
            galley,
            Color32::PLACEHOLDER,
        );
    } else if editing {
        let mut buffer = buffer_now.unwrap_or_else(|| value.clone());
        let field_width = (text_rect.width() - 16.0).max(0.0);
        let response = ui
            .scope_builder(
                egui::UiBuilder::new()
                    .max_rect(text_rect.shrink2(vec2(8.0, 0.0)))
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
                |ui| {
                    kit::plain_field(
                        ui,
                        edit_id,
                        &mut buffer,
                        if with_seconds { "HH:MM:SS" } else { "HH:MM" },
                        kit::size::CALLOUT,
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
        let commit = |buffer: &str, value: &mut String| -> bool {
            let Some((hour, minute, second)) = parse_time_text(buffer) else {
                return false;
            };
            let next = format_time_value(hour, minute, second, with_seconds || second != 0);
            if *value == next {
                false
            } else {
                *value = next;
                true
            }
        };
        if entered {
            changed |= commit(&buffer, value);
            response.surrender_focus();
        }
        let cancelled = crate::ui::kit::focus::left_by_escape(&response);
        if !entered && !cancelled && response.lost_focus() {
            changed |= commit(&buffer, value);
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
            value,
            kit::size::CALLOUT,
            REGULAR,
            text_color,
            TIME_FIELD_WIDTH - 16.0 - 24.0,
        );
        ui.painter().galley(
            pos2(rect.left() + 8.0, rect.center().y - galley.size().y / 2.0),
            galley,
            Color32::PLACEHOLDER,
        );
        let text_response = ui
            .interact(text_rect, open_key.with("text"), Sense::click())
            .on_hover_cursor(CursorIcon::Text);
        if text_response.clicked() {
            ui.data_mut(|data| {
                data.insert_temp(buffer_key, value.clone());
                data.insert_temp(select_key, true);
            });
            ui.memory_mut(|memory| memory.request_focus(edit_id));
        }
    }
    let icon_response = ui
        .interact(
            icon_rect,
            open_key.with("menu"),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        )
        .on_hover_cursor(if enabled {
            CursorIcon::PointingHand
        } else {
            CursorIcon::Default
        });
    let icon_response = crate::ui::accessibility::label(icon_response, tr!("Time presets"));
    if icon_response.hovered() && enabled {
        ui.painter()
            .rect_filled(icon_rect.shrink(2.0), 5.0, theme::ink(14));
    }
    icons::paint(
        ui.painter(),
        Rect::from_center_size(
            pos2(rect.right() - 14.0, rect.center().y),
            Vec2::splat(11.0),
        ),
        Icon::ChevronDown,
        if enabled {
            theme::text_secondary()
        } else {
            theme::text_tertiary()
        },
    );
    let mut picked = None;
    if enabled {
        if icon_response.clicked() {
            open = !open;
        }
        egui::Popup::from_response(&icon_response)
            .id(popup_id)
            .open_bool(&mut open)
            .close_behavior(PopupCloseBehavior::CloseOnClickOutside)
            .frame(kit::menu_frame().inner_margin(egui::Margin::same(4)))
            .width(TIME_MENU_WIDTH)
            .gap(4.0)
            .show(|ui| {
                kit::menu_scope(ui, TIME_MENU_WIDTH);
                egui::ScrollArea::vertical()
                    .id_salt(popup_id.with("list"))
                    .max_height(220.0)
                    .show(ui, |ui| {
                        let choices = 24 * 60 / TIME_STEP_MINUTES;
                        for slot in 0..choices {
                            let minutes = slot * TIME_STEP_MINUTES;
                            let label = format!("{:02}:{:02}", minutes / 60, minutes % 60);
                            let selected = parse_time_text(value)
                                .is_some_and(|(hour, minute, _)| hour * 60 + minute == minutes);
                            let row = kit::menu_row(
                                ui,
                                kit::MenuRow {
                                    checked: selected,
                                    ..kit::MenuRow::new(&label)
                                },
                            );
                            if row.clicked() {
                                picked = Some(label);
                            }
                        }
                    });
            });
    } else {
        open = false;
    }
    if let Some(picked) = picked {
        if let Some((hour, minute, second)) = parse_time_text(&picked) {
            *value = format_time_value(hour, minute, second, with_seconds || second != 0);
        }
        changed = true;
        open = false;
    }
    ui.data_mut(|data| data.insert_temp(open_key, open));
    changed
}

#[cfg(test)]
mod tests {
    use super::*;
    use degenview_market_core::calendar::days_from_civil;
    use degenview_market_core::market::bucket::Grid;

    fn localized_date_label(iso_date: &str) -> String {
        let day = date_picker::parse_day_text(iso_date).expect("an ISO day");
        tr!(
            "Date, {date}",
            date = datetime::date(day.year, day.month, day.day)
        )
    }

    fn bars(opens: &[i64]) -> Vec<Kline> {
        opens
            .iter()
            .map(|open| Kline {
                open_time: *open,
                close_time: open + 999,
                open: 100.0,
                high: 101.0,
                low: 99.0,
                close: 100.5,
                volume: 1.0,
            })
            .collect()
    }

    #[test]
    fn locate_bar_picks_the_latest_bar_at_or_before_the_moment() {
        let bars = bars(&[1_000, 2_000, 3_000, 4_000]);
        assert_eq!(
            locate_bar(&bars, 2_500),
            BarLocation::Bar {
                index: 1,
                after_newest: false
            }
        );
        assert_eq!(
            locate_bar(&bars, 4_000),
            BarLocation::Bar {
                index: 3,
                after_newest: false
            }
        );
        assert_eq!(
            locate_bar(&bars, 9_000),
            BarLocation::Bar {
                index: 3,
                after_newest: true
            }
        );
        assert_eq!(locate_bar(&bars, 500), BarLocation::BeforeHistory);
        assert_eq!(locate_bar(&[], 1_000), BarLocation::NoBars);
    }

    #[test]
    fn locate_bar_by_day_uses_the_trading_day_of_each_bar() {
        let day = 86_400_000;
        // A Sunday-evening bar is dated Monday on the forex grid.
        let bars = bars(&[day - 7 * 3_600_000, 2 * day, 3 * day]);
        let first = Grid::Forex.trading_day(bars[0].open_time);
        let second = Grid::Forex.trading_day(bars[1].open_time);
        let third = Grid::Forex.trading_day(bars[2].open_time);
        assert_eq!(
            locate_bar_by_day(&bars, Timeframe::DAY_1, Grid::Forex, first),
            BarLocation::Bar {
                index: 0,
                after_newest: false
            }
        );
        assert_eq!(
            locate_bar_by_day(&bars, Timeframe::DAY_1, Grid::Forex, second),
            BarLocation::Bar {
                index: 1,
                after_newest: false
            }
        );
        assert_eq!(
            locate_bar_by_day(&bars, Timeframe::DAY_1, Grid::Forex, third),
            BarLocation::Bar {
                index: 2,
                after_newest: false
            }
        );
        assert_eq!(
            locate_bar_by_day(&bars, Timeframe::DAY_1, Grid::Forex, third + 1),
            BarLocation::Bar {
                index: 2,
                after_newest: true
            }
        );
        assert_eq!(
            locate_bar_by_day(&bars, Timeframe::DAY_1, Grid::Forex, first - 1),
            BarLocation::BeforeHistory
        );
    }

    #[test]
    fn range_indices_are_inclusive_and_empty_when_no_bar_falls_inside() {
        let bars = bars(&[1_000, 2_000, 3_000, 4_000]);
        assert_eq!(range_indices(&bars, 1_500, 3_500), Some((1, 2)));
        assert_eq!(range_indices(&bars, 2_000, 2_000), Some((1, 1)));
        assert_eq!(range_indices(&bars, 1_001, 1_999), None);
        assert_eq!(range_indices(&bars, 4_000, 1_000), None);
        assert_eq!(range_indices(&[], 1, 2), None);
    }

    #[test]
    fn range_indices_by_day_follow_the_grid() {
        let day = 86_400_000;
        let bars = bars(&[day - 7 * 3_600_000, 2 * day, 3 * day]);
        let first = Grid::Forex.trading_day(bars[0].open_time);
        let second = Grid::Forex.trading_day(bars[1].open_time);
        let third = Grid::Forex.trading_day(bars[2].open_time);
        assert_eq!(
            range_indices_by_day(&bars, Timeframe::DAY_1, Grid::Forex, first, second),
            Some((0, 1))
        );
        assert_eq!(
            range_indices_by_day(&bars, Timeframe::DAY_1, Grid::Forex, second, second),
            Some((1, 1))
        );
        assert_eq!(
            range_indices_by_day(&bars, Timeframe::DAY_1, Grid::Forex, third + 1, third + 2),
            None
        );
    }

    #[test]
    fn the_sheet_seeds_the_newest_bar_and_opens_on_the_date_tab() {
        let ctx = egui::Context::default();
        let bars = bars(&[100_000, 200_000, 300_000]);
        let mut state = GoToDateState::default();
        state.open(
            7,
            1,
            "BTCUSDT",
            Timeframe::MINUTE_1,
            Grid::Utc,
            &bars,
            Some((200_000, 300_000)),
            &ctx,
        );
        assert!(state.is_open());
        assert_eq!(state.tab(), Tab::Date);
        let zone = DateZone::Chart;
        let (day, hour, minute) = zone.fields(300_000);
        assert_eq!(state.single_date, date_picker::day_text(day));
        assert_eq!(state.single_time, format!("{hour:02}:{minute:02}"));
        assert_eq!(state.from_text, zone.format(200_000));
        assert_eq!(state.to_text, zone.format(300_000));
        state.close(&ctx);
        assert!(!state.is_open());
    }

    #[test]
    fn a_daily_chart_uses_trading_days_and_ignores_time() {
        let ctx = egui::Context::default();
        let day = 86_400_000;
        let bars = bars(&[day - 7 * 3_600_000, 2 * day, 3 * day]);
        let mut state = GoToDateState::default();
        state.open(
            3,
            2,
            "EURUSD",
            Timeframe::DAY_1,
            Grid::Forex,
            &bars,
            None,
            &ctx,
        );
        assert_eq!(state.single_time, "00:00");
        let input = GoToDateInput {
            timeframe: Timeframe::DAY_1,
            grid: Grid::Forex,
            bars: &bars,
        };
        assert!(state.can_apply(&input));
        let target_day = Grid::Forex.trading_day(bars[0].open_time);
        state.single_date = date_picker::day_text(day_of_index(target_day));
        state.single_time = "23:59".to_owned();
        assert!(state.can_apply(&input));
        assert_eq!(
            state.request(&input),
            Some(GoToDateOutcome::ApplyDate {
                moment_ms: DateZone::Chart.instant(day_of_index(target_day), 0, 0),
                day: Some(target_day),
            })
        );
    }

    #[test]
    fn an_inverted_range_cannot_be_applied() {
        let ctx = egui::Context::default();
        let minute = 60_000;
        let bars = bars(&[minute, 2 * minute, 3 * minute, 4 * minute]);
        let mut state = GoToDateState::default();
        state.open(
            4,
            3,
            "BTCUSDT",
            Timeframe::MINUTE_1,
            Grid::Utc,
            &bars,
            None,
            &ctx,
        );
        state.tab = Tab::Range;
        let input = GoToDateInput {
            timeframe: Timeframe::MINUTE_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        let zone = DateZone::Chart;
        state.from_text = zone.format(3 * minute);
        state.to_text = zone.format(minute);
        assert!(!state.can_apply(&input));
        assert_eq!(state.request(&input), None);
        state.from_text = zone.format(minute);
        state.to_text = zone.format(3 * minute);
        assert!(state.can_apply(&input));
        assert_eq!(
            state.request(&input),
            Some(GoToDateOutcome::ApplyRange {
                from_ms: zone.parse(&zone.format(minute)).unwrap(),
                to_ms: zone.parse(&zone.format(3 * minute)).unwrap(),
                from_day: None,
                to_day: None,
            })
        );
    }

    #[test]
    fn the_sheet_draws_in_the_pseudo_locale_without_cutting_text() {
        use crate::i18n::{Locale, with_locale};
        use crate::ui::render_tests::Screen;
        use crate::ui::theme::{AppTheme, RestoreDefaultTheme};
        let _restore = RestoreDefaultTheme;
        let start = 1_700_000_000_000;
        let bars = bars(
            &(0..300)
                .map(|index| start + index * 3_600_000)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::HOUR_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        with_locale(Locale::PSEUDO, || {
            for (name, app_theme) in [("dark", AppTheme::Dark), ("light", AppTheme::Light)] {
                for (tab, wanted) in [
                    (Tab::Date, vec![tr!("Go to date"), tr!("Date"), tr!("Time")]),
                    (
                        Tab::Range,
                        vec![tr!("Custom range"), tr!("From"), tr!("To")],
                    ),
                ] {
                    let mut screen = Screen::new(Vec2::new(560.0, 760.0));
                    crate::ui::theme::apply(&screen.ctx, app_theme);
                    let mut state = GoToDateState::default();
                    state.open(
                        1,
                        4,
                        "BTCUSDT",
                        Timeframe::HOUR_1,
                        Grid::Utc,
                        &bars,
                        None,
                        &screen.ctx,
                    );
                    state.tab = tab;
                    let mut last = None;
                    for _ in 0..5 {
                        last = Some(screen.run(Vec::new(), |ui| {
                            let _ = show(ui.ctx(), &mut state, &input);
                        }));
                    }
                    let last = last.expect("a frame");
                    let shown = Screen::words(&last);
                    for word in wanted.into_iter().chain([tr!("Cancel")]) {
                        assert!(word.starts_with('['), "{word} is not pseudo-localized");
                        assert!(
                            shown.iter().any(|text| text == word),
                            "{name} {tab:?}: {word} is not drawn: {shown:?}"
                        );
                    }
                    assert_eq!(
                        Screen::truncated_text(&last),
                        Vec::<String>::new(),
                        "{name} {tab:?}: a label was cut"
                    );
                    assert!(state.is_open(), "{name} {tab:?}: nothing was clicked");
                }
            }
        });
    }

    #[test]
    fn the_time_menu_picks_a_quarter_hour() {
        use crate::ui::render_tests::Clicker;
        let hour = 3_600_000;
        let bars = bars(
            &(0..100)
                .map(|index| 1_700_000_000_000 + index * hour)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::HOUR_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
        let mut state = GoToDateState::default();
        state.open(
            3,
            5,
            "BTCUSDT",
            Timeframe::HOUR_1,
            Grid::Utc,
            &bars,
            None,
            clicker.ctx(),
        );
        let mut outcome = None;
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            });
        }
        let time_label = tr!("Time presets");
        clicker.click(time_label, &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        clicker.click_text("00:15", &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert_eq!(state.single_time, "00:15");
        assert!(
            outcome.is_none(),
            "picking a time does not submit the sheet"
        );
    }

    #[test]
    fn the_time_field_edits_hh_mm_ss_and_enter_does_not_submit() {
        use crate::ui::render_tests::Clicker;
        let hour = 3_600_000;
        let bars = bars(
            &(0..100)
                .map(|index| 1_700_000_000_000 + index * hour)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::SECOND_30,
            grid: Grid::Utc,
            bars: &bars,
        };
        let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
        let mut state = GoToDateState::default();
        state.open(
            7,
            5,
            "BTCUSDT",
            Timeframe::SECOND_30,
            Grid::Utc,
            &bars,
            None,
            clicker.ctx(),
        );
        assert!(
            state.single_time.len() == 8,
            "a subminute timeframe seeds seconds: {}",
            state.single_time
        );
        let mut outcome = None;
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            });
        }
        let icon = clicker.center_of(tr!("Time presets"));
        let at = pos2(icon.x - 70.0, icon.y);
        clicker.click_at(at, &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        clicker.frame(vec![egui::Event::Text("12:34:56".to_owned())], &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        clicker.frame(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            },
        );
        assert!(
            outcome.is_none(),
            "Return in the time field submits nothing"
        );
        assert_eq!(state.single_time, "12:34:56");
        assert!(outcome.is_none());
    }

    #[test]
    fn the_date_field_edits_with_enter_and_reverts_with_escape() {
        use crate::ui::render_tests::Clicker;
        let hour = 3_600_000;
        let bars = bars(
            &(0..100)
                .map(|index| 1_700_000_000_000 + index * hour)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::HOUR_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
        let mut state = GoToDateState::default();
        state.open(
            12,
            10,
            "BTCUSDT",
            Timeframe::HOUR_1,
            Grid::Utc,
            &bars,
            None,
            clicker.ctx(),
        );
        let mut outcome = None;
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            });
        }
        let icon = clicker.center_of(&localized_date_label(&state.single_date));
        let at = pos2(icon.x - 100.0, icon.y);
        clicker.click_at(at, &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        clicker.frame(
            vec![egui::Event::Text("2023-11-05".to_owned())],
            &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            },
        );
        clicker.frame(
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            },
        );
        assert_eq!(state.single_date, "2023-11-05");
        assert!(outcome.is_none());
        clicker.frame(Vec::new(), &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        // Esc puts the old date back.
        let icon = clicker.center_of(&localized_date_label(&state.single_date));
        let at = pos2(icon.x - 100.0, icon.y);
        clicker.click_at(at, &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        clicker.frame(
            vec![egui::Event::Text("2023-12-25".to_owned())],
            &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            },
        );
        clicker.frame(
            vec![egui::Event::Key {
                key: egui::Key::Escape,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
            &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            },
        );
        assert_eq!(state.single_date, "2023-11-05", "Esc reverted the edit");
        assert!(outcome.is_none(), "Esc in the field kept the sheet open");
    }

    #[test]
    fn a_daily_range_popover_has_no_time_steppers() {
        use crate::ui::render_tests::Clicker;
        let day = 86_400_000;
        let start = days_from_civil(2026, 1, 1) * day;
        let bars = bars(&(0..20).map(|index| start + index * day).collect::<Vec<_>>());
        let input = GoToDateInput {
            timeframe: Timeframe::DAY_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
        let mut state = GoToDateState::default();
        state.open(
            13,
            11,
            "BTCUSDT",
            Timeframe::DAY_1,
            Grid::Utc,
            &bars,
            None,
            clicker.ctx(),
        );
        state.tab = Tab::Range;
        let mut outcome = None;
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            });
        }
        let from_ms = DateZone::Chart.parse(&state.from_text).expect("from text");
        let offset = DateZone::Chart.offset_at(from_ms);
        let shown = kit::time_text::date_text(from_ms + offset * 1_000);
        let label = tr!("Date, {date}", date = shown);
        clicker.click(&label, &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert!(
            date_picker::is_open(clicker.ctx(), state.range_from_id()),
            "the from calendar is open"
        );
        let words = clicker.words();
        assert!(
            !words.iter().any(|word| word == "Now"),
            "no time row in the daily range popover: {words:?}"
        );
        assert!(
            !words.iter().any(|word| word == "Time"),
            "no time label in the daily range popover: {words:?}"
        );
        clicker.click_text("15", &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert_eq!(state.from_text, "2026-01-15");
        assert!(outcome.is_none());
    }

    #[test]
    fn a_time_preset_on_a_subminute_chart_keeps_seconds() {
        use crate::ui::render_tests::Clicker;
        let hour = 3_600_000;
        let bars = bars(
            &(0..100)
                .map(|index| 1_700_000_000_000 + index * hour)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::SECOND_30,
            grid: Grid::Utc,
            bars: &bars,
        };
        let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
        let mut state = GoToDateState::default();
        state.open(
            14,
            12,
            "BTCUSDT",
            Timeframe::SECOND_30,
            Grid::Utc,
            &bars,
            None,
            clicker.ctx(),
        );
        let mut outcome = None;
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            });
        }
        clicker.click(tr!("Time presets"), &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        clicker.click_text("00:15", &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert_eq!(state.single_time, "00:15:00");
        assert!(outcome.is_none());
    }

    #[test]
    fn the_time_field_reverts_on_escape_and_commits_on_shift_tab() {
        use crate::ui::render_tests::Clicker;
        let hour = 3_600_000;
        let bars = bars(
            &(0..100)
                .map(|index| 1_700_000_000_000 + index * hour)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::HOUR_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        let run = |key: Option<(egui::Key, egui::Modifiers)>| -> (String, String, bool, bool) {
            let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
            let mut state = GoToDateState::default();
            state.open(
                15,
                13,
                "BTCUSDT",
                Timeframe::HOUR_1,
                Grid::Utc,
                &bars,
                None,
                clicker.ctx(),
            );
            let original = state.single_time.clone();
            let mut outcome = None;
            let mut left_over = false;
            for _ in 0..4 {
                clicker.frame(Vec::new(), &mut |ui| {
                    outcome = show(ui.ctx(), &mut state, &input);
                    left_over |= ui.input(|input| input.key_pressed(egui::Key::Escape));
                });
            }
            let icon = clicker.center_of(tr!("Time presets"));
            let at = pos2(icon.x - 70.0, icon.y);
            clicker.click_at(at, &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
                left_over |= ui.input(|input| input.key_pressed(egui::Key::Escape));
            });
            clicker.frame(vec![egui::Event::Text("09:45".to_owned())], &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
                left_over |= ui.input(|input| input.key_pressed(egui::Key::Escape));
            });
            if let Some((key, modifiers)) = key {
                clicker.frame(
                    vec![egui::Event::Key {
                        key,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers,
                    }],
                    &mut |ui| {
                        outcome = show(ui.ctx(), &mut state, &input);
                        left_over |= ui.input(|input| input.key_pressed(egui::Key::Escape));
                    },
                );
            }
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
                left_over |= ui.input(|input| input.key_pressed(egui::Key::Escape));
            });
            (
                original,
                state.single_time.clone(),
                outcome.is_none(),
                left_over,
            )
        };
        let (original, time, no_submit, left_over) =
            run(Some((egui::Key::Escape, egui::Modifiers::NONE)));
        assert_eq!(time, original, "Esc reverted the typed time");
        assert!(no_submit);
        assert!(!left_over, "Esc was consumed by the field");
        let (_, time, no_submit, _) = run(Some((egui::Key::Tab, egui::Modifiers::SHIFT)));
        assert_eq!(time, "09:45", "Shift+Tab committed the typed time");
        assert!(no_submit);
    }

    #[test]
    fn escape_closes_an_open_time_menu_before_the_sheet() {
        use crate::ui::render_tests::Clicker;
        let hour = 3_600_000;
        let bars = bars(
            &(0..100)
                .map(|index| 1_700_000_000_000 + index * hour)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::HOUR_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
        let mut state = GoToDateState::default();
        state.open(
            8,
            6,
            "BTCUSDT",
            Timeframe::HOUR_1,
            Grid::Utc,
            &bars,
            None,
            clicker.ctx(),
        );
        let mut outcome = None;
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            });
        }
        clicker.click(tr!("Time presets"), &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert!(
            clicker
                .ctx()
                .data(|data| data.get_temp::<bool>(state.time_open_key()))
                .unwrap_or(false),
            "the time menu opened"
        );
        let esc = || egui::Event::Key {
            key: egui::Key::Escape,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        clicker.frame(vec![esc()], &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert!(outcome.is_none(), "the first Esc only closes the time menu");
        clicker.frame(Vec::new(), &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert!(
            !clicker
                .ctx()
                .data(|data| data.get_temp::<bool>(state.time_open_key()))
                .unwrap_or(false)
        );
        clicker.frame(vec![esc()], &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert_eq!(outcome, Some(GoToDateOutcome::Cancel));
    }

    #[test]
    fn a_daily_chart_uses_the_local_day_across_a_midnight_dst_change() {
        use crate::model::timezone::{ChartTimezone, with_timezone};
        let day = 86_400_000;
        let start = days_from_civil(2018, 10, 25) * day;
        let bars = bars(&(0..20).map(|index| start + index * day).collect::<Vec<_>>());
        with_timezone(ChartTimezone::SaoPaulo, || {
            let ctx = egui::Context::default();
            let mut state = GoToDateState::default();
            state.open(
                9,
                7,
                "USDBRL",
                Timeframe::DAY_1,
                Grid::Utc,
                &bars,
                None,
                &ctx,
            );
            state.single_date = "2018-11-04".to_owned();
            let input = GoToDateInput {
                timeframe: Timeframe::DAY_1,
                grid: Grid::Utc,
                bars: &bars,
            };
            assert_eq!(
                state.request(&input),
                Some(GoToDateOutcome::ApplyDate {
                    moment_ms: DateZone::Chart.instant(
                        Day {
                            year: 2018,
                            month: 11,
                            day: 4
                        },
                        0,
                        0
                    ),
                    day: Some(days_from_civil(2018, 11, 4)),
                })
            );
        });
    }

    #[test]
    fn a_weekly_chart_matches_a_date_inside_its_period() {
        let day = 86_400_000;
        let monday = days_from_civil(2026, 11, 2) * day;
        let bars = bars(
            &(0..4)
                .map(|week| monday + week * 7 * day)
                .collect::<Vec<_>>(),
        );
        let friday = days_from_civil(2026, 11, 20);
        let input = GoToDateInput {
            timeframe: Timeframe::WEEK_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        assert_eq!(
            locate_bar_by_day(&bars, Timeframe::WEEK_1, Grid::Utc, friday),
            BarLocation::Bar {
                index: 2,
                after_newest: false
            }
        );
        assert_eq!(
            range_indices_by_day(&bars, Timeframe::WEEK_1, Grid::Utc, friday, friday),
            Some((2, 2))
        );
        // Tuesday inside the newest week is not past the newest bar.
        let tuesday = days_from_civil(2026, 11, 24);
        assert_eq!(
            locate_bar_by_day(&bars, Timeframe::WEEK_1, Grid::Utc, tuesday),
            BarLocation::Bar {
                index: 3,
                after_newest: false
            }
        );
        let ctx = egui::Context::default();
        let mut state = GoToDateState::default();
        state.open(
            10,
            8,
            "BTCUSDT",
            Timeframe::WEEK_1,
            Grid::Utc,
            &bars,
            None,
            &ctx,
        );
        state.single_date = date_picker::day_text(day_of_index(tuesday));
        assert!(state.can_apply(&input));
        assert!(matches!(
            state.request(&input),
            Some(GoToDateOutcome::ApplyDate { day: Some(day), .. }) if day == tuesday
        ));
    }

    #[test]
    fn the_tabs_switch_between_date_and_custom_range() {
        use crate::ui::render_tests::Clicker;
        let hour = 3_600_000;
        let bars = bars(
            &(0..100)
                .map(|index| 1_700_000_000_000 + index * hour)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::HOUR_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
        let mut state = GoToDateState::default();
        state.open(
            11,
            9,
            "BTCUSDT",
            Timeframe::HOUR_1,
            Grid::Utc,
            &bars,
            None,
            clicker.ctx(),
        );
        let mut outcome = None;
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            });
        }
        assert_eq!(state.tab(), Tab::Date);
        clicker.click(tr!("Custom range"), &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert_eq!(state.tab(), Tab::Range);
        assert!(outcome.is_none());
    }

    #[test]
    fn escape_closes_the_calendar_before_the_sheet_and_enter_does_not_submit() {
        use crate::ui::render_tests::Clicker;
        let hour = 3_600_000;
        let bars = bars(
            &(0..100)
                .map(|index| 1_700_000_000_000 + index * hour)
                .collect::<Vec<_>>(),
        );
        let input = GoToDateInput {
            timeframe: Timeframe::HOUR_1,
            grid: Grid::Utc,
            bars: &bars,
        };
        let mut clicker = Clicker::new(Vec2::new(900.0, 800.0));
        let mut state = GoToDateState::default();
        state.open(
            2,
            6,
            "BTCUSDT",
            Timeframe::HOUR_1,
            Grid::Utc,
            &bars,
            None,
            clicker.ctx(),
        );
        let mut outcome = None;
        for _ in 0..4 {
            clicker.frame(Vec::new(), &mut |ui| {
                outcome = show(ui.ctx(), &mut state, &input);
            });
        }
        assert!(outcome.is_none());
        let key = |key| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        };
        let date_label = localized_date_label(&state.single_date);
        clicker.click(&date_label, &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert!(
            date_picker::is_open(clicker.ctx(), state.date_id()),
            "the calendar opened"
        );
        clicker.frame(vec![key(egui::Key::Enter)], &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert!(outcome.is_none(), "Return in the calendar submits nothing");
        clicker.frame(vec![key(egui::Key::Escape)], &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert!(outcome.is_none(), "the first Esc only closes the calendar");
        clicker.frame(Vec::new(), &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert!(
            !date_picker::is_open(clicker.ctx(), state.date_id()),
            "the calendar is closed"
        );
        clicker.frame(vec![key(egui::Key::Escape)], &mut |ui| {
            outcome = show(ui.ctx(), &mut state, &input);
        });
        assert_eq!(outcome, Some(GoToDateOutcome::Cancel));
    }

    #[test]
    fn month_quarter_and_year_periods_match_every_day_inside_them() {
        let day = 86_400_000;
        let make =
            |starts: &[i64]| bars(&starts.iter().map(|start| *start * day).collect::<Vec<_>>());
        let cases: [(Timeframe, i64, i64, i64, i64); 3] = [
            (
                Timeframe::MONTH_1,
                days_from_civil(2026, 1, 1),
                days_from_civil(2026, 2, 1),
                days_from_civil(2026, 1, 15),
                days_from_civil(2026, 2, 15),
            ),
            (
                Timeframe::MONTH_3,
                days_from_civil(2026, 1, 1),
                days_from_civil(2026, 4, 1),
                days_from_civil(2026, 2, 10),
                days_from_civil(2026, 4, 10),
            ),
            (
                Timeframe::YEAR_1,
                days_from_civil(2025, 1, 1),
                days_from_civil(2026, 1, 1),
                days_from_civil(2025, 6, 1),
                days_from_civil(2026, 6, 1),
            ),
        ];
        for (timeframe, first, second, inside_first, inside_second) in cases {
            let starts = [first, second, second + (second - first)];
            let bars = make(&starts);
            let (start, end) = bar_period_days(&bars[0], timeframe, Grid::Utc);
            assert_eq!((start, end), (first, second), "{timeframe:?}");
            assert_eq!(
                locate_bar_by_day(&bars, timeframe, Grid::Utc, inside_first),
                BarLocation::Bar {
                    index: 0,
                    after_newest: false
                },
                "{timeframe:?}"
            );
            assert_eq!(
                locate_bar_by_day(&bars, timeframe, Grid::Utc, inside_second),
                BarLocation::Bar {
                    index: 1,
                    after_newest: false
                },
                "{timeframe:?}"
            );
            assert_eq!(
                range_indices_by_day(&bars, timeframe, Grid::Utc, inside_first, inside_first),
                Some((0, 0)),
                "{timeframe:?}"
            );
            assert_eq!(
                range_indices_by_day(
                    &bars,
                    timeframe,
                    Grid::Utc,
                    inside_second - 1,
                    inside_second
                ),
                Some((1, 1)),
                "{timeframe:?}"
            );
        }
    }

    #[test]
    fn day_helpers_round_trip() {
        let day = Day {
            year: 2026,
            month: 12,
            day: 22,
        };
        let index = days_from_civil(day.year, day.month, day.day);
        assert_eq!(day_of_index(index), day);
        assert_eq!(
            date_picker::parse_day_text(&date_picker::day_text(day)),
            Some(day)
        );
    }
}
