//! The workspace toolbar and what its buttons ask for.

use super::alerts::AlertRequest;
use super::{ChartWorkspace, WorkspaceAction};
use crate::host::tradingview::Start;
use crate::i18n::tr;
use crate::model::ChartType;
use crate::ui::chart::settings::ChartSettingsState;
use crate::ui::workspace::layout_prompts::NamePrompt;
use crate::ui::workspace::toolbar::{self, ToolbarAction};
use degenview_market_core::{DataSource, InstrumentId, Listing, Timeframe};
use eframe::egui;

impl ChartWorkspace {
    pub(super) fn show_toolbar(
        &mut self,
        ui: &mut egui::Ui,
        ctx: &egui::Context,
    ) -> Vec<WorkspaceAction> {
        let mut actions = Vec::new();
        let active_view_id = self.layout.active_view_id();
        let layout_index = self.layout_index();
        let mut save_clicked = false;
        let mut copy_clicked = false;
        let mut rename_clicked = false;
        let mut autosave_toggled = false;
        let mut open_id: Option<u64> = None;
        let mut delete_id: Option<u64> = None;
        let layouts = &layout_index.layouts;
        let dirty = self.is_dirty();
        let autosave_on = active_view_id.is_some_and(|id| layout_index.autosave.contains(&id));
        self.follow_stored_layout();
        self.follow_shared_drawings();
        // An Autosave layout also saves drawing-only edits; the toolbar's "unsaved" state does not
        // count them, as before.
        self.tick_autosave(
            ctx,
            dirty || (autosave_on && self.drawings_dirty()),
            autosave_on,
        );
        let symbol = self
            .focused_market_chart()
            .map(super::chart::Chart::display_title);
        let hosting_note = match self.snapshot_hosting() {
            crate::host::snapshot::Hosting::Ready(_) => None,
            crate::host::snapshot::Hosting::Unavailable(reason) => Some(reason),
        };
        let snapshot_shortcut =
            |action| crate::ui::shortcut::snapshot(action).map(|shortcut| shortcut.label());
        let pinned = self
            .store
            .lock()
            .map(|store| store.pinned_timeframes_cached())
            .unwrap_or_default();
        let favorites = self
            .store
            .lock()
            .map(|store| store.favorite_timeframes_cached())
            .unwrap_or_default();
        let sources: Vec<Listing> = self
            .charts_a_pick_reaches()
            .map(|chart| InstrumentId::new(chart.source, chart.symbol.as_str()).listing())
            .collect();
        let input = toolbar::ToolbarInput {
            timeframe: self.timeframe(),
            can_pick_timeframe: self.can_pick_timeframe(),
            pinned: &pinned,
            favorites: &favorites,
            sources: &sources,
            layout_name: self.layout.active_view_name().unwrap_or(tr!("Unnamed")),
            // Autosave keeps a layout clean in the user's eyes: "(unsaved)" only shows while
            // nothing is going to save it.
            unsaved: dirty && !(autosave_on && !self.layout.autosave_failed()),
            autosave: toolbar::AutosaveState {
                available: active_view_id.is_some(),
                on: autosave_on,
                failed: self.layout.autosave_failed(),
            },
            layouts,
            active_layout: active_view_id,
            watchlist_visible: self.watchlist_pane.is_visible(),
            market_flow_visible: self.market_flow.is_visible(),
            object_tree_visible: self.object_tree_open(),
            can_list_objects: self.object_tree_open() || self.object_tree_target().is_some(),
            symbol: symbol.as_deref(),
            chart: self
                .focused_market_chart()
                .map(|chart| toolbar::ToolbarChart {
                    id: chart.id,
                    chart_type: chart.chart.effective_chart_type(chart.source),
                    source: chart.source,
                    has_volume: chart.chart.has_volume(chart.source),
                    chart_types: !chart.source.is_line_chart(),
                    settings: chart.source != DataSource::CoinMarketCap,
                    compare: self.can_compare(chart.id),
                    indicators: chart.takes_indicators(),
                }),
            can_undo: self.history.can_undo(),
            can_redo: self.history.can_redo(),
            replay_open: self.replay.is_bar_visible(),
            can_replay: self
                .charts
                .iter()
                .any(|chart| chart.is_market() && chart.source != DataSource::CoinMarketCap),
            sync_symbol: self.sync_symbol,
            snapshot: crate::ui::workspace::snapshot_menu::SnapshotMenu {
                busy: self.snapshot_busy(),
                working: self.snapshot_working(),
                hosting_unavailable: hosting_note.as_deref(),
                shortcut: &snapshot_shortcut,
            },
        };
        for action in toolbar::show(ui, &input) {
            match action {
                ToolbarAction::SetTimeframe(timeframe) => self.pick_timeframe(timeframe, ctx),
                ToolbarAction::PinTimeframe(timeframe) => {
                    self.pin_timeframe(timeframe);
                    self.pick_timeframe(timeframe, ctx);
                }
                ToolbarAction::UnpinTimeframe(timeframe) => self.unpin_timeframe(timeframe),
                ToolbarAction::ToggleFavoriteTimeframe(timeframe) => {
                    self.toggle_favorite_timeframe(timeframe);
                }
                ToolbarAction::OpenSymbolSearch => self.open_symbol_picker(),
                ToolbarAction::SaveLayout => save_clicked = true,
                ToolbarAction::CopyLayout => copy_clicked = true,
                ToolbarAction::RenameLayout => rename_clicked = true,
                ToolbarAction::ToggleAutosave => autosave_toggled = true,
                ToolbarAction::OpenLayout(id) => open_id = Some(id),
                ToolbarAction::ImportTradingView => {
                    self.open_tradingview_import(Start::Welcome, ctx)
                }
                ToolbarAction::DeleteLayout(id) => delete_id = Some(id),
                ToolbarAction::ToggleWatchlist => {
                    self.watchlist_pane.toggle();
                }
                ToolbarAction::ToggleMarketFlow => self.market_flow.toggle(),
                ToolbarAction::ToggleObjectTree => self.toggle_object_tree(),
                ToolbarAction::OpenPortfolio => actions.push(WorkspaceAction::OpenPortfolio),
                ToolbarAction::OpenPineStudio => {
                    actions.push(WorkspaceAction::OpenPineScripts);
                }
                ToolbarAction::SetChartType(chart_type) => {
                    self.set_focused_chart_type(chart_type);
                }
                ToolbarAction::ApplyGridPreset(preset) => {
                    self.apply_grid_preset(preset, ctx);
                }
                ToolbarAction::ToggleSyncSymbol => {
                    self.toggle_sync_symbol(ctx);
                }
                ToolbarAction::OpenChartSettings => self.open_focused_chart_settings(),
                ToolbarAction::ToggleReplay => self.toggle_replay(),
                ToolbarAction::CreateAlert => self.create_alert_for_focused_chart(),
                ToolbarAction::Snapshot(action) => {
                    if let Some(chart_id) = self.focused_market_chart().map(|chart| chart.id) {
                        self.begin_snapshot(ctx, chart_id, action);
                    }
                }
                ToolbarAction::SelectPortion => self.begin_portion_selection(),
                ToolbarAction::SnapshotSettings => self.snapshot.settings_requested = true,
                ToolbarAction::Undo => self.undo(ctx),
                ToolbarAction::Redo => self.redo(ctx),
                ToolbarAction::OpenIndicators => self.indicator_picker.open(),
                ToolbarAction::CompareSymbol => self.open_compare_picker(),
            }
        }

        if save_clicked {
            self.request_save(ctx);
        }
        if autosave_toggled {
            self.set_autosave(!autosave_on);
        }
        if copy_clicked {
            self.open_name_prompt(NamePrompt::Copy, ctx);
        }
        if rename_clicked {
            self.open_name_prompt(NamePrompt::Rename, ctx);
        }
        if let Some(id) = open_id {
            self.request_open_saved_view(id, ctx);
        }
        if let Some(id) = delete_id {
            self.delete_saved_view(id);
        }
        self.show_layout_sheets(ctx);
        actions
    }

