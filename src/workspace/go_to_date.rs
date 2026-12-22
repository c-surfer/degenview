//! The workspace's side of "Go to date": opening the sheet with the focused chart's drawn bars,
//! applying a chosen date or range to the chart, and the notices when the history does not cover
//! the choice.

use super::ChartWorkspace;
use super::chart::displayed_candles;
use crate::i18n::tr;
use crate::model::ChartType;
use crate::ui::Scrolled;
use crate::ui::workspace::go_to_date::{
    self, BarLocation, GoToDateInput, GoToDateOutcome, bar_period_days, locate_bar,
    locate_bar_by_day, range_indices, range_indices_by_day,
};
use degenview_market_core::market::bucket::Grid;
use degenview_market_core::{DataSource, Kline, Timeframe};
use eframe::egui;

/// What the chart's candles looked like when the cached bars were built, so live updates rebuild
/// them without cloning the drawn series every frame.
#[derive(Clone, Debug, PartialEq)]
struct CandleKey {
    len: usize,
    first_open: Option<i64>,
    last_open: Option<i64>,
    last_close_time: Option<i64>,
    last_ohlcv: Option<[u64; 5]>,
    data_ms: Option<i64>,
}

#[derive(Clone, Debug, PartialEq)]
struct GoToDateKey {
    chart_id: u64,
    symbol: String,
    source: DataSource,
    timeframe: Timeframe,
    grid: Grid,
    replay_cut: Option<i64>,
    chart_type: ChartType,
    candles: CandleKey,
}

/// The bars the sheet reads, cached while it is open.
pub(super) struct GoToDateBars {
    key: GoToDateKey,
    bars: Vec<Kline>,
}

impl ChartWorkspace {
    /// Opens the sheet for the focused market chart, seeding it from the bars the chart draws
    /// (constructed bars included, after any replay cut).
    pub(crate) fn open_go_to_date(&mut self, ctx: &egui::Context) {
        let Some(chart_id) = self.focused_market_chart().map(|chart| chart.id) else {
            return;
        };
        let symbol = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .map(|chart| chart.symbol.clone())
            .unwrap_or_default();
        let Some(index) = self.charts.iter().position(|chart| chart.id == chart_id) else {
            return;
        };
        let Some(key) = self.refresh_go_to_date_bars(index) else {
            return;
        };
        let Some(cache) = self.go_to_date_bars.as_ref() else {
            return;
        };
        let visible = self.charts[index].chart.visible_open_range(&cache.bars);
        self.go_to_date.open(
            self.id,
            chart_id,
            &symbol,
            key.timeframe,
            key.grid,
            &cache.bars,
            visible,
            ctx,
        );
    }

    /// Draws the sheet while it is open and applies what it asked for.
    pub(super) fn show_go_to_date(&mut self, ctx: &egui::Context) {
        if !self.go_to_date.is_open() {
            return;
        }
        let shared = self.shared_timeframe;
        let Some(chart) = self.focused_market_chart() else {
            self.close_go_to_date(ctx);
            return;
        };
        let chart_id = chart.id;
        let symbol = chart.symbol.clone();
        let timeframe = chart.timeframe_in(shared);
        if !self.go_to_date.matches_target(chart_id, &symbol, timeframe) {
            self.close_go_to_date(ctx);
            return;
        }
        let Some(index) = self.charts.iter().position(|chart| chart.id == chart_id) else {
            self.close_go_to_date(ctx);
            return;
        };
        if self.refresh_go_to_date_bars(index).is_none() {
            self.close_go_to_date(ctx);
            return;
        }
        let outcome = {
            let cache = self.go_to_date_bars.as_ref();
            let Some(cache) = cache else {
                self.close_go_to_date(ctx);
                return;
            };
            let input = GoToDateInput {
                timeframe: cache.key.timeframe,
                grid: cache.key.grid,
                bars: &cache.bars,
            };
            go_to_date::show(ctx, &mut self.go_to_date, &input)
        };
        match outcome {
            Some(GoToDateOutcome::ApplyDate { moment_ms, day }) => {
                self.apply_go_to_date_date(moment_ms, day, ctx);
            }
            Some(GoToDateOutcome::ApplyRange {
                from_ms,
                to_ms,
                from_day,
                to_day,
            }) => {
                self.apply_go_to_date_range(from_ms, to_ms, from_day, to_day, ctx);
            }
            Some(GoToDateOutcome::Cancel) => self.close_go_to_date(ctx),
            None => {}
        }
    }

    fn close_go_to_date(&mut self, ctx: &egui::Context) {
        self.go_to_date.close(ctx);
        self.go_to_date_bars = None;
    }