    /// Turns Sync Symbol on or off, and when on, gives the other market charts of the tab the
    /// focused chart's market.
    ///
    /// Sync Symbol exists for one market shown on several charts at different timeframes, so
    /// turning it on unlinks the timeframes: a pick on one chart then stays on that chart, and
    /// every chart keeps its own timeframe when the shared market changes.
    fn toggle_sync_symbol(&mut self, ctx: &egui::Context) {
        self.sync_symbol = !self.sync_symbol;
        if self.sync_symbol && self.sync.timeframe {
            self.set_sync(
                crate::model::ChartSyncSettings {
                    timeframe: false,
                    ..self.sync
                },
                ctx,
            );
        }
        if self.sync_symbol
            && let Some(focused_id) = self.resolved_focused_id()
            && let Some(item) = self
                .charts
                .iter()
                .find(|chart| chart.id == focused_id && chart.is_market())
                .map(|chart| {
                    crate::model::watchlist::WatchlistInstrument::from_market(
                        chart.source,
                        &chart.symbol,
                        chart.chart.title().unwrap_or(&chart.symbol),
                    )
                })
        {
            self.sync_other_market_charts(focused_id, &item, ctx);
        }
    }

    /// Keeps a custom timeframe among the picker's chips (a preset or a pinned one changes
    /// nothing). A preference: a write that fails leaves the chip out.
    fn pin_timeframe(&self, timeframe: Timeframe) {
        if let Ok(store) = self.store.lock() {
            let _ = store.pin_timeframe(timeframe);
        }
    }

    fn unpin_timeframe(&self, timeframe: Timeframe) {
        if let Ok(store) = self.store.lock() {
            let _ = store.unpin_timeframe(timeframe);
        }
    }

    fn toggle_favorite_timeframe(&self, timeframe: Timeframe) {
        if let Ok(store) = self.store.lock() {
            let _ = store.toggle_favorite_timeframe(timeframe);
        }
    }

    /// Gives the focused market chart `chart_type`, and no other chart. A type its market cannot
    /// draw is refused (the menu greys those rows), as is a tab with no focused market chart.
    pub(super) fn set_focused_chart_type(&mut self, chart_type: ChartType) -> bool {
        let Some(chart_id) = self.focused_market_chart().map(|chart| chart.id) else {
            return false;
        };
        matches!(self.set_chart_type_for_mcp(chart_id, chart_type), Ok(true))
    }

    /// Starts a price alert on the focused market chart's market, as the card's bell used to. A
    /// market with no price feed (a CoinMarketCap gauge) is refused.
    pub(super) fn create_alert_for_focused_chart(&mut self) {
        if let Some(chart) = self.focused_market_chart()
            && crate::ui::supports_alerts(chart.source)
        {
            self.alerts
                .request(AlertRequest::market(Self::alert_asset(chart)));
        }
    }