    /// The current identity and candle fingerprint of chart `index`.
    fn go_to_date_key(&self, index: usize) -> Option<GoToDateKey> {
        let chart = self.charts.get(index)?;
        let shared = self.shared_timeframe;
        let cut = self.replay.cut_for(chart, shared);
        let timeframe = chart.timeframe_in(shared);
        let grid = chart.grid();
        let chart_type = chart.chart.effective_chart_type(chart.source);
        let candles = &chart.candles;
        let last = candles.last();
        let key = GoToDateKey {
            chart_id: chart.id,
            symbol: chart.symbol.clone(),
            source: chart.source,
            timeframe,
            grid,
            replay_cut: cut,
            chart_type,
            candles: CandleKey {
                len: candles.len(),
                first_open: candles.first().map(|bar| bar.open_time),
                last_open: last.map(|bar| bar.open_time),
                last_close_time: last.map(|bar| bar.close_time),
                last_ohlcv: last.map(|bar| {
                    [
                        bar.open.to_bits(),
                        bar.high.to_bits(),
                        bar.low.to_bits(),
                        bar.close.to_bits(),
                        bar.volume.to_bits(),
                    ]
                }),
                data_ms: chart.last_data_ms,
            },
        };
        Some(key)
    }

    /// Builds the drawn bars for chart `index` when they are missing or the chart's data changed.
    fn refresh_go_to_date_bars(&mut self, index: usize) -> Option<GoToDateKey> {
        let key = self.go_to_date_key(index)?;
        if self
            .go_to_date_bars
            .as_ref()
            .is_some_and(|cache| cache.key == key)
        {
            return Some(key);
        }
        let symbol = key.symbol.clone();
        let source = key.source;
        let cut = key.replay_cut;
        let bars = {
            let chart = self.charts.get_mut(index)?;
            let displayed = displayed_candles(&chart.candles, cut);
            chart.chart.scroll_bars(displayed, (&symbol, source))
        };
        self.go_to_date_bars = Some(GoToDateBars {
            key: key.clone(),
            bars,
        });
        Some(key)
    }

    fn apply_go_to_date_date(&mut self, moment_ms: i64, day: Option<i64>, ctx: &egui::Context) {
        let Some(chart_id) = self.focused_market_chart().map(|chart| chart.id) else {
            self.say(tr!("The chart has no bars to scroll to."), true);
            self.close_go_to_date(ctx);
            return;
        };
        let Some(index) = self.charts.iter().position(|chart| chart.id == chart_id) else {
            self.say(tr!("The chart has no bars to scroll to."), true);
            self.close_go_to_date(ctx);
            return;
        };
        self.refresh_go_to_date_bars(index);
        let Some(cache) = self.go_to_date_bars.take() else {
            self.say(tr!("The chart has no bars to scroll to."), true);
            self.close_go_to_date(ctx);
            return;
        };
        let GoToDateBars { key, bars } = cache;
        let intraday = key.timeframe.is_intraday();
        let located = if intraday {
            locate_bar(&bars, moment_ms)
        } else {
            let Some(day) = day else {
                self.say(tr!("Enter a valid date."), true);
                self.close_go_to_date(ctx);
                return;
            };
            locate_bar_by_day(&bars, key.timeframe, key.grid, day)
        };
        let mut notice: Option<(String, bool)> = None;
        {
            let chart = &mut self.charts[index];
            match located {
                BarLocation::NoBars => {
                    notice = Some((tr!("The chart has no bars to scroll to.").to_owned(), true));
                }
                BarLocation::BeforeHistory => {
                    // Asking for a moment before the oldest bar moves the view to the oldest
                    // bars and reports BeforeHistory.
                    let before = bars[0].open_time.saturating_sub(1);
                    match chart.chart.scroll_to_time(before, &bars) {
                        Scrolled::Done | Scrolled::BeforeHistory => {
                            notice = Some((
                                tr!("Selected date is before the loaded history; showing the oldest bar.")
                                    .to_owned(),
                                false,
                            ));
                        }
                        Scrolled::NoBars => {
                            notice =
                                Some((tr!("The chart has no bars to scroll to.").to_owned(), true));
                        }
                    }
                }
                BarLocation::Bar {
                    index: bar_index,
                    after_newest,
                } => {
                    let target = if intraday {
                        moment_ms
                    } else {
                        bars[bar_index].open_time
                    };
                    match chart.chart.scroll_to_time(target, &bars) {
                        Scrolled::Done => {
                            if after_newest {
                                notice = Some((
                                    tr!("Selected date is after the newest bar; showing the newest bar.")
                                        .to_owned(),
                                    false,
                                ));
                            }
                        }
                        Scrolled::BeforeHistory => {
                            notice = Some((
                                tr!("Selected date is before the loaded history; showing the oldest bar.")
                                    .to_owned(),
                                false,
                            ));
                        }
                        Scrolled::NoBars => {
                            notice =
                                Some((tr!("The chart has no bars to scroll to.").to_owned(), true));
                        }
                    }
                }
            }
        }
        if let Some((text, error)) = notice {
            self.say(text, error);
        }
        self.close_go_to_date(ctx);
    }