    /// Opens the settings sheet of the focused market chart, as the header's title does.
    pub(super) fn open_focused_chart_settings(&mut self) {
        if let Some(chart_id) = self.focused_market_chart().map(|chart| chart.id) {
            self.settings_state = ChartSettingsState::default();
            self.settings_chart = Some(chart_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::test_support::{chart_with_drawings, empty_workspace};
    use crate::model::ChartType;
    use degenview_market_core::Timeframe;
    use eframe::egui;

    #[test]
    fn the_toolbar_chart_type_changes_the_focused_chart_alone() {
        let mut workspace = empty_workspace(1);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let second = chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        let type_of = |workspace: &super::ChartWorkspace, id: u64| {
            let chart = workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap();
            chart.chart.effective_chart_type(chart.source)
        };
        workspace.focused = Some(second);
        assert!(workspace.set_focused_chart_type(ChartType::HeikinAshi));
        assert_eq!(type_of(&workspace, second), ChartType::HeikinAshi);
        assert_eq!(type_of(&workspace, first), ChartType::Candles);
        // The same type again changes nothing.
        assert!(!workspace.set_focused_chart_type(ChartType::HeikinAshi));
    }

    #[test]
    fn pinning_and_unpinning_change_the_shared_list_and_presets_never_join_it() {
        use degenview_market_core::{TimeUnit, Timeframe};
        let workspace = empty_workspace(1);
        let pinned = |workspace: &super::ChartWorkspace| {
            workspace.store.lock().unwrap().pinned_timeframes_cached()
        };
        let custom = Timeframe::new(22, TimeUnit::Minute).unwrap();
        workspace.pin_timeframe(custom);
        workspace.pin_timeframe(Timeframe::HOUR_4);
        assert_eq!(*pinned(&workspace), [custom]);
        workspace.unpin_timeframe(custom);
        assert!(pinned(&workspace).is_empty());
    }

    #[test]
    fn starring_changes_the_shared_favorites() {
        use degenview_market_core::Timeframe;
        let workspace = empty_workspace(1);
        let favorites = |workspace: &super::ChartWorkspace| {
            workspace.store.lock().unwrap().favorite_timeframes_cached()
        };
        workspace.toggle_favorite_timeframe(Timeframe::HOUR_4);
        assert_eq!(*favorites(&workspace), [Timeframe::HOUR_4]);
        workspace.toggle_favorite_timeframe(Timeframe::HOUR_4);
        assert!(favorites(&workspace).is_empty());
    }

    #[test]
    fn the_toolbar_acts_on_nothing_without_a_focused_market_chart() {
        let mut workspace = empty_workspace(1);
        assert!(!workspace.set_focused_chart_type(ChartType::Line));
        workspace.open_focused_chart_settings();
        assert_eq!(workspace.settings_chart, None);
    }

    #[test]
    fn the_toolbar_settings_button_opens_the_focused_charts_sheet() {
        let mut workspace = empty_workspace(1);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let second = chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        workspace.focused = Some(first);
        workspace.open_focused_chart_settings();
        assert_eq!(workspace.settings_chart, Some(first));
        workspace.focused = Some(second);
        workspace.open_focused_chart_settings();
        assert_eq!(workspace.settings_chart, Some(second));
    }

    #[test]
    fn the_toolbar_alert_starts_an_alert_on_the_focused_market() {
        let mut workspace = empty_workspace(1);
        workspace.create_alert_for_focused_chart();
        assert!(
            workspace.alerts.take_request().is_none(),
            "no chart, no alert"
        );
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let second = chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        workspace.focused = Some(first);
        workspace.create_alert_for_focused_chart();
        let request = workspace.alerts.take_request().expect("a request");
        assert_eq!(request.asset.instrument.symbol, "BTCUSDT");
        workspace.focused = Some(second);
        workspace.create_alert_for_focused_chart();
        let request = workspace.alerts.take_request().expect("a request");
        assert_eq!(request.asset.instrument.symbol, "ETHUSDT");
    }

    #[test]
    fn switching_timeframe_changes_focused_chart_alone() {
        let mut workspace = empty_workspace(1);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let second = chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.set_chart_timeframe(first, Timeframe::MINUTE_15, &ctx);
        workspace.set_chart_timeframe(second, Timeframe::HOUR_1, &ctx);

        let tf_of = |workspace: &super::ChartWorkspace, id: u64| {
            workspace
                .charts
                .iter()
                .find(|c| c.id == id)
                .unwrap()
                .timeframe_in(workspace.shared_timeframe)
        };
        assert_eq!(tf_of(&workspace, first), Timeframe::MINUTE_15);
        assert_eq!(tf_of(&workspace, second), Timeframe::HOUR_1);

        workspace.focused = Some(first);
        workspace.set_chart_timeframe(first, Timeframe::HOUR_4, &ctx);

        assert_eq!(tf_of(&workspace, first), Timeframe::HOUR_4);
        assert_eq!(tf_of(&workspace, second), Timeframe::HOUR_1);
    }

    #[test]
    fn duplicate_chart_inherits_source_timeframe() {
        let mut workspace = empty_workspace(1);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.set_chart_timeframe(first, Timeframe::MINUTE_15, &ctx);

        let dup_id = workspace.duplicate_chart(first, &ctx).expect("duplicated");
        let dup_tf = workspace
            .charts
            .iter()
            .find(|c| c.id == dup_id)
            .unwrap()
            .timeframe_in(workspace.shared_timeframe);
        assert_eq!(dup_tf, Timeframe::MINUTE_15);
    }

    #[test]
    fn apply_grid_preset_duplicates_focused_chart_when_needed() {
        let mut workspace = empty_workspace(1);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.focused = Some(first);

        assert_eq!(workspace.charts.len(), 1);
        assert_eq!(workspace.columns.len(), 1);

        workspace.apply_grid_preset(crate::model::GridLayoutPreset::ThreeLeftFocus, &ctx);

        assert_eq!(workspace.charts.len(), 3);
        assert_eq!(workspace.columns.len(), 2);
        assert_eq!(workspace.columns[0].chart_ids.len(), 1);
        assert_eq!(workspace.columns[1].chart_ids.len(), 2);
        assert_eq!(workspace.columns[0].chart_ids[0], first);
    }

    #[test]
    fn apply_grid_preset_four_grid_creates_two_by_two() {
        let mut workspace = empty_workspace(1);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.focused = Some(first);

        workspace.apply_grid_preset(crate::model::GridLayoutPreset::FourGrid, &ctx);

        assert_eq!(workspace.charts.len(), 4);
        assert_eq!(workspace.columns.len(), 2);
        assert_eq!(workspace.columns[0].chart_ids.len(), 2);
        assert_eq!(workspace.columns[1].chart_ids.len(), 2);
    }

    #[test]
    fn apply_grid_preset_preserves_focus_or_falls_back_to_first() {
        let mut workspace = empty_workspace(1);
        let _first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.focused = None;

        workspace.apply_grid_preset(crate::model::GridLayoutPreset::TwoColumns, &ctx);
        assert!(workspace.focused.is_some());
    }

    #[test]
    fn apply_grid_preset_six_grid_creates_three_by_two_with_equal_weights() {
        let mut workspace = empty_workspace(1);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.focused = Some(first);

        workspace.apply_grid_preset(crate::model::GridLayoutPreset::SixGrid, &ctx);

        assert_eq!(workspace.charts.len(), 6);
        assert_eq!(workspace.columns.len(), 3);
        for col in &workspace.columns {
            assert_eq!(col.chart_ids.len(), 2);
            let row_w = workspace.row_weights.get(&col.id).expect("row weights");
            assert_eq!(row_w.len(), 2);
            assert!((row_w[0] - 0.5).abs() < 1e-5);
            assert!((row_w[1] - 0.5).abs() < 1e-5);
        }
        assert_eq!(workspace.column_weights.len(), 3);
        for w in &workspace.column_weights {
            assert!((*w - 1.0 / 3.0).abs() < 1e-5);
        }
    }

    #[test]
    fn toggle_sync_symbol_and_switch_chart_syncs_other_market_charts_preserving_timeframes() {
        let mut workspace = empty_workspace(1);
        let c1 = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let c2 = chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.charts[0].own_timeframe = Some(Timeframe::HOUR_1);
        workspace.charts[1].own_timeframe = Some(Timeframe::DAY_1);
        workspace.focused = Some(c1);

        workspace.toggle_sync_symbol(&ctx);
        assert!(workspace.sync_symbol);
        assert!(
            !workspace.sync.timeframe,
            "Sync Symbol unlinks timeframes: each chart keeps its own"
        );
        assert_eq!(workspace.charts[0].symbol, "BTCUSDT");
        assert_eq!(workspace.charts[1].symbol, "BTCUSDT");
        assert_eq!(
            workspace.charts[0].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_1
        );
        assert_eq!(
            workspace.charts[1].timeframe_in(workspace.shared_timeframe),
            Timeframe::DAY_1
        );

        let sol = crate::model::watchlist::WatchlistInstrument::from_market(
            degenview_market_core::DataSource::Binance,
            "SOLUSDT",
            "SOLUSDT",
        );
        assert!(workspace.switch_chart(c2, &sol, &ctx));
        assert_eq!(workspace.charts[0].symbol, "SOLUSDT");
        assert_eq!(workspace.charts[1].symbol, "SOLUSDT");
        assert_eq!(
            workspace.charts[0].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_1
        );
        assert_eq!(
            workspace.charts[1].timeframe_in(workspace.shared_timeframe),
            Timeframe::DAY_1
        );
    }

    #[test]
    fn sync_symbol_keeps_timeframes_independent_when_a_pick_changes_one_chart() {
        let mut workspace = empty_workspace(1);
        let _c1 = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let _c2 = chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.toggle_sync_symbol(&ctx);
        assert!(!workspace.sync.timeframe);

        // A pick on the focused chart stays on it; the other chart keeps the shared timeframe.
        workspace.focus_chart(workspace.charts[0].id);
        assert!(workspace.apply_timeframe(Timeframe::HOUR_4, &ctx));
        assert_eq!(
            workspace.charts[0].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_4
        );
        assert_ne!(
            workspace.charts[1].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_4
        );

        // Changing the shared market keeps both timeframes as they are.
        let sol = crate::model::watchlist::WatchlistInstrument::from_market(
            degenview_market_core::DataSource::Binance,
            "SOLUSDT",
            "SOLUSDT",
        );
        let c1 = workspace.charts[0].id;
        assert!(workspace.switch_chart(c1, &sol, &ctx));
        assert_eq!(workspace.charts[0].symbol, "SOLUSDT");
        assert_eq!(workspace.charts[1].symbol, "SOLUSDT");
        assert_eq!(
            workspace.charts[0].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_4
        );
        assert_ne!(
            workspace.charts[1].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_4
        );
    }

    #[test]
    fn switch_chart_syncs_other_market_charts_preserving_individual_timeframes_and_focus() {
        let mut workspace = empty_workspace(1);
        let c1 = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let c2 = chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        let _c3 = chart_with_drawings(&mut workspace, "SOLUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.charts[0].own_timeframe = Some(Timeframe::HOUR_1);
        workspace.charts[1].own_timeframe = Some(Timeframe::HOUR_4);
        workspace.charts[2].own_timeframe = Some(Timeframe::DAY_1);
        workspace.focused = Some(c1);
        workspace.sync_symbol = true;

        let xrp = crate::model::watchlist::WatchlistInstrument::from_market(
            degenview_market_core::DataSource::Binance,
            "XRPUSDT",
            "XRPUSDT",
        );
        // Switch on Chart 1
        assert!(workspace.switch_chart(c1, &xrp, &ctx));
        assert_eq!(workspace.charts[0].symbol, "XRPUSDT");
        assert_eq!(workspace.charts[1].symbol, "XRPUSDT");
        assert_eq!(workspace.charts[2].symbol, "XRPUSDT");
        assert_eq!(
            workspace.charts[0].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_1
        );
        assert_eq!(
            workspace.charts[1].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_4
        );
        assert_eq!(
            workspace.charts[2].timeframe_in(workspace.shared_timeframe),
            Timeframe::DAY_1
        );
        assert_eq!(workspace.focused, Some(c1));
        assert_eq!(workspace.timeframe(), Timeframe::HOUR_1);

        let doge = crate::model::watchlist::WatchlistInstrument::from_market(
            degenview_market_core::DataSource::Binance,
            "DOGEUSDT",
            "DOGEUSDT",
        );
        // Switch on Chart 2
        assert!(workspace.switch_chart(c2, &doge, &ctx));
        assert_eq!(workspace.charts[0].symbol, "DOGEUSDT");
        assert_eq!(workspace.charts[1].symbol, "DOGEUSDT");
        assert_eq!(workspace.charts[2].symbol, "DOGEUSDT");
        assert_eq!(
            workspace.charts[0].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_1
        );
        assert_eq!(
            workspace.charts[1].timeframe_in(workspace.shared_timeframe),
            Timeframe::HOUR_4
        );
        assert_eq!(
            workspace.charts[2].timeframe_in(workspace.shared_timeframe),
            Timeframe::DAY_1
        );
        assert_eq!(workspace.focused, Some(c2));
        assert_eq!(workspace.timeframe(), Timeframe::HOUR_4);
    }

    #[test]
    fn persisted_workspace_sync_symbol_defaults_false_and_roundtrips() {
        let workspace = empty_workspace(1);
        let mut value = serde_json::to_value(workspace.persisted()).expect("serialize");
        value.as_object_mut().expect("object").remove("sync_symbol");
        let legacy: crate::workspace::PersistedWorkspace =
            serde_json::from_value(value).expect("deserialize legacy");
        assert!(!legacy.sync_symbol);

        let mut workspace = empty_workspace(1);
        workspace.sync_symbol = true;
        let roundtrip: crate::workspace::PersistedWorkspace =
            serde_json::from_value(serde_json::to_value(workspace.persisted()).expect("serialize"))
                .expect("deserialize");
        assert!(roundtrip.sync_symbol);
    }

    #[test]
    fn apply_grid_preset_single_removes_other_charts_and_restores_single_column() {
        let mut workspace = empty_workspace(1);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let ctx = egui::Context::default();
        workspace.focused = Some(first);

        workspace.apply_grid_preset(crate::model::GridLayoutPreset::FourGrid, &ctx);
        assert_eq!(workspace.charts.len(), 4);
        assert_eq!(workspace.columns.len(), 2);

        let second = workspace.charts[1].id;
        workspace.focused = Some(second);

        workspace.apply_grid_preset(crate::model::GridLayoutPreset::Single, &ctx);
        assert_eq!(workspace.charts.len(), 1);
        assert_eq!(workspace.charts[0].id, second);
        assert_eq!(workspace.columns.len(), 1);
        assert_eq!(workspace.columns[0].chart_ids, vec![second]);
        assert_eq!(workspace.focused, Some(second));
    }
}