    fn apply_go_to_date_range(
        &mut self,
        from_ms: i64,
        to_ms: i64,
        from_day: Option<i64>,
        to_day: Option<i64>,
        ctx: &egui::Context,
    ) {
        let Some(chart_id) = self.focused_market_chart().map(|chart| chart.id) else {
            self.say(tr!("No bars in this range."), true);
            self.close_go_to_date(ctx);
            return;
        };
        let Some(index) = self.charts.iter().position(|chart| chart.id == chart_id) else {
            self.say(tr!("No bars in this range."), true);
            self.close_go_to_date(ctx);
            return;
        };
        self.refresh_go_to_date_bars(index);
        let Some(cache) = self.go_to_date_bars.take() else {
            self.say(tr!("No bars in this range."), true);
            self.close_go_to_date(ctx);
            return;
        };
        let GoToDateBars { key, bars } = cache;
        let intraday = key.timeframe.is_intraday();
        let matched = if intraday {
            range_indices(&bars, from_ms, to_ms)
        } else {
            let (Some(from_day), Some(to_day)) = (from_day, to_day) else {
                self.say(tr!("No bars in this range."), true);
                self.close_go_to_date(ctx);
                return;
            };
            range_indices_by_day(&bars, key.timeframe, key.grid, from_day, to_day)
        };
        let Some((first, last)) = matched else {
            self.say(tr!("No bars in this range."), true);
            self.close_go_to_date(ctx);
            return;
        };
        let (before_history, after_newest) = if intraday {
            let last_bar = &bars[bars.len() - 1];
            (from_ms < bars[0].open_time, to_ms > last_bar.close_time)
        } else {
            let (Some(from_day), Some(to_day)) = (from_day, to_day) else {
                self.say(tr!("No bars in this range."), true);
                self.close_go_to_date(ctx);
                return;
            };
            let first_start = bar_period_days(&bars[0], key.timeframe, key.grid).0;
            let last_end = bar_period_days(&bars[bars.len() - 1], key.timeframe, key.grid).1;
            (from_day < first_start, to_day >= last_end)
        };
        let from = bars[first].open_time;
        let to = bars[last].open_time;
        let mut notice: Option<(String, bool)> = None;
        {
            let chart = &mut self.charts[index];
            match chart.chart.scroll_to_range(from, to, &bars) {
                Scrolled::Done => {
                    if before_history || after_newest {
                        notice = Some((
                            tr!("The range was trimmed to the loaded bars.").to_owned(),
                            false,
                        ));
                    }
                }
                Scrolled::BeforeHistory | Scrolled::NoBars => {
                    notice = Some((tr!("No bars in this range.").to_owned(), true));
                }
            }
        }
        if let Some((text, error)) = notice {
            self.say(text, error);
        }
        self.close_go_to_date(ctx);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::ChartType;
    use crate::model::chart::kind::{SizeMethod, SizeRule};
    use crate::ui::kit::date_picker::DateZone;
    use crate::ui::workspace::go_to_date::{GoToDateState, Tab};
    use crate::workspace::test_support::{candle, empty_workspace};
    use degenview_market_core::calendar::days_from_civil;
    use degenview_market_core::{DataSource, InstrumentId};

    fn rig(times: &[i64], timeframe: Timeframe) -> (ChartWorkspace, u64) {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(11);
        let chart_id = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        let chart = workspace
            .charts
            .iter_mut()
            .find(|chart| chart.id == chart_id)
            .unwrap();
        chart.own_timeframe = Some(timeframe);
        chart.chart.set_timeframe(timeframe);
        chart.candles = times
            .iter()
            .enumerate()
            .map(|(index, open)| candle(*open, 100.0 + index as f64))
            .collect();
        (workspace, chart_id)
    }

    fn card(workspace: &ChartWorkspace, chart_id: u64) -> &crate::ui::ChartCard {
        &workspace
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .unwrap()
            .chart
    }

    fn day_index(year: i64, month: i64, day: i64) -> i64 {
        days_from_civil(year, month, day)
    }

    #[test]
    fn a_date_scrolls_to_the_bar_holding_it_and_marks_it() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..100).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        workspace.apply_go_to_date_date(25 * hour + 1_000, None, &ctx);
        assert_eq!(card(&workspace, chart_id).bar_marker(), Some(25 * hour));
        assert!(!workspace.go_to_date.is_open());
    }

    #[test]
    fn a_date_before_the_history_goes_to_the_oldest_bar_and_says_so() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..100).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        workspace.apply_go_to_date_date(-5 * hour, None, &ctx);
        let notice = workspace.context.notice.as_ref().expect("a notice");
        assert!(notice.text.contains("oldest"));
        let horizontal = card(&workspace, chart_id).horizontal();
        let (_, oldest) = horizontal.offset_limits(100);
        assert_eq!(horizontal.right_offset, oldest);
    }

    #[test]
    fn a_date_after_the_newest_bar_goes_to_the_newest_bar_and_says_so() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..100).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        workspace.apply_go_to_date_date(500 * hour, None, &ctx);
        assert_eq!(card(&workspace, chart_id).bar_marker(), Some(99 * hour));
        let notice = workspace.context.notice.as_ref().expect("a notice");
        assert!(notice.text.contains("newest"));
    }

    #[test]
    fn a_replay_cut_limits_the_bars_the_date_can_reach() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..100).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        workspace
            .replay_command(crate::model::ReplayCommand::Start {
                chart_id: Some(chart_id),
                at: crate::model::ReplayStart::At(30 * hour),
            })
            .unwrap();
        workspace.apply_go_to_date_date(80 * hour, None, &ctx);
        // The newest visible bar is the replay's bar at 30h, not the live 80h one.
        assert_eq!(card(&workspace, chart_id).bar_marker(), Some(30 * hour));
    }

    #[test]
    fn a_range_frames_every_bar_in_it() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..300).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        workspace.apply_go_to_date_range(100 * hour, 150 * hour, None, None, &ctx);
        let horizontal = card(&workspace, chart_id).horizontal();
        assert!(horizontal.visible >= 51);
        let (first, last) = card(&workspace, chart_id)
            .visible_open_range(
                &workspace
                    .charts
                    .iter()
                    .find(|chart| chart.id == chart_id)
                    .unwrap()
                    .candles,
            )
            .expect("visible range");
        assert!(first <= 100 * hour, "first visible bar {first}");
        assert!(last >= 150 * hour, "last visible bar {last}");
    }

    #[test]
    fn an_empty_range_says_so_and_leaves_the_view_alone() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..100).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        let before = card(&workspace, chart_id).horizontal();
        workspace.apply_go_to_date_range(150 * hour, 160 * hour, None, None, &ctx);
        assert_eq!(card(&workspace, chart_id).horizontal(), before);
        let notice = workspace.context.notice.as_ref().expect("a notice");
        assert!(notice.error && notice.text.contains("No bars"));
    }

    #[test]
    fn a_range_beyond_the_history_says_it_was_trimmed() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..100).map(|index| index * hour).collect();
        let (mut workspace, _chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        workspace.apply_go_to_date_range(0, 150 * hour, None, None, &ctx);
        let notice = workspace.context.notice.as_ref().expect("a notice");
        assert!(!notice.error && notice.text.contains("trimmed"));
    }

    #[test]
    fn a_daily_chart_matches_by_trading_day() {
        let day = 86_400_000;
        let times: Vec<i64> = (0..10).map(|index| index * day).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::DAY_1);
        let ctx = egui::Context::default();
        workspace.apply_go_to_date_date(4 * day, Some(4), &ctx);
        assert_eq!(card(&workspace, chart_id).bar_marker(), Some(4 * day));
        assert!(workspace.context.notice.is_none());
    }

    #[test]
    fn a_daily_range_selects_by_day_indices() {
        let day = 86_400_000;
        let times: Vec<i64> = (0..30).map(|index| index * day).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::DAY_1);
        let ctx = egui::Context::default();
        workspace.apply_go_to_date_range(10 * day, 15 * day, Some(10), Some(15), &ctx);
        let horizontal = card(&workspace, chart_id).horizontal();
        assert_eq!(
            horizontal.visible,
            crate::model::chart::viewport::MIN_VISIBLE
        );
        let (first, last) = card(&workspace, chart_id)
            .visible_open_range(
                &workspace
                    .charts
                    .iter()
                    .find(|chart| chart.id == chart_id)
                    .unwrap()
                    .candles,
            )
            .expect("visible range");
        assert!(first <= 10 * day, "first visible day {first}");
        assert!(last >= 15 * day, "last visible day {last}");
        assert!(
            workspace.context.notice.is_none(),
            "a range inside the loaded days is not trimmed"
        );
    }

    #[test]
    fn a_weekly_chart_accepts_a_date_inside_its_newest_period() {
        let day = 86_400_000;
        let monday = day_index(2026, 11, 2) * day;
        let times: Vec<i64> = (0..4).map(|week| monday + week * 7 * day).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::WEEK_1);
        let ctx = egui::Context::default();
        let friday = day_index(2026, 11, 27);
        let _ = chart_id;
        workspace.apply_go_to_date_date(friday * day, Some(friday), &ctx);
        let latest = times[3];
        assert_eq!(card(&workspace, chart_id).bar_marker(), Some(latest));
        assert!(
            workspace.context.notice.is_none(),
            "Friday is inside the newest week's bar"
        );
    }

    #[test]
    fn opening_the_sheet_uses_the_constructed_bars() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..300).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let chart = workspace
            .charts
            .iter_mut()
            .find(|chart| chart.id == chart_id)
            .unwrap();
        let style = chart.chart.chart_style_mut();
        style.chart_type = ChartType::Renko;
        style.renko.size = SizeRule {
            method: SizeMethod::Traditional,
            amount: 1.0,
            ..Default::default()
        };
        let ctx = egui::Context::default();
        workspace.open_go_to_date(&ctx);
        let cache = workspace.go_to_date_bars.as_ref().expect("cached bars");
        let drawn = {
            let chart = workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == chart_id)
                .unwrap();
            let symbol = chart.symbol.clone();
            let source = chart.source;
            chart.chart.scroll_bars(&chart.candles, (&symbol, source))
        };
        assert_ne!(cache.bars.len(), 300, "the constructed series differs");
        assert_eq!(cache.bars.len(), drawn.len());
        let newest = cache.bars.last().unwrap().open_time;
        let zone = DateZone::Chart;
        let (day, hour, minute, second) = zone.fields_seconds(newest);
        assert_eq!(
            workspace.go_to_date.single_date(),
            date_picker_day_text(day)
        );
        let expected = if second != 0 {
            format!("{hour:02}:{minute:02}:{second:02}")
        } else {
            format!("{hour:02}:{minute:02}")
        };
        assert_eq!(workspace.go_to_date.single_time(), expected);
        workspace.close_go_to_date(&ctx);
        assert!(workspace.go_to_date_bars.is_none());
    }

    fn date_picker_day_text(day: crate::ui::kit::date_picker::Day) -> String {
        crate::ui::kit::date_picker::day_text(day)
    }

    #[test]
    fn the_cached_bars_are_rebuilt_when_the_data_changes() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..50).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        workspace.open_go_to_date(&ctx);
        assert_eq!(workspace.go_to_date_bars.as_ref().unwrap().bars.len(), 50);
        workspace
            .charts
            .iter_mut()
            .find(|chart| chart.id == chart_id)
            .unwrap()
            .candles
            .push(candle(50 * hour, 200.0));
        let index = workspace
            .charts
            .iter()
            .position(|chart| chart.id == chart_id)
            .unwrap();
        workspace.refresh_go_to_date_bars(index);
        assert_eq!(workspace.go_to_date_bars.as_ref().unwrap().bars.len(), 51);
    }

    #[test]
    fn the_sheet_state_opens_on_the_date_tab_for_the_workspace() {
        let day = 86_400_000;
        let (mut workspace, _chart_id) = rig(&[day, 2 * day, 3 * day], Timeframe::DAY_1);
        let ctx = egui::Context::default();
        workspace.open_go_to_date(&ctx);
        assert!(workspace.go_to_date.is_open());
        assert_eq!(workspace.go_to_date.tab(), Tab::Date);
        assert_eq!(workspace.go_to_date.single_time(), "00:00");
        // A state of its own keeps the default closed.
        let closed = GoToDateState::default();
        assert!(!closed.is_open());
    }

    #[test]
    fn changing_the_focused_chart_closes_the_sheet() {
        let hour = 3_600_000;
        let times: Vec<i64> = (0..50).map(|index| index * hour).collect();
        let (mut workspace, chart_id) = rig(&times, Timeframe::HOUR_1);
        let ctx = egui::Context::default();
        let second = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "ETHUSDT"), &ctx)
            .chart_id;
        workspace.focus_chart(chart_id);
        workspace.open_go_to_date(&ctx);
        assert!(workspace.go_to_date.is_open());
        workspace.focus_chart(second);
        workspace.show_go_to_date(&ctx);
        assert!(!workspace.go_to_date.is_open());
        assert!(workspace.go_to_date_bars.is_none());
    }
}
