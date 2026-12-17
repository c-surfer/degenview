//! Pine scripts and built-in indicators on a chart: the views the app and MCP take, and applying, changing and removing them.

pub(in crate::workspace) mod logs;
mod scripts;
mod selection;
pub mod setup;

use super::ChartWorkspace;
use super::chart::Chart;
use super::undo::Snapshot;
use crate::host::pine::subscription::ChartFeed;
use crate::model::alert::pine::ChartKey;
use crate::model::chart::session_choice;
use crate::model::indicators::catalog::EntryKey;
use crate::model::pine::bundled::{self, BundledIndicator};
use crate::model::pine::command::{NewScript, ScriptChange, ScriptCommand};
use crate::model::pine::logs_view::SourceTarget;
use crate::model::{BuiltIn, EMA_PERIODS, IndicatorConfig, IndicatorKey};
use crate::ui::chart::settings::ChartSettingsState;
use crate::ui::pine::settings_popover::{self, PineSettingsPopover};
use crate::ui::{self};
use crate::workspace::WorkspaceAction;
use crate::workspace::pine::setup::AddOutcome;
use degenview_market_core::lock::lock;
use degenview_market_core::{InstrumentId, Timeframe};
use degenview_pine::inputs::values::InputValues;
use eframe::egui;
use std::collections::HashMap;

/// The indicator `key` names, as the chart it sits on holds it, ready to be put on another chart.
/// Built-ins carry the source chart's settings; scripts carry their inputs, style and visual order.
#[derive(Clone, Debug, PartialEq)]
pub enum SharedIndicator {
    BuiltIn {
        kind: BuiltIn,
        settings: IndicatorConfig,
    },
    Script(NewScript),
}

/// What a script alert watches on `chart`: its market, over the hours it shows. An alert armed on
/// extended hours does not run on the regular session, as one armed on 5m does not on 1h.
pub(super) fn alert_key(chart: &Chart) -> String {
    session_choice::encode(
        &InstrumentId::new(chart.source, &chart.symbol).key(),
        chart.shown_session,
    )
}

/// The focused chart's identity, read by the Pine integration (alert subscription + tick loop).
pub struct PineChartTarget {
    pub on: ChartKey,
    pub instrument: InstrumentId,
    /// What a script alert on the chart watches ([`alert_key`]).
    pub symbol_key: String,
    pub timeframe: Timeframe,
    pub construction: Option<crate::model::chart::synthetic::Construction>,
    pub instances: Vec<crate::model::pine::instance::PineInstance>,
}

/// What a chart's run of one applied Pine script produced for the script, inputs and bars the chart
/// has now. A script runs only while its chart is drawn, so a chart nobody has looked at since one
/// of those changed has none.
#[derive(Clone, Debug)]
pub struct PineRunView {
    /// The last run's failure; the chart keeps showing the previous good output meanwhile.
    pub error: Option<degenview_pine::syntax::token::Diagnostic>,
    pub bar_count: usize,
    pub is_strategy: bool,
    /// The backtest report, only when it was asked for (it can be large).
    pub strategy: Option<degenview_pine::strategy::StrategyReport>,
}

/// One Pine script applied to a chart, with the context it runs in.
#[derive(Clone, Debug)]
pub struct PineInstanceView {
    pub chart_id: u64,
    pub instrument: InstrumentId,
    pub timeframe: Timeframe,
    pub instance: crate::model::pine::instance::PineInstance,
    pub run: Option<PineRunView>,
    /// What the script lets the user restyle, whatever bars it last ran over; `None` until it has
    /// run.
    pub style_rows: Option<Vec<degenview_pine::outputs::style_overrides::StyleRow>>,
}

/// What [`ChartWorkspace::remove_indicator`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RemoveOutcome {
    Removed,
    /// It was not on the chart, so nothing changed.
    NotApplied,
}

/// What [`ChartWorkspace::apply_indicator`] did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndicatorOutcome {
    Added,
    /// Already applied; it was shown again or its EMA period changed.
    Updated,
    AlreadyApplied,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum IndicatorError {
    NoSuchChart,
    /// Any indicator on a chart that takes none (prediction markets, CoinMarketCap).
    UnsupportedOnLineChart,
    /// A period for an indicator that has none (only EMA takes one).
    NoParameters,
    /// An EMA period outside `EMA_PERIODS`.
    InvalidEmaPeriod,
}

impl ChartWorkspace {
    /// The Pine scripts applied to a chart (or just `only` instance), with each one's latest run.
    /// `None` when the chart does not exist. Cloning the strategy report is opt-in.
    pub fn pine_instance_views(
        &self,
        chart_id: u64,
        only: Option<u64>,
        with_report: bool,
    ) -> Option<Vec<PineInstanceView>> {
        let chart = self.charts.iter().find(|chart| chart.id == chart_id)?;
        let instrument = InstrumentId::new(chart.source, &chart.symbol);
        Some(
            chart
                .chart
                .pine_instances()
                .iter()
                .filter(|instance| only.is_none_or(|id| instance.id == id))
                .map(|instance| PineInstanceView {
                    chart_id,
                    instrument: instrument.clone(),
                    timeframe: chart.timeframe_in(self.shared_timeframe),
                    instance: instance.clone(),
                    run: chart
                        .chart
                        .current_pine_status(
                            instance,
                            &chart.symbol,
                            chart.source,
                            chart.timeframe_in(self.shared_timeframe),
                            &chart.candles,
                        )
                        .map(|status| PineRunView {
                            error: status.error.cloned(),
                            bar_count: status.output.bar_count,
                            is_strategy: status.output.strategy.is_some(),
                            strategy: if with_report {
                                status.output.strategy.clone()
                            } else {
                                None
                            },
                        }),
                    style_rows: chart.chart.pine_style_rows(instance.id),
                })
                .collect(),
        )
    }

    /// Whether anything a chart shows is the user's own data: its market, a market compared on
    /// it, or a series one of its scripts asked for. False for a chart that does not exist.
    pub fn shows_own_data(&self, chart_id: u64) -> bool {
        self.charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .is_some_and(|chart| {
                chart.source.reads_own_data(&chart.symbol)
                    || chart.overlays.iter().any(|overlay| {
                        let instrument = &overlay.instrument;
                        instrument.source.reads_own_data(&instrument.symbol)
                    })
                    || chart.chart.pine_reads_own_data()
            })
    }

    /// Whether any chart here [shows own data](Self::shows_own_data).
    pub fn shows_any_own_data(&self) -> bool {
        self.charts
            .iter()
            .any(|chart| self.shows_own_data(chart.id))
    }

    /// Applies a built-in indicator to a chart, as the chart's indicator menu does: it is drawn
    /// (shown again if its eye was off), and an EMA takes `ema_period`. Each indicator exists
    /// once per chart, so applying one again only updates it. Returns the chart's resulting
    /// configuration.
    pub fn apply_indicator(
        &mut self,
        chart_id: u64,
        kind: BuiltIn,
        ema_period: Option<usize>,
    ) -> Result<(IndicatorOutcome, IndicatorConfig), IndicatorError> {
        let chart = self
            .charts
            .iter_mut()
            .find(|chart| chart.id == chart_id)
            .ok_or(IndicatorError::NoSuchChart)?;
        if !chart.takes_indicators() {
            return Err(IndicatorError::UnsupportedOnLineChart);
        }
        if let Some(period) = ema_period {
            if kind != BuiltIn::Ema {
                return Err(IndicatorError::NoParameters);
            }
            if !EMA_PERIODS.contains(&period) {
                return Err(IndicatorError::InvalidEmaPeriod);
            }
        }
        let before = chart.indicators;
        kind.set_applied(&mut chart.indicators, true);
        if let Some(period) = ema_period {
            chart.indicators.ema_period = period;
        }
        let outcome = if !kind.applied(&before) {
            IndicatorOutcome::Added
        } else if chart.indicators != before {
            IndicatorOutcome::Updated
        } else {
            IndicatorOutcome::AlreadyApplied
        };
        Ok((outcome, chart.indicators))
    }

    /// Takes a built-in indicator off a chart (its chip's close button). A hidden indicator
    /// counts as applied. Returns the chart's resulting configuration.
    pub fn remove_indicator(
        &mut self,
        chart_id: u64,
        kind: BuiltIn,
    ) -> Result<(RemoveOutcome, IndicatorConfig), IndicatorError> {
        let chart = self
            .charts
            .iter_mut()
            .find(|chart| chart.id == chart_id)
            .ok_or(IndicatorError::NoSuchChart)?;
        if !kind.applied(&chart.indicators) {
            return Ok((RemoveOutcome::NotApplied, chart.indicators));
        }
        kind.set_applied(&mut chart.indicators, false);
        Ok((RemoveOutcome::Removed, chart.indicators))
    }

    /// Applies a bundled indicator the way a built-in one is applied: once per chart, shown again
    /// if its eye was off. An undoable step.
    pub fn apply_bundled_indicator(
        &mut self,
        chart_id: u64,
        indicator: &'static BundledIndicator,
    ) -> Result<IndicatorOutcome, IndicatorError> {
        let chart = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .ok_or(IndicatorError::NoSuchChart)?;
        if !chart.takes_indicators() {
            return Err(IndicatorError::UnsupportedOnLineChart);
        }
        let script_id = bundled::script_id(indicator);
        // The picker may have added it more than once: it is on the chart when any copy is drawn.
        let copies: Vec<(u64, bool)> = chart
            .chart
            .pine_instances()
            .iter()
            .filter(|instance| instance.script_id.as_deref() == Some(script_id.as_str()))
            .map(|instance| (instance.id, instance.visible))
            .collect();
        if copies.iter().any(|(_, visible)| *visible) {
            return Ok(IndicatorOutcome::AlreadyApplied);
        }
        match copies.first() {
            Some((instance, _)) => {
                self.edit_script(chart_id, &ScriptCommand::show(*instance, true));
                Ok(IndicatorOutcome::Updated)
            }
            None => self
                .insert_script(chart_id, bundled_script(indicator))
                .map(|_| IndicatorOutcome::Added)
                .ok_or(IndicatorError::NoSuchChart),
        }
    }

    /// Takes every copy of a bundled indicator off a chart, as one undo step. A hidden copy
    /// counts as on the chart.
    pub fn remove_bundled_indicator(
        &mut self,
        chart_id: u64,
        indicator: &'static BundledIndicator,
    ) -> Result<RemoveOutcome, IndicatorError> {
        let chart = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .ok_or(IndicatorError::NoSuchChart)?;
        let script_id = bundled::script_id(indicator);
        let copies: Vec<u64> = chart
            .chart
            .pine_instances()
            .iter()
            .filter(|instance| instance.script_id.as_deref() == Some(script_id.as_str()))
            .map(|instance| instance.id)
            .collect();
        if copies.is_empty() {
            return Ok(RemoveOutcome::NotApplied);
        }
        let before = Snapshot::scripts_of(chart);
        self.history.record(chart_id, before);
        if let Some(chart) = self.charts.iter_mut().find(|chart| chart.id == chart_id) {
            for instance in copies {
                chart.chart.remove_pine_instance(instance);
            }
        }
        Ok(RemoveOutcome::Removed)
    }

    /// Puts what a person just added first among the indicator picker's recents.
    pub(in crate::workspace) fn used_indicator(&self, key: &EntryKey) {
        if let Ok(store) = self.store.lock() {
            let _ = store.record_recent_indicator(key);
        }
    }

    /// The chart the indicator picker adds to: the focused market chart, with what is already on
    /// it. `None` when the focused chart is a portfolio card.
    pub fn indicator_target(&self) -> Option<ui::chart::indicator_host::Target> {
        let id = self.resolved_focused_id()?;
        let chart = self
            .charts
            .iter()
            .find(|chart| chart.id == id && chart.is_market())?;
        Some(ui::chart::indicator_host::Target {
            config: chart.indicators,
            source: chart.source,
            on_chart: chart
                .chart
                .pine_instances()
                .iter()
                .filter_map(|instance| instance.script_id.clone())
                .collect(),
        })
    }

    /// Does what a chart's indicator chips, menus or the indicator picker asked for on
    /// `chart_id`: every action there is, so none can be dropped on the way. Returns whether the
    /// chart's indicators or scripts were added, taken off or changed, or points are being asked.
    pub fn apply_indicator_action(
        &mut self,
        chart_id: u64,
        action: &ui::chart::indicator_action::Action,
    ) -> bool {
        use ui::chart::indicator_action::Action;
        // A chart that takes no indicators (a prediction market, a gauge) can still be told to
        // take one off, to clear what an older layout left on it; adding is refused.
        let takes_indicators = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .is_some_and(Chart::takes_indicators);
        match action {
            Action::Add(kind) => {
                let added = takes_indicators
                    && self.edit_built_ins(chart_id, |config| kind.set_applied(config, true));
                if added {
                    self.used_indicator(&EntryKey::Native(*kind));
                }
                added
            }
            Action::Remove(kind) => {
                self.edit_built_ins(chart_id, |config| kind.set_applied(config, false))
            }
            Action::AddScript(_) | Action::AddBundled(_) if !takes_indicators => false,
            Action::AddScript(script) => {
                let script = NewScript::new(Some(script.id.clone()), &script.name, &script.source);
                self.add_script(chart_id, script) != AddOutcome::Refused
            }
            Action::AddBundled(indicator) => {
                self.add_script(chart_id, bundled_script(indicator)) != AddOutcome::Refused
            }
            Action::AddToTheseCharts(key) => self.add_indicator_to_these_charts(chart_id, *key),
            Action::RemoveScript(id) => {
                self.cancel_pending_script(chart_id, *id)
                    || self
                        .edit_script(chart_id, &ScriptCommand::Remove(*id))
                        .is_some()
            }
            Action::ToggleVisible(IndicatorKey::Script(id)) => {
                self.toggle_script(chart_id, *id);
                true
            }
            Action::ToggleVisible(IndicatorKey::BuiltIn(kind)) => {
                self.edit_built_ins(chart_id, |config| kind.toggle_visible(config))
            }
            Action::EmaPeriod(period) => {
                self.edit_built_ins(chart_id, |config| config.ema_period = *period)
            }
            Action::OpenIndicatorSettings => {
                self.settings_state = ChartSettingsState::default();
                self.settings_chart = Some(chart_id);
                false
            }
            Action::ConfigureScript(id, anchor) => {
                self.toggle_script_popover(chart_id, *id, *anchor);
                false
            }
            Action::OpenSource(id) => {
                self.open_instance_source(chart_id, *id);
                false
            }
            Action::Select(kind) => {
                self.select_indicator(chart_id, *kind);
                false
            }
            Action::ConfigureOverlay(id, anchor) => {
                self.toggle_overlay_popover(chart_id, *id, *anchor);
                false
            }
            Action::Overlay(command) => {
                self.apply_overlay_command(chart_id, *command);
                true
            }
            Action::OverlayToPane(id) => self.move_overlay_to_pane(chart_id, *id),
        }
    }

    /// Adds the indicator `key` names, as the chart it sits on holds it, to every other visible
    /// chart of this tab that takes indicators and does not already show it. A chart that lacks it
    /// gets a copy with the source's settings; one that has it hidden (its eye off) gets it shown
    /// again, keeping its own settings and place. A chart that already shows it is left alone.
    /// Each chart is a step of its own, as adding or showing one there is; the source chart is not
    /// touched.
    fn add_indicator_to_these_charts(&mut self, chart_id: u64, key: IndicatorKey) -> bool {
        match key {
            IndicatorKey::BuiltIn(kind) => self.add_built_in_to_all_charts(chart_id, kind),
            IndicatorKey::Script(instance) => self
                .script_on_chart(chart_id, instance)
                .is_some_and(|script| self.add_script_to_all_charts(chart_id, script)),
        }
    }

    /// The indicator `key` names on `chart_id`, as another chart would get it: a built-in carries
    /// the chart's settings; a script its inputs, style and visual order.
    pub(crate) fn shared_indicator(
        &self,
        chart_id: u64,
        key: IndicatorKey,
    ) -> Option<SharedIndicator> {
        let chart = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id && chart.takes_indicators())?;
        match key {
            IndicatorKey::BuiltIn(kind) => {
                kind.applied(&chart.indicators)
                    .then_some(SharedIndicator::BuiltIn {
                        kind,
                        settings: chart.indicators,
                    })
            }
            IndicatorKey::Script(instance) => chart
                .chart
                .pine_instances()
                .iter()
                .find(|candidate| candidate.id == instance)
                .map(|instance| SharedIndicator::Script(shared_script(instance))),
        }
    }

    /// How the menu marks the two "Add ... charts" entries for `key` on `chart_id`: `None` when
    /// the chart carries no shareable copy; otherwise `(these, all)`, where `these` is true when
    /// every other visible chart of this tab already shows it and `all` when every other chart of
    /// this tab that takes indicators, hidden cards included, already shows it. A scope with no
    /// target charts is not marked.
    pub(in crate::workspace) fn indicator_sharing_state(
        &self,
        chart_id: u64,
        key: IndicatorKey,
    ) -> Option<(bool, bool)> {
        let shared = self.shared_indicator(chart_id, key)?;
        let visible = self.visible_indicator_targets(chart_id);
        let these = !visible.is_empty() && !self.can_add_indicator_to_these_charts(chart_id, key);
        let all: Vec<u64> = self
            .charts
            .iter()
            .filter(|chart| chart.id != chart_id && chart.takes_indicators())
            .map(|chart| chart.id)
            .collect();
        let all_checked = !all.is_empty()
            && all.iter().all(|&target| match &shared {
                SharedIndicator::BuiltIn { kind, .. } => self.chart_shows_built_in(target, *kind),
                SharedIndicator::Script(script) => self.chart_shows_script(target, script),
            });
        Some((these, all_checked))
    }

    /// Adds an indicator shared from another chart (or this tab's own) to every other chart of
    /// this workspace that takes indicators, hidden cards included. `exclude` is the source
    /// chart, which is left as it is. Every target gets its own undo step.
    pub(crate) fn add_shared_indicator(
        &mut self,
        indicator: &SharedIndicator,
        exclude: Option<u64>,
    ) -> bool {
        let targets: Vec<u64> = self
            .charts
            .iter()
            .filter(|chart| Some(chart.id) != exclude && chart.takes_indicators())
            .map(|chart| chart.id)
            .collect();
        match indicator {
            SharedIndicator::BuiltIn { kind, settings } => {
                self.add_built_in_to_targets(*kind, settings, targets)
            }
            SharedIndicator::Script(script) => self.add_script_to_targets(script.clone(), targets),
        }
    }

    /// Whether the legend row's menu has anywhere to put the indicator among this tab's visible
    /// charts: a visible chart that takes indicators and does not already show it — it lacks it,
    /// or has it hidden with its eye off.
    pub(in crate::workspace) fn can_add_indicator_to_these_charts(
        &self,
        chart_id: u64,
        key: IndicatorKey,
    ) -> bool {
        let targets = self.visible_indicator_targets(chart_id);
        match key {
            IndicatorKey::BuiltIn(kind) => targets
                .into_iter()
                .any(|target| !self.chart_shows_built_in(target, kind)),
            IndicatorKey::Script(instance) => {
                self.script_on_chart(chart_id, instance)
                    .is_some_and(|script| {
                        targets
                            .into_iter()
                            .any(|target| !self.chart_shows_script(target, &script))
                    })
            }
        }
    }

    /// The script an instance on `chart_id` is, as another chart would get it.
    fn script_on_chart(&self, chart_id: u64, instance: u64) -> Option<NewScript> {
        self.charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .and_then(|chart| {
                chart
                    .chart
                    .pine_instances()
                    .iter()
                    .find(|candidate| candidate.id == instance)
            })
            .map(shared_script)
    }

    /// The visible charts of the tab, other than `chart_id`, that take indicators: hidden charts
    /// and portfolio cards are not drawn, so the "these charts" action leaves them as they are.
    fn visible_indicator_targets(&self, chart_id: u64) -> Vec<u64> {
        self.charts
            .iter()
            .filter(|chart| chart.id != chart_id && !chart.hidden && chart.takes_indicators())
            .map(|chart| chart.id)
            .collect()
    }

    /// Whether a chart already shows the built-in indicator: applied and not hidden.
    fn chart_shows_built_in(&self, chart_id: u64, kind: BuiltIn) -> bool {
        self.charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .is_some_and(|chart| kind.applied(&chart.indicators) && !kind.hidden(&chart.indicators))
    }

    /// Whether the built-in indicator is on a chart with its eye off.
    fn chart_has_hidden_built_in(&self, chart_id: u64, kind: BuiltIn) -> bool {
        self.charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .is_some_and(|chart| kind.applied(&chart.indicators) && kind.hidden(&chart.indicators))
    }

    /// Whether a chart already shows the script: a matching visible copy, or a copy of it
    /// already waiting for its inputs there. A hidden copy does not count, so it can be shown
    /// again.
    fn chart_shows_script(&self, chart_id: u64, script: &NewScript) -> bool {
        let visible = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .is_some_and(|chart| {
                chart
                    .chart
                    .pine_instances()
                    .iter()
                    .any(|instance| instance.visible && same_script(instance, script))
            });
        visible
            || self
                .script_setups
                .pending_scripts(chart_id)
                .any(|pending| same_script(pending, script))
    }

    /// The matching script instance on a chart that is hidden (its eye off), if any.
    fn hidden_script_copy(&self, chart_id: u64, script: &NewScript) -> Option<u64> {
        self.charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .and_then(|chart| {
                chart
                    .chart
                    .pine_instances()
                    .iter()
                    .find(|instance| !instance.visible && same_script(instance, script))
                    .map(|instance| instance.id)
            })
    }

    fn add_built_in_to_all_charts(&mut self, chart_id: u64, kind: BuiltIn) -> bool {
        let Some(settings) = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .map(|chart| chart.indicators)
        else {
            return false;
        };
        let targets = self.visible_indicator_targets(chart_id);
        self.add_built_in_to_targets(kind, &settings, targets)
    }

    fn add_built_in_to_targets(
        &mut self,
        kind: BuiltIn,
        settings: &IndicatorConfig,
        targets: Vec<u64>,
    ) -> bool {
        let mut added = false;
        for target in targets {
            if self.chart_shows_built_in(target, kind) {
                continue;
            }
            let hidden = self.chart_has_hidden_built_in(target, kind);
            if self.edit_built_ins(target, |config| {
                if !hidden {
                    kind.copy_settings(settings, config);
                }
                kind.set_applied(config, true);
            }) {
                added = true;
            }
        }
        if added {
            self.used_indicator(&EntryKey::Native(kind));
        }
        added
    }

    fn add_script_to_all_charts(&mut self, chart_id: u64, script: NewScript) -> bool {
        let targets = self.visible_indicator_targets(chart_id);
        self.add_script_to_targets(script, targets)
    }

    fn add_script_to_targets(&mut self, script: NewScript, targets: Vec<u64>) -> bool {
        let mut added = false;
        for target in targets {
            if self.chart_shows_script(target, &script) {
                continue;
            }
            if let Some(instance) = self.hidden_script_copy(target, &script) {
                if self.edit_script(target, &ScriptCommand::show(instance, true)) == Some(true) {
                    added = true;
                }
            } else if self.add_script_beside(target, script.clone()) != AddOutcome::Refused {
                added = true;
            }
        }
        added
    }

    /// Asks for the editor on the saved script an instance came from.
    fn open_instance_source(&mut self, chart_id: u64, instance_id: u64) {
        let target = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .and_then(|chart| {
                chart
                    .chart
                    .pine_instances()
                    .iter()
                    .find(|instance| instance.id == instance_id)
            })
            .and_then(|instance| {
                Some(SourceTarget {
                    script_id: Some(instance.saved_script_id()?.to_owned()),
                    library: None,
                    offset: 0,
                    // Nothing ran at this position, so an edit since is nothing to warn about.
                    ran_source: None,
                })
            });
        if let Some(target) = target {
            self.context
                .logs
                .ask(WorkspaceAction::OpenPineSource(target));
        }
    }

    /// The focused chart's identity for the Pine integration (alert subscription creation).
    pub fn focused_pine_target(&self) -> Option<PineChartTarget> {
        let id = self.resolved_focused_id()?;
        let chart = self.charts.iter().find(|chart| chart.id == id)?;
        Some(PineChartTarget {
            on: self.chart_key(chart.id),
            instrument: InstrumentId::new(chart.source, &chart.symbol),
            symbol_key: alert_key(chart),
            timeframe: chart.timeframe_in(self.shared_timeframe),
            construction: chart.chart.construction(chart.source),
            instances: chart.chart.pine_instances().to_vec(),
        })
    }

    fn chart_key(&self, chart_id: u64) -> ChartKey {
        ChartKey {
            workspace_id: self.id(),
            chart_id,
        }
    }

    /// The chart context used to verify an alert saved before independent snapshots.
    pub fn legacy_alert_charts(&self) -> Vec<ChartFeed> {
        self.charts
            .iter()
            .filter(|chart| chart.is_market() && !chart.hidden)
            .map(|chart| ChartFeed {
                on: self.chart_key(chart.id),
                symbol_key: alert_key(chart),
                timeframe: chart
                    .timeframe_in(self.shared_timeframe)
                    .interval()
                    .to_owned(),
                construction: chart.chart.construction(chart.source),
                instances: chart.chart.pine_instances().to_vec(),
            })
            .collect()
    }

    /// Puts the script settings away because something else took the chart's attention, except a
    /// docked panel: that one stays until its own close button, since it points at nothing.
    pub(in crate::workspace) fn dismiss_script_popover(&mut self) {
        if !self
            .script_popover
            .as_ref()
            .is_some_and(PineSettingsPopover::is_docked)
        {
            self.script_popover = None;
        }
    }

    /// Opens an applied script's Inputs and Style popover beside `anchor`, or puts it away when it
    /// is already up for that script.
    pub(super) fn toggle_script_popover(
        &mut self,
        chart_id: u64,
        instance_id: u64,
        anchor: egui::Rect,
    ) {
        if self
            .script_popover
            .as_ref()
            .is_some_and(|popover| popover.is_for(chart_id, instance_id))
        {
            self.script_popover = None;
            return;
        }
        // A docked panel stays docked as it moves on to another script.
        let docked = self
            .script_popover
            .as_ref()
            .is_some_and(PineSettingsPopover::is_docked);
        self.script_popover = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .and_then(|chart| {
                let instance = chart
                    .chart
                    .pine_instances()
                    .iter()
                    .find(|instance| instance.id == instance_id)?;
                let mut popover = PineSettingsPopover::open(
                    chart_id,
                    instance,
                    chart.chart.pine_style_rows(instance_id).unwrap_or_default(),
                    anchor,
                );
                {
                    let store = lock(&self.store);
                    popover.set_compact(store.script_inputs_compact());
                    popover.set_auto_apply(store.script_inputs_auto_apply());
                }
                popover.set_docked(docked);
                Some(popover)
            });
        if self.script_popover.is_some() {
            self.select_indicator(chart_id, IndicatorKey::Script(instance_id));
        }
    }

    /// Draws the script popover, if one is up and not docked, and applies what it returns.
    pub(super) fn show_script_popover(&mut self, ctx: &egui::Context) {
        // The Confirm Inputs sheet takes over: the same inputs are never edited in two places.
        if self.script_setups.dialog_open() {
            self.script_popover = None;
        }
        if self
            .script_popover
            .as_ref()
            .is_some_and(PineSettingsPopover::is_docked)
        {
            return;
        }
        self.run_script_popover(|popover| popover.show(ctx));
    }

    /// Draws the script settings as a panel beside the charts when they are docked.
    pub(super) fn show_script_dock(&mut self, ui: &mut egui::Ui) {
        if !self
            .script_popover
            .as_ref()
            .is_some_and(PineSettingsPopover::is_docked)
        {
            return;
        }
        if self.script_setups.dialog_open() {
            self.script_popover = None;
            return;
        }
        let id = egui::Id::unique(("pine_script_dock", self.id));
        self.run_script_popover(|popover| {
            egui::Panel::right(id)
                .resizable(true)
                .default_size(settings_popover::DOCK_WIDTH)
                .min_size(settings_popover::DOCK_MIN_WIDTH)
                .max_size(settings_popover::DOCK_MAX_WIDTH)
                .frame(
                    egui::Frame::new()
                        .fill(crate::ui::theme::chrome())
                        .inner_margin(egui::Margin::same(settings_popover::DOCK_PADDING)),
                )
                .show(ui, |ui| popover.show_docked(ui))
                .inner
        });
    }

    /// Takes the open script popover through one frame: `show` draws it, and what it returns is
    /// applied to the script or ends it.
    fn run_script_popover(
        &mut self,
        show: impl FnOnce(&mut PineSettingsPopover) -> settings_popover::Outcome,
    ) {
        let Some(mut popover) = self.script_popover.take() else {
            return;
        };
        let (chart_id, instance_id) = (popover.chart_id(), popover.instance_id());
        let applied = self
            .charts
            .iter()
            .find(|chart| chart.id == chart_id)
            .and_then(|chart| {
                chart
                    .chart
                    .pine_instances()
                    .iter()
                    .find(|instance| instance.id == instance_id)
            });
        let Some(applied) = applied else {
            return;
        };
        popover.follow(applied);
        let (compact, auto_apply) = (popover.is_compact(), popover.is_auto_apply());
        let outcome = show(&mut popover);
        if popover.is_compact() != compact {
            let _ = lock(&self.store).set_script_inputs_compact(popover.is_compact());
        }
        if popover.is_auto_apply() != auto_apply {
            let _ = lock(&self.store).set_script_inputs_auto_apply(popover.is_auto_apply());
        }
        match outcome {
            settings_popover::Outcome::Open => {
                self.script_popover = Some(popover);
            }
            settings_popover::Outcome::Cancel => {}
            settings_popover::Outcome::Apply { inputs, style } => {
                self.change_script(chart_id, instance_id, inputs, style);
            }
            settings_popover::Outcome::Live { inputs, style } => {
                self.script_popover = Some(popover);
                self.change_script(chart_id, instance_id, inputs, style);
            }
        }
    }

    fn change_script(
        &mut self,
        chart_id: u64,
        instance_id: u64,
        inputs: Option<InputValues>,
        style: Option<HashMap<String, String>>,
    ) {
        let change = ScriptChange {
            inputs,
            style,
            ..ScriptChange::default()
        };
        self.edit_script(chart_id, &ScriptCommand::Change(instance_id, change));
    }
}

/// A bundled indicator as a script to put on a chart.
fn bundled_script(indicator: &BundledIndicator) -> NewScript {
    NewScript::new(
        Some(bundled::script_id(indicator)),
        indicator.name.text(),
        &indicator.effective_source(),
    )
}

/// The script an applied instance stands for when it is added to another chart: a bundled
/// indicator as the app ships it now, else the saved script's identity, name and source as this
/// chart holds them. The user's inputs, style and visual order go with it; its pane layout is the
/// other chart's to choose.
fn shared_script(instance: &crate::model::pine::instance::PineInstance) -> NewScript {
    let bundled = instance
        .script_id
        .as_deref()
        .and_then(|id| id.strip_prefix(bundled::SCRIPT_ID_PREFIX))
        .and_then(bundled::find);
    let mut script = match bundled {
        Some(indicator) => bundled_script(indicator),
        None => NewScript::new(instance.script_id.clone(), &instance.name, &instance.source),
    };
    script.inputs = instance.input_values();
    script.style_overrides = instance.style_overrides.clone();
    script.visual_order = instance.visual_order;
    script
}

/// Whether an instance is the script `script` names. Two instances with saved or bundled ids are
/// the same script when the ids agree; when either has none (an unsaved one, or one MCP put on a
/// chart), the name and source decide.
fn same_script(instance: &crate::model::pine::instance::PineInstance, script: &NewScript) -> bool {
    match (&instance.script_id, &script.script_id) {
        (Some(on), Some(wanted)) => on == wanted,
        _ => instance.name == script.name && instance.source.as_ref() == script.source,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_support::empty_workspace;
    use degenview_market_core::DataSource;
    use std::collections::HashMap;

    #[test]
    fn a_script_alert_names_the_hours_its_chart_shows() {
        use degenview_market_core::market::session::SessionMode;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(7);
        let apple = InstrumentId::new(DataSource::Alpaca, "AAPL");
        workspace.add_chart_for(&apple, &ctx);
        let named = |workspace: &ChartWorkspace| -> Vec<String> {
            workspace
                .legacy_alert_charts()
                .into_iter()
                .map(|feed| feed.symbol_key)
                .collect()
        };
        assert_eq!(named(&workspace), [apple.key()]);
        workspace.charts[0].shown_session = SessionMode::Extended;
        let extended = session_choice::encode(&apple.key(), SessionMode::Extended);
        assert_ne!(extended, apple.key());
        assert_eq!(named(&workspace), [extended]);
    }

    #[test]
    fn hiding_a_built_in_and_changing_the_ema_period_are_undo_steps() {
        use crate::ui::chart::indicator_action::Action;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(7);
        let btc = InstrumentId::new(DataSource::Binance, "BTCUSDT");
        let chart = workspace.add_chart_for(&btc, &ctx).chart_id;
        let ema = IndicatorKey::BuiltIn(BuiltIn::Ema);
        workspace.apply_indicator_action(chart, &Action::Add(BuiltIn::Ema));
        let added = workspace.charts[0].indicators;
        let steps = workspace.history.steps();

        // The period it already has is no change, so no step.
        workspace.apply_indicator_action(chart, &Action::EmaPeriod(added.ema_period));
        assert_eq!(workspace.history.steps(), steps);

        workspace.apply_indicator_action(chart, &Action::ToggleVisible(ema));
        workspace.apply_indicator_action(chart, &Action::EmaPeriod(200));
        assert_eq!(workspace.history.steps(), steps + 2);

        workspace.undo(&ctx);
        assert_eq!(workspace.charts[0].indicators.ema_period, added.ema_period);
        assert!(BuiltIn::Ema.hidden(&workspace.charts[0].indicators));
        workspace.undo(&ctx);
        assert_eq!(workspace.charts[0].indicators, added);
    }

    #[test]
    fn agent_script_changes_are_undoable_and_only_real_changes_take_a_step() {
        use degenview_pine::compiler::program::InputValue;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(7);
        let btc = InstrumentId::new(DataSource::Binance, "BTCUSDT");
        let chart_id = workspace.add_chart_for(&btc, &ctx).chart_id;
        let base = workspace.history.steps();

        let inputs = HashMap::from([("len".to_owned(), InputValue::Int(50))]);
        let script = NewScript {
            inputs: inputs.clone(),
            visible: false,
            ..NewScript::new(Some("s1".into()), "SMA", "src")
        };
        assert_eq!(workspace.insert_script(999, script.clone()), None);
        let id = workspace
            .insert_script(chart_id, script)
            .expect("market chart");
        let instance = |workspace: &ChartWorkspace| {
            workspace
                .pine_instance_views(chart_id, None, false)
                .unwrap()
                .into_iter()
                .map(|view| view.instance)
                .collect::<Vec<_>>()
        };
        let applied = instance(&workspace);
        assert_eq!(applied.len(), 1);
        assert_eq!(applied[0].script_id.as_deref(), Some("s1"));
        assert!(!applied[0].visible);
        assert_eq!(applied[0].input_values(), inputs);

        // Saying what is already true is not a change, so it is not an undo step.
        let change = |id, inputs: &HashMap<String, InputValue>, visible| {
            let change = ScriptChange {
                inputs: Some(inputs.clone()),
                visible: Some(visible),
                ..ScriptChange::default()
            };
            ScriptCommand::Change(id, change)
        };
        assert_eq!(
            workspace.edit_script(chart_id, &change(id, &inputs, false)),
            Some(false)
        );
        assert_eq!(workspace.history.steps(), base + 1);
        assert_eq!(
            workspace.edit_script(chart_id, &ScriptCommand::show(99, true)),
            None
        );
        assert_eq!(
            workspace.edit_script(chart_id, &change(id, &HashMap::new(), true)),
            Some(true)
        );
        assert!(instance(&workspace)[0].visible);
        assert!(instance(&workspace)[0].inputs.is_empty());

        let remove = ScriptCommand::Remove(id);
        assert_eq!(workspace.edit_script(chart_id, &remove), Some(true));
        assert_eq!(workspace.edit_script(chart_id, &remove), None);
        assert!(instance(&workspace).is_empty());

        workspace.undo(&eframe::egui::Context::default());
        assert_eq!(instance(&workspace).len(), 1);
        workspace.undo(&eframe::egui::Context::default());
        assert!(!instance(&workspace)[0].visible);
        assert_eq!(instance(&workspace)[0].input_values(), inputs);
        workspace.undo(&eframe::egui::Context::default());
        assert!(instance(&workspace).is_empty());
    }

    #[test]
    fn mcp_chart_control_changes_timeframe_type_and_removes_charts() {
        use crate::model::ChartType;
        use degenview_market_core::Timeframe;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(5);
        let btc = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        let gecko = workspace
            .add_chart_for(&InstrumentId::new(DataSource::CoinGecko, "bitcoin"), &ctx)
            .chart_id;

        let before = workspace.timeframe();
        assert!(
            !workspace.set_timeframe_for_mcp(before, &ctx),
            "same timeframe is a no-op"
        );
        let other = if before == Timeframe::WEEK_1 {
            Timeframe::DAY_1
        } else {
            Timeframe::WEEK_1
        };
        assert!(workspace.set_timeframe_for_mcp(other, &ctx));
        assert_eq!(workspace.timeframe(), other);

        assert_eq!(
            workspace.set_chart_type_for_mcp(btc, ChartType::Renko),
            Ok(true)
        );
        assert_eq!(
            workspace.set_chart_type_for_mcp(btc, ChartType::Renko),
            Ok(false)
        );
        let summary = workspace
            .chart_summaries()
            .into_iter()
            .find(|chart| chart.id == btc)
            .unwrap();
        assert_eq!(summary.chart_type, ChartType::Renko);
        // CoinGecko reports no volume, so volume candles are refused with the reason.
        assert!(matches!(
            workspace.set_chart_type_for_mcp(gecko, ChartType::VolumeCandles),
            Err(crate::workspace::ChartTypeError::Unsupported(_))
        ));
        assert_eq!(
            workspace.set_chart_type_for_mcp(999, ChartType::Bars),
            Err(crate::workspace::ChartTypeError::NoSuchChart)
        );

        assert!(workspace.remove_market_chart(btc));
        assert!(!workspace.remove_market_chart(btc));
        assert_eq!(workspace.chart_count(), 1);
    }

    #[test]
    fn remove_indicator_takes_it_off_and_reports_when_it_was_not_there() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(5);
        let btc = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        assert_eq!(
            workspace
                .remove_indicator(btc, BuiltIn::Bollinger)
                .unwrap()
                .0,
            RemoveOutcome::NotApplied
        );
        workspace
            .apply_indicator(btc, BuiltIn::Bollinger, None)
            .unwrap();
        // A hidden indicator is still applied, so it can be removed.
        BuiltIn::Bollinger.toggle_visible(&mut workspace.charts[0].indicators);
        let (outcome, config) = workspace.remove_indicator(btc, BuiltIn::Bollinger).unwrap();
        assert_eq!(outcome, RemoveOutcome::Removed);
        assert!(!config.show_bollinger);
        assert_eq!(
            workspace
                .remove_indicator(btc, BuiltIn::Bollinger)
                .unwrap()
                .0,
            RemoveOutcome::NotApplied
        );
        assert_eq!(
            workspace.remove_indicator(999, BuiltIn::Bollinger),
            Err(IndicatorError::NoSuchChart)
        );
    }

    #[test]
    fn apply_indicator_adds_updates_and_validates() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(5);
        let btc = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;

        let (outcome, config) = workspace
            .apply_indicator(btc, BuiltIn::Bollinger, None)
            .unwrap();
        assert_eq!(outcome, IndicatorOutcome::Added);
        assert!(config.show_bollinger);
        assert_eq!(
            workspace
                .apply_indicator(btc, BuiltIn::Bollinger, None)
                .unwrap()
                .0,
            IndicatorOutcome::AlreadyApplied
        );

        // EMA: added with a period, then re-configured; an unknown period changes nothing.
        let (outcome, config) = workspace
            .apply_indicator(btc, BuiltIn::Ema, Some(50))
            .unwrap();
        assert_eq!((outcome, config.ema_period), (IndicatorOutcome::Added, 50));
        let (outcome, config) = workspace
            .apply_indicator(btc, BuiltIn::Ema, Some(200))
            .unwrap();
        assert_eq!(
            (outcome, config.ema_period),
            (IndicatorOutcome::Updated, 200)
        );
        assert_eq!(
            workspace.apply_indicator(btc, BuiltIn::Ema, Some(21)),
            Err(IndicatorError::InvalidEmaPeriod)
        );
        assert_eq!(workspace.chart_summaries()[0].indicators.ema_period, 200);

        // Only EMA takes a parameter.
        assert_eq!(
            workspace.apply_indicator(btc, BuiltIn::TrendFlips, Some(20)),
            Err(IndicatorError::NoParameters)
        );
        assert!(!workspace.chart_summaries()[0].indicators.show_trend_flips);

        // A hidden indicator is shown again by applying it.
        BuiltIn::Bollinger.toggle_visible(&mut workspace.charts[0].indicators);
        assert!(workspace.charts[0].indicators.hide_bollinger);
        assert_eq!(
            workspace
                .apply_indicator(btc, BuiltIn::Bollinger, None)
                .unwrap()
                .0,
            IndicatorOutcome::Updated
        );
        assert!(!workspace.charts[0].indicators.hide_bollinger);

        assert_eq!(
            workspace.apply_indicator(999, BuiltIn::Bollinger, None),
            Err(IndicatorError::NoSuchChart)
        );
    }

    #[test]
    fn rsi_is_the_bundled_pane_indicator_applied_once_and_shown_again() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(5);
        let btc = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        let rsi = bundled::find("rsi").unwrap();

        assert_eq!(
            workspace.remove_bundled_indicator(btc, rsi),
            Ok(RemoveOutcome::NotApplied)
        );
        assert_eq!(
            workspace.apply_bundled_indicator(btc, rsi),
            Ok(IndicatorOutcome::Added)
        );
        let chart = &workspace.charts[0];
        assert_eq!(chart.chart.pine_instances().len(), 1, "a pane, not a flag");
        assert_eq!(
            chart.chart.pine_instances()[0].script_id.as_deref(),
            Some("builtin:rsi")
        );
        assert_eq!(workspace.chart_summaries()[0].bundled_shown, ["rsi"]);
        assert_eq!(
            workspace.apply_bundled_indicator(btc, rsi),
            Ok(IndicatorOutcome::AlreadyApplied)
        );
        assert_eq!(workspace.charts[0].chart.pine_instances().len(), 1);

        // A hidden one is not drawn, still counts as on the chart, and applying shows it again.
        let instance = workspace.charts[0].chart.pine_instances()[0].id;
        workspace.charts[0].chart.set_pine_visible(instance, false);
        assert!(workspace.chart_summaries()[0].bundled_shown.is_empty());
        assert_eq!(
            workspace.apply_bundled_indicator(btc, rsi),
            Ok(IndicatorOutcome::Updated)
        );
        assert_eq!(workspace.chart_summaries()[0].bundled_shown, ["rsi"]);

        assert_eq!(
            workspace.remove_bundled_indicator(btc, rsi),
            Ok(RemoveOutcome::Removed)
        );
        assert!(workspace.charts[0].chart.pine_instances().is_empty());
        workspace.undo(&ctx);
        assert_eq!(workspace.charts[0].chart.pine_instances().len(), 1);
        assert_eq!(
            workspace.apply_bundled_indicator(999, rsi),
            Err(IndicatorError::NoSuchChart)
        );
    }

    #[test]
    fn applying_a_bundled_indicator_counts_any_visible_copy() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(5);
        let btc = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        let rsi = bundled::find("rsi").unwrap();
        // The picker adds another copy of a bundled indicator each time it is asked.
        assert!(
            workspace
                .apply_indicator_action(btc, &ui::chart::indicator_action::Action::AddBundled(rsi))
        );
        assert!(
            workspace
                .apply_indicator_action(btc, &ui::chart::indicator_action::Action::AddBundled(rsi))
        );
        let ids: Vec<u64> = workspace.charts[0]
            .chart
            .pine_instances()
            .iter()
            .map(|instance| instance.id)
            .collect();
        assert_eq!(ids.len(), 2);
        let visible = |workspace: &ChartWorkspace| -> Vec<bool> {
            workspace.charts[0]
                .chart
                .pine_instances()
                .iter()
                .map(|instance| instance.visible)
                .collect()
        };

        workspace.charts[0].chart.set_pine_visible(ids[0], false);
        assert_eq!(
            workspace.apply_bundled_indicator(btc, rsi),
            Ok(IndicatorOutcome::AlreadyApplied),
            "one is drawn: nothing to do"
        );
        assert_eq!(
            visible(&workspace),
            [false, true],
            "the hidden one stays hidden"
        );

        workspace.charts[0].chart.set_pine_visible(ids[1], false);
        assert_eq!(
            workspace.apply_bundled_indicator(btc, rsi),
            Ok(IndicatorOutcome::Updated)
        );
        assert_eq!(
            visible(&workspace),
            [true, false],
            "exactly one is shown again"
        );
        assert_eq!(workspace.charts[0].chart.pine_instances().len(), 2);
    }

    #[test]
    fn rsi_is_added_beside_the_panes_a_chart_already_has() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(5);
        let btc = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        for id in ["stochastic", "rsi", "macd"] {
            workspace
                .apply_bundled_indicator(btc, bundled::find(id).unwrap())
                .unwrap();
        }
        let ids: Vec<_> = workspace.charts[0]
            .chart
            .pine_instances()
            .iter()
            .filter_map(|instance| instance.script_id.clone())
            .collect();
        assert_eq!(ids, ["builtin:stochastic", "builtin:rsi", "builtin:macd"]);
    }

    /// A workspace restored from what `saved` holds, as a restart does.
    fn reopened(
        workspace: &ChartWorkspace,
        saved: crate::workspace::PersistedWorkspace,
        ctx: &egui::Context,
    ) -> ChartWorkspace {
        ChartWorkspace::restored(
            saved,
            workspace.watchlist.clone(),
            workspace.quote_book.clone(),
            workspace.quote_coordinator.clone(),
            workspace.store.clone(),
            ctx,
        )
    }

    #[test]
    fn a_layout_saved_with_the_old_rsi_flag_opens_with_the_rsi_pane() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(5);
        let btc = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        workspace.insert_script(
            btc,
            NewScript::new(
                Some("script".into()),
                "Mine",
                "//@version=6\nindicator(\"Mine\")\nplot(close)",
            ),
        );
        let mut saved = workspace.persisted();
        saved.charts[0].indicators.show_rsi = true;
        saved.charts[0].indicators.show_ema = true;

        let restored = reopened(&workspace, saved, &ctx);
        let chart = &restored.charts[0];
        let scripts: Vec<_> = chart
            .chart
            .pine_instances()
            .iter()
            .map(|instance| (instance.script_id.clone().unwrap(), instance.visible))
            .collect();
        assert_eq!(
            scripts,
            [
                ("script".to_owned(), true),
                ("builtin:rsi".to_owned(), true)
            ],
            "the user's script is kept and the RSI is a pane beside it"
        );
        assert!(!chart.indicators.show_rsi, "the flag is spent");
        assert!(chart.indicators.show_ema, "the other built-ins stay");

        // Saved again it holds the pane and no flag, so the next open adds nothing.
        let saved_again = restored.persisted();
        assert!(!saved_again.charts[0].indicators.show_rsi);
        let reopened_again = reopened(&restored, saved_again, &ctx);
        assert_eq!(reopened_again.charts[0].chart.pine_instances().len(), 2);

        // A flag another build wrote back beside the pane does not add a second one.
        let mut mixed = restored.persisted();
        mixed.charts[0].indicators.show_rsi = true;
        let reopened_mixed = reopened(&restored, mixed, &ctx);
        assert_eq!(reopened_mixed.charts[0].chart.pine_instances().len(), 2);
    }

    #[test]
    fn an_rsi_hidden_with_its_eye_opens_as_a_hidden_pane() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(5);
        workspace.add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx);
        let mut saved = workspace.persisted();
        saved.charts[0].indicators.show_rsi = true;
        saved.charts[0].indicators.hide_rsi = true;

        let restored = reopened(&workspace, saved, &ctx);
        let instances = restored.charts[0].chart.pine_instances();
        assert_eq!(instances.len(), 1);
        assert!(!instances[0].visible);
        assert!(!restored.charts[0].indicators.hide_rsi);
    }

    #[test]
    fn a_line_chart_takes_no_indicator() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(6);
        for (source, symbol) in [
            (DataSource::Polymarket, "some-market"),
            (DataSource::Kalshi, "some-event"),
            (DataSource::CoinMarketCap, "fear-greed"),
        ] {
            let market = workspace
                .add_chart_for(&InstrumentId::new(source, symbol), &ctx)
                .chart_id;
            for kind in BuiltIn::ALL {
                assert_eq!(
                    workspace.apply_indicator(market, kind, None),
                    Err(IndicatorError::UnsupportedOnLineChart),
                    "{kind:?} on {source:?}"
                );
            }
            assert_eq!(
                workspace.insert_script(
                    market,
                    NewScript::new(
                        Some("s".into()),
                        "S",
                        "//@version=6\nindicator(\"S\")\nplot(close)",
                    ),
                ),
                None
            );
            assert!(!workspace.history.can_undo(), "nothing was recorded");
        }
    }

    #[test]
    fn indicators_stay_on_their_own_chart_and_persist() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(8);
        let a = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        let b = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "ETHUSDT"), &ctx)
            .chart_id;
        workspace
            .apply_indicator(a, BuiltIn::Bollinger, None)
            .unwrap();
        let persisted = workspace.persisted();
        let of = |id| {
            persisted
                .charts
                .iter()
                .find(|c| c.id == id)
                .unwrap()
                .indicators
        };
        assert!(of(a).show_bollinger);
        assert!(!of(b).show_bollinger);
    }

    #[test]
    fn only_what_a_person_added_counts_as_recently_used() {
        use crate::model::indicators::catalog::EntryKey;
        use crate::ui::chart::indicator_action::Action;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(9);
        let chart = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        let macd = crate::model::pine::bundled::find("macd").unwrap();
        let recents =
            |workspace: &ChartWorkspace| workspace.store.lock().unwrap().recent_indicators();

        // The calls the MCP tools make, and an add that is refused.
        workspace
            .apply_indicator(chart, BuiltIn::Bollinger, None)
            .unwrap();
        workspace.insert_script(
            chart,
            NewScript::new(Some("s1".into()), "One", "indicator(\"One\")\nplot(close)"),
        );
        assert!(!workspace.apply_indicator_action(999, &Action::AddBundled(macd)));
        assert!(!workspace.apply_indicator_action(999, &Action::Add(BuiltIn::Ema)));
        assert_eq!(recents(&workspace), []);

        assert!(workspace.apply_indicator_action(chart, &Action::AddBundled(macd)));
        assert!(workspace.apply_indicator_action(chart, &Action::Add(BuiltIn::Ema)));
        assert_eq!(
            recents(&workspace),
            [EntryKey::Native(BuiltIn::Ema), EntryKey::Bundled("macd")]
        );
    }

    #[test]
    fn indicator_actions_apply_to_the_chart_they_name_only() {
        use crate::ui::chart::indicator_action::Action;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(9);
        let a = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx)
            .chart_id;
        let b = workspace
            .add_chart_for(&InstrumentId::new(DataSource::Binance, "ETHUSDT"), &ctx)
            .chart_id;
        let macd = crate::model::pine::bundled::find("macd").unwrap();

        assert!(workspace.apply_indicator_action(b, &Action::AddBundled(macd)));
        let scripts = |workspace: &ChartWorkspace, id: u64| -> Vec<Option<String>> {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap()
                .chart
                .pine_instances()
                .iter()
                .map(|instance| instance.script_id.clone())
                .collect()
        };
        assert_eq!(scripts(&workspace, b), [Some("builtin:macd".to_owned())]);
        assert!(scripts(&workspace, a).is_empty());

        // A native one flips its flag, and takes it off again.
        assert!(workspace.apply_indicator_action(a, &Action::Add(BuiltIn::Bollinger)));
        assert!(workspace.charts[0].indicators.show_bollinger);
        assert!(workspace.apply_indicator_action(a, &Action::Remove(BuiltIn::Bollinger)));
        assert!(!workspace.charts[0].indicators.show_bollinger);

        // Opening a window changes nothing on the chart; neither does a missing chart.
        assert!(!workspace.apply_indicator_action(a, &Action::OpenIndicatorSettings));
        assert!(!workspace.apply_indicator_action(999, &Action::Add(BuiltIn::Bollinger)));
        assert!(!workspace.apply_indicator_action(999, &Action::AddBundled(macd)));

        // A line chart takes nothing.
        let line = workspace
            .add_chart_for(
                &InstrumentId::new(DataSource::Polymarket, "some-market"),
                &ctx,
            )
            .chart_id;
        assert!(!workspace.apply_indicator_action(line, &Action::AddBundled(macd)));
        assert!(!workspace.apply_indicator_action(line, &Action::Add(BuiltIn::Bollinger)));
        assert!(
            !workspace
                .charts
                .iter()
                .any(|c| c.id == line && c.indicators.show_bollinger)
        );
    }

    #[test]
    fn adding_an_indicator_to_all_charts_skips_hidden_charts_and_non_market_cards() {
        use crate::model::portfolio::card::{CardKind, PortfolioCard};
        use crate::ui::chart::indicator_action::Action;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(10);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let second = add(&mut workspace, "ETHUSDT");
        let third = add(&mut workspace, "SOLUSDT");
        let hidden = add(&mut workspace, "BNBUSDT");
        let card = workspace
            .add_card(PortfolioCard::new(CardKind::Value, None))
            .chart_id;
        workspace.hide_chart(hidden);
        let indicators = |workspace: &ChartWorkspace, id: u64| {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap()
                .indicators
        };

        assert!(workspace.apply_indicator_action(source, &Action::Add(BuiltIn::Bollinger)));
        let source_before = indicators(&workspace, source);
        assert!(workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::BuiltIn(BuiltIn::Bollinger)),
        ));
        assert!(BuiltIn::Bollinger.applied(&indicators(&workspace, second)));
        assert!(BuiltIn::Bollinger.applied(&indicators(&workspace, third)));
        assert!(!BuiltIn::Bollinger.applied(&indicators(&workspace, hidden)));
        assert!(!BuiltIn::Bollinger.applied(&indicators(&workspace, card)));
        assert_eq!(indicators(&workspace, source), source_before);
        // Every target already has it: nothing left to do.
        assert!(!workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::BuiltIn(BuiltIn::Bollinger)),
        ));

        // Each target's add is an undo step of its own, as adding it there would be.
        workspace.undo(&ctx);
        assert!(!BuiltIn::Bollinger.applied(&indicators(&workspace, third)));
        workspace.undo(&ctx);
        assert!(!BuiltIn::Bollinger.applied(&indicators(&workspace, second)));
        assert!(BuiltIn::Bollinger.applied(&indicators(&workspace, source)));
    }

    #[test]
    fn adding_an_ema_to_all_charts_copies_its_period_and_leaves_the_rest_alone() {
        use crate::model::portfolio::card::{CardKind, PortfolioCard};
        use crate::ui::chart::indicator_action::Action;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(11);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let second = add(&mut workspace, "ETHUSDT");
        let third = add(&mut workspace, "SOLUSDT");
        let hidden = add(&mut workspace, "BNBUSDT");
        let card = workspace
            .add_card(PortfolioCard::new(CardKind::Value, None))
            .chart_id;
        workspace.hide_chart(hidden);
        for chart in [source, second] {
            workspace.apply_indicator_action(chart, &Action::Add(BuiltIn::Ema));
        }
        workspace.apply_indicator_action(source, &Action::EmaPeriod(50));
        workspace.apply_indicator_action(second, &Action::EmaPeriod(100));
        // The source's eye is off: the copies are still applied and visible.
        BuiltIn::Ema.toggle_visible(
            &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == source)
                .unwrap()
                .indicators,
        );
        let chart = |workspace: &ChartWorkspace, id: u64| {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap()
                .indicators
        };
        let source_before = chart(&workspace, source);
        let second_before = chart(&workspace, second);
        let steps = workspace.history.steps();

        assert!(workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::BuiltIn(BuiltIn::Ema)),
        ));
        assert_eq!(chart(&workspace, source), source_before, "source unchanged");
        assert_eq!(chart(&workspace, second), second_before, "not reset");
        let copy = chart(&workspace, third);
        assert_eq!(copy.ema_period, 50, "the source's period");
        assert!(BuiltIn::Ema.applied(&copy));
        assert!(!BuiltIn::Ema.hidden(&copy), "shown, whatever its eye was");
        assert!(!BuiltIn::Ema.applied(&chart(&workspace, hidden)));
        assert!(!BuiltIn::Ema.applied(&chart(&workspace, card)));
        assert_eq!(workspace.history.steps(), steps + 1, "only the third chart");
    }

    #[test]
    fn adding_volume_to_all_charts_copies_its_colours_and_rule() {
        use crate::model::portfolio::card::{CardKind, PortfolioCard};
        use crate::ui::chart::indicator_action::Action;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(14);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let second = add(&mut workspace, "ETHUSDT");
        let third = add(&mut workspace, "SOLUSDT");
        let hidden = add(&mut workspace, "BNBUSDT");
        let card = workspace
            .add_card(PortfolioCard::new(CardKind::Value, None))
            .chart_id;
        workspace.hide_chart(hidden);
        for chart in [source, second] {
            workspace.apply_indicator_action(chart, &Action::Add(BuiltIn::Volume));
        }
        let chart = |workspace: &ChartWorkspace, id: u64| {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap()
                .indicators
        };
        let rising = [10, 20, 30, 40];
        let falling = [50, 60, 70, 80];
        {
            let config = &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == source)
                .unwrap()
                .indicators;
            config.volume_up = Some(rising);
            config.volume_down = Some(falling);
            config.volume_by_previous_close = true;
        }
        let source_before = chart(&workspace, source);
        let second_before = chart(&workspace, second);
        let steps = workspace.history.steps();

        assert!(workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::BuiltIn(BuiltIn::Volume)),
        ));
        assert_eq!(chart(&workspace, source), source_before, "source unchanged");
        assert_eq!(chart(&workspace, second), second_before, "not reset");
        let copy = chart(&workspace, third);
        assert!(BuiltIn::Volume.applied(&copy));
        assert_eq!(copy.volume_up, Some(rising));
        assert_eq!(copy.volume_down, Some(falling));
        assert!(copy.volume_by_previous_close);
        assert!(!BuiltIn::Volume.applied(&chart(&workspace, hidden)));
        assert!(!BuiltIn::Volume.applied(&chart(&workspace, card)));
        assert_eq!(workspace.history.steps(), steps + 1, "only the third chart");
    }

    #[test]
    fn a_saved_script_is_added_to_every_capable_chart_with_its_inputs_and_style() {
        use crate::model::pine::instance::VisualOrder;
        use crate::model::portfolio::card::{CardKind, PortfolioCard};
        use crate::ui::chart::indicator_action::Action;
        use degenview_pine::compiler::program::InputValue;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(12);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let second = add(&mut workspace, "ETHUSDT");
        let third = add(&mut workspace, "SOLUSDT");
        let hidden = add(&mut workspace, "BNBUSDT");
        let card = workspace
            .add_card(PortfolioCard::new(CardKind::Value, None))
            .chart_id;
        workspace.hide_chart(hidden);
        let source_code = "//@version=6\nindicator(\"Mine\")\n\
            len = input.int(14, \"Length\")\nplot(ta.sma(close, len))";
        let script = || NewScript::new(Some("mine".into()), "Mine", source_code);
        let instance = workspace.insert_script(source, script()).unwrap();
        workspace.insert_script(second, script()).unwrap();
        let inputs = InputValues::from([("len".to_owned(), InputValue::Int(7))]);
        let style = HashMap::from([("plot.0.color".to_owned(), "#FF8800".to_owned())]);
        {
            let chart = &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == source)
                .unwrap()
                .chart;
            chart.set_pine_instance_inputs(instance, &inputs);
            chart.set_pine_instance_style(instance, style.clone());
            chart.set_pine_visual_order(instance, VisualOrder::Front);
            chart.set_pine_visible(instance, false);
        }
        let scripts = |workspace: &ChartWorkspace, id: u64| -> Vec<Option<String>> {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap()
                .chart
                .pine_instances()
                .iter()
                .map(|instance| instance.script_id.clone())
                .collect()
        };

        assert!(workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::Script(instance)),
        ));
        assert_eq!(scripts(&workspace, source), [Some("mine".to_owned())]);
        assert_eq!(scripts(&workspace, second), [Some("mine".to_owned())]);
        assert_eq!(scripts(&workspace, third), [Some("mine".to_owned())]);
        assert!(scripts(&workspace, hidden).is_empty());
        assert!(scripts(&workspace, card).is_empty());
        let instance_of = |workspace: &ChartWorkspace, id: u64| {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap()
                .chart
                .pine_instances()[0]
                .clone()
        };
        let source_copy = instance_of(&workspace, source);
        assert!(!source_copy.visible, "the source's eye is off");
        assert_eq!(source_copy.input_values(), inputs);
        assert_eq!(source_copy.style_overrides, style);
        assert_eq!(source_copy.visual_order, VisualOrder::Front);
        let copy = instance_of(&workspace, third);
        assert_eq!(copy.input_values(), inputs, "not the defaults");
        assert_eq!(copy.style_overrides, style, "the source's style");
        assert_eq!(copy.visual_order, VisualOrder::Front);
        assert!(
            copy.visible,
            "a copy is shown, whatever the source's eye was"
        );
        // Running it again adds nothing.
        assert!(!workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::Script(instance)),
        ));
    }

    #[test]
    fn a_bundled_indicator_is_added_to_every_capable_chart_with_its_inputs_and_style() {
        use crate::model::pine::instance::VisualOrder;
        use crate::ui::chart::indicator_action::Action;
        use degenview_pine::compiler::program::InputValue;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(13);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let second = add(&mut workspace, "ETHUSDT");
        let third = add(&mut workspace, "SOLUSDT");
        let rsi = bundled::find("rsi").unwrap();
        assert!(workspace.apply_indicator_action(source, &Action::AddBundled(rsi)));
        assert!(workspace.apply_indicator_action(second, &Action::AddBundled(rsi)));
        let source_instance = workspace
            .charts
            .iter()
            .find(|chart| chart.id == source)
            .unwrap()
            .chart
            .pine_instances()[0]
            .id;
        let inputs = InputValues::from([
            ("length".to_owned(), InputValue::Int(7)),
            ("upperLevel".to_owned(), InputValue::Int(80)),
        ]);
        let style = HashMap::from([("plot.0.color".to_owned(), "#123456".to_owned())]);
        {
            let chart = &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == source)
                .unwrap()
                .chart;
            chart.set_pine_instance_inputs(source_instance, &inputs);
            chart.set_pine_instance_style(source_instance, style.clone());
            chart.set_pine_visual_order(source_instance, VisualOrder::Behind);
            chart.set_pine_visible(source_instance, false);
        }
        let scripts = |workspace: &ChartWorkspace, id: u64| -> Vec<Option<String>> {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap()
                .chart
                .pine_instances()
                .iter()
                .map(|instance| instance.script_id.clone())
                .collect()
        };

        assert!(workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::Script(source_instance)),
        ));
        let bundled = [Some("builtin:rsi".to_owned())];
        assert_eq!(scripts(&workspace, source), bundled);
        assert_eq!(scripts(&workspace, second), bundled);
        assert_eq!(scripts(&workspace, third), bundled);
        let copy = workspace
            .charts
            .iter()
            .find(|chart| chart.id == third)
            .unwrap()
            .chart
            .pine_instances()[0]
            .clone();
        assert_eq!(copy.input_values(), inputs, "not the defaults");
        assert_eq!(copy.style_overrides, style, "the source's style");
        assert_eq!(copy.visual_order, VisualOrder::Behind);
        assert!(copy.visible);
        let duplicate = workspace
            .charts
            .iter()
            .find(|chart| chart.id == second)
            .unwrap()
            .chart
            .pine_instances()[0]
            .clone();
        assert!(duplicate.inputs.is_empty(), "the one already there stays");
    }

    #[test]
    fn a_hidden_built_in_on_a_target_is_shown_again_and_an_absent_one_gets_a_copy() {
        use crate::ui::chart::indicator_action::Action;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(16);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let hidden_target = add(&mut workspace, "ETHUSDT");
        let shown_target = add(&mut workspace, "SOLUSDT");
        let absent_target = add(&mut workspace, "BNBUSDT");
        for chart in [source, hidden_target, shown_target] {
            workspace.apply_indicator_action(chart, &Action::Add(BuiltIn::Ema));
        }
        workspace.apply_indicator_action(source, &Action::EmaPeriod(50));
        workspace.apply_indicator_action(hidden_target, &Action::EmaPeriod(100));
        workspace.apply_indicator_action(shown_target, &Action::EmaPeriod(200));
        workspace.apply_indicator_action(
            hidden_target,
            &Action::ToggleVisible(IndicatorKey::BuiltIn(BuiltIn::Ema)),
        );
        let config = |workspace: &ChartWorkspace, id: u64| {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == id)
                .unwrap()
                .indicators
        };
        let source_before = config(&workspace, source);
        let shown_before = config(&workspace, shown_target);
        let steps = workspace.history.steps();

        assert!(
            workspace
                .can_add_indicator_to_these_charts(source, IndicatorKey::BuiltIn(BuiltIn::Ema),)
        );
        assert!(workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::BuiltIn(BuiltIn::Ema)),
        ));
        assert_eq!(
            config(&workspace, source),
            source_before,
            "source unchanged"
        );
        let shown_again = config(&workspace, hidden_target);
        assert!(BuiltIn::Ema.applied(&shown_again));
        assert!(
            !BuiltIn::Ema.hidden(&shown_again),
            "hidden target shown again"
        );
        assert_eq!(shown_again.ema_period, 100, "its own period kept");
        assert_eq!(
            config(&workspace, shown_target),
            shown_before,
            "visible target skipped"
        );
        let copy = config(&workspace, absent_target);
        assert!(BuiltIn::Ema.applied(&copy));
        assert!(!BuiltIn::Ema.hidden(&copy), "absent target added shown");
        assert_eq!(copy.ema_period, 50, "the source's period");
        assert_eq!(
            workspace.history.steps(),
            steps + 2,
            "one step for the hidden target, one for the absent one"
        );
        assert!(
            !workspace
                .can_add_indicator_to_these_charts(source, IndicatorKey::BuiltIn(BuiltIn::Ema),)
        );
        assert!(!workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::BuiltIn(BuiltIn::Ema)),
        ));

        workspace.undo(&ctx);
        assert!(!BuiltIn::Ema.applied(&config(&workspace, absent_target)));
        assert!(
            BuiltIn::Ema.applied(&config(&workspace, hidden_target))
                && !BuiltIn::Ema.hidden(&config(&workspace, hidden_target))
        );
        workspace.undo(&ctx);
        let hidden_again = config(&workspace, hidden_target);
        assert!(BuiltIn::Ema.applied(&hidden_again) && BuiltIn::Ema.hidden(&hidden_again));
        assert_eq!(hidden_again.ema_period, 100);
        assert_eq!(config(&workspace, source), source_before);
        assert_eq!(config(&workspace, shown_target), shown_before);
    }

    #[test]
    fn a_hidden_script_on_a_target_is_shown_again_with_its_own_settings() {
        use crate::model::pine::instance::VisualOrder;
        use crate::ui::chart::indicator_action::Action;
        use degenview_pine::compiler::program::InputValue;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(17);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let hidden_target = add(&mut workspace, "ETHUSDT");
        let shown_target = add(&mut workspace, "SOLUSDT");
        let source_code = "//@version=6\nindicator(\"Mine\")\n\
            len = input.int(14, \"Length\")\nplot(ta.sma(close, len))";
        let script = || NewScript::new(Some("mine".into()), "Mine", source_code);
        let source_instance = workspace.insert_script(source, script()).unwrap();
        let other_instance = workspace
            .insert_script(
                hidden_target,
                NewScript::new(
                    Some("other".into()),
                    "Other",
                    "//@version=6\nindicator(\"Other\")\nplot(close)",
                ),
            )
            .unwrap();
        let hidden_instance = workspace.insert_script(hidden_target, script()).unwrap();
        let shown_instance = workspace.insert_script(shown_target, script()).unwrap();
        let source_inputs = InputValues::from([("len".to_owned(), InputValue::Int(7))]);
        let hidden_inputs = InputValues::from([("len".to_owned(), InputValue::Int(21))]);
        let shown_inputs = InputValues::from([("len".to_owned(), InputValue::Int(11))]);
        let source_style = HashMap::from([("plot.0.color".to_owned(), "#FF8800".to_owned())]);
        let hidden_style = HashMap::from([("plot.0.color".to_owned(), "#00FF00".to_owned())]);
        {
            let chart = &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == source)
                .unwrap()
                .chart;
            chart.set_pine_instance_inputs(source_instance, &source_inputs);
            chart.set_pine_instance_style(source_instance, source_style);
            chart.set_pine_visual_order(source_instance, VisualOrder::Front);
            chart.set_pine_visible(source_instance, false);
        }
        {
            let chart = &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == hidden_target)
                .unwrap()
                .chart;
            chart.set_pine_instance_inputs(hidden_instance, &hidden_inputs);
            chart.set_pine_instance_style(hidden_instance, hidden_style.clone());
            chart.set_pine_visual_order(hidden_instance, VisualOrder::Behind);
            chart.set_pine_visible(hidden_instance, false);
        }
        {
            let chart = &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == shown_target)
                .unwrap()
                .chart;
            chart.set_pine_instance_inputs(shown_instance, &shown_inputs);
        }
        let instance_of = |workspace: &ChartWorkspace, chart_id: u64, instance: u64| {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == chart_id)
                .unwrap()
                .chart
                .pine_instances()
                .iter()
                .find(|candidate| candidate.id == instance)
                .unwrap()
                .clone()
        };
        let ids = |workspace: &ChartWorkspace, chart_id: u64| -> Vec<u64> {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == chart_id)
                .unwrap()
                .chart
                .pine_instances()
                .iter()
                .map(|instance| instance.id)
                .collect()
        };
        let source_before = instance_of(&workspace, source, source_instance);
        let shown_before = instance_of(&workspace, shown_target, shown_instance);
        let key = IndicatorKey::Script(source_instance);
        let steps = workspace.history.steps();

        assert!(
            workspace.can_add_indicator_to_these_charts(source, key),
            "a hidden copy is a target"
        );
        assert!(workspace.apply_indicator_action(source, &Action::AddToTheseCharts(key)));
        assert_eq!(
            ids(&workspace, hidden_target),
            [other_instance, hidden_instance],
            "no duplicate and the order stays"
        );
        let shown_script = instance_of(&workspace, hidden_target, hidden_instance);
        assert!(shown_script.visible);
        assert_eq!(shown_script.input_values(), hidden_inputs);
        assert_eq!(shown_script.style_overrides, hidden_style);
        assert_eq!(shown_script.visual_order, VisualOrder::Behind);
        assert_eq!(
            shown_before,
            instance_of(&workspace, shown_target, shown_instance)
        );
        assert_eq!(
            source_before,
            instance_of(&workspace, source, source_instance)
        );
        assert_eq!(
            workspace.history.steps(),
            steps + 1,
            "one step for the target"
        );
        assert!(!workspace.can_add_indicator_to_these_charts(source, key));
        assert!(!workspace.apply_indicator_action(source, &Action::AddToTheseCharts(key)));

        workspace.undo(&ctx);
        let undone = instance_of(&workspace, hidden_target, hidden_instance);
        assert!(!undone.visible);
        assert_eq!(undone.input_values(), hidden_inputs);
        assert_eq!(undone.style_overrides, hidden_style);
        assert_eq!(undone.visual_order, VisualOrder::Behind);
        assert_eq!(
            source_before,
            instance_of(&workspace, source, source_instance)
        );
        assert_eq!(
            shown_before,
            instance_of(&workspace, shown_target, shown_instance)
        );
    }

    #[test]
    fn a_hidden_bundled_indicator_on_a_target_is_shown_again_with_its_own_settings() {
        use crate::model::pine::instance::VisualOrder;
        use crate::ui::chart::indicator_action::Action;
        use degenview_pine::compiler::program::InputValue;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(18);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let hidden_target = add(&mut workspace, "ETHUSDT");
        let shown_target = add(&mut workspace, "SOLUSDT");
        let rsi = bundled::find("surfer-rsi").expect("surfer-rsi is bundled");
        for chart in [source, hidden_target, shown_target] {
            assert!(workspace.apply_indicator_action(chart, &Action::AddBundled(rsi)));
        }
        let instance_on = |workspace: &ChartWorkspace, chart_id: u64| -> u64 {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == chart_id)
                .unwrap()
                .chart
                .pine_instances()
                .iter()
                .find(|instance| instance.script_id.as_deref() == Some("builtin:surfer-rsi"))
                .unwrap()
                .id
        };
        let source_instance = instance_on(&workspace, source);
        let hidden_instance = instance_on(&workspace, hidden_target);
        let shown_instance = instance_on(&workspace, shown_target);
        let source_inputs = InputValues::from([("length".to_owned(), InputValue::Int(7))]);
        let hidden_inputs = InputValues::from([("length".to_owned(), InputValue::Int(21))]);
        let source_style = HashMap::from([("plot.0.color".to_owned(), "#FF8800".to_owned())]);
        let hidden_style = HashMap::from([("plot.0.color".to_owned(), "#00FF00".to_owned())]);
        {
            let chart = &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == source)
                .unwrap()
                .chart;
            chart.set_pine_instance_inputs(source_instance, &source_inputs);
            chart.set_pine_instance_style(source_instance, source_style);
            chart.set_pine_visual_order(source_instance, VisualOrder::Behind);
            chart.set_pine_visible(source_instance, false);
        }
        {
            let chart = &mut workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == hidden_target)
                .unwrap()
                .chart;
            chart.set_pine_instance_inputs(hidden_instance, &hidden_inputs);
            chart.set_pine_instance_style(hidden_instance, hidden_style.clone());
            chart.set_pine_visual_order(hidden_instance, VisualOrder::Front);
            chart.set_pine_visible(hidden_instance, false);
        }
        let instance_of = |workspace: &ChartWorkspace, chart_id: u64, instance: u64| {
            workspace
                .charts
                .iter()
                .find(|chart| chart.id == chart_id)
                .unwrap()
                .chart
                .pine_instances()
                .iter()
                .find(|candidate| candidate.id == instance)
                .unwrap()
                .clone()
        };
        let source_before = instance_of(&workspace, source, source_instance);
        let shown_before = instance_of(&workspace, shown_target, shown_instance);
        let key = IndicatorKey::Script(source_instance);
        let steps = workspace.history.steps();

        assert!(workspace.can_add_indicator_to_these_charts(source, key));
        assert!(workspace.apply_indicator_action(source, &Action::AddToTheseCharts(key)));
        let hidden_scripts: Vec<_> = workspace
            .charts
            .iter()
            .find(|chart| chart.id == hidden_target)
            .unwrap()
            .chart
            .pine_instances()
            .to_vec();
        assert_eq!(hidden_scripts.len(), 1, "no duplicate instance");
        assert_eq!(hidden_scripts[0].id, hidden_instance);
        assert!(hidden_scripts[0].visible);
        assert_eq!(hidden_scripts[0].input_values(), hidden_inputs);
        assert_eq!(hidden_scripts[0].style_overrides, hidden_style);
        assert_eq!(hidden_scripts[0].visual_order, VisualOrder::Front);
        assert_eq!(
            source_before,
            instance_of(&workspace, source, source_instance)
        );
        assert_eq!(
            shown_before,
            instance_of(&workspace, shown_target, shown_instance)
        );
        assert_eq!(
            workspace.history.steps(),
            steps + 1,
            "one step for the target"
        );
        assert!(!workspace.can_add_indicator_to_these_charts(source, key));
        assert!(!workspace.apply_indicator_action(source, &Action::AddToTheseCharts(key)));

        workspace.undo(&ctx);
        let undone = instance_of(&workspace, hidden_target, hidden_instance);
        assert!(!undone.visible);
        assert_eq!(undone.input_values(), hidden_inputs);
        assert_eq!(undone.style_overrides, hidden_style);
        assert_eq!(undone.visual_order, VisualOrder::Front);
    }

    #[test]
    fn a_shared_indicator_reaches_hidden_charts_and_every_chart_of_another_workspace() {
        use crate::model::pine::instance::VisualOrder;
        use crate::ui::chart::indicator_action::Action;
        use degenview_pine::compiler::program::InputValue;
        let ctx = egui::Context::default();
        let mut source = empty_workspace(20);
        let mut target = empty_workspace(21);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source_chart = add(&mut source, "BTCUSDT");
        let hidden_in_source = add(&mut source, "ETHUSDT");
        source.hide_chart(hidden_in_source);
        let target_visible = add(&mut target, "SOLUSDT");
        let target_hidden = add(&mut target, "BNBUSDT");
        target.hide_chart(target_hidden);

        // A built-in carries the source's settings to the current tab's hidden chart and to
        // every chart of the other workspace.
        source.apply_indicator_action(source_chart, &Action::Add(BuiltIn::Ema));
        source.apply_indicator_action(source_chart, &Action::EmaPeriod(50));
        let key = IndicatorKey::BuiltIn(BuiltIn::Ema);
        let shared = source
            .shared_indicator(source_chart, key)
            .expect("built-in");
        assert_eq!(
            shared,
            SharedIndicator::BuiltIn {
                kind: BuiltIn::Ema,
                settings: source
                    .charts
                    .iter()
                    .find(|c| c.id == source_chart)
                    .unwrap()
                    .indicators,
            }
        );
        assert!(source.add_shared_indicator(&shared, Some(source_chart)));
        assert!(
            BuiltIn::Ema.applied(
                &source
                    .charts
                    .iter()
                    .find(|c| c.id == hidden_in_source)
                    .unwrap()
                    .indicators
            )
        );
        let target_steps = target.history.steps();
        assert!(target.add_shared_indicator(&shared, None));
        for id in [target_visible, target_hidden] {
            let config = target
                .charts
                .iter()
                .find(|c| c.id == id)
                .unwrap()
                .indicators;
            assert!(BuiltIn::Ema.applied(&config));
            assert!(!BuiltIn::Ema.hidden(&config));
            assert_eq!(config.ema_period, 50);
        }
        assert_eq!(target.history.steps(), target_steps + 2);

        // A script carries its inputs, style and visual order.
        let code = "//@version=6\nindicator(\"Mine\")\n\
            len = input.int(14, \"Length\")\nplot(ta.sma(close, len))";
        let instance = source
            .insert_script(
                source_chart,
                NewScript::new(Some("mine".into()), "Mine", code),
            )
            .unwrap();
        let inputs = InputValues::from([("len".to_owned(), InputValue::Int(7))]);
        let style = HashMap::from([("plot.0.color".to_owned(), "#FF8800".to_owned())]);
        {
            let chart = &mut source
                .charts
                .iter_mut()
                .find(|c| c.id == source_chart)
                .unwrap()
                .chart;
            chart.set_pine_instance_inputs(instance, &inputs);
            chart.set_pine_instance_style(instance, style.clone());
            chart.set_pine_visual_order(instance, VisualOrder::Front);
            chart.set_pine_visible(instance, false);
        }
        let key = IndicatorKey::Script(instance);
        let shared = source.shared_indicator(source_chart, key).expect("script");
        assert!(target.add_shared_indicator(&shared, None));
        for id in [target_visible, target_hidden] {
            let copy = target
                .charts
                .iter()
                .find(|c| c.id == id)
                .unwrap()
                .chart
                .pine_instances()
                .first()
                .cloned()
                .expect("copy");
            assert_eq!(copy.input_values(), inputs);
            assert_eq!(copy.style_overrides, style);
            assert_eq!(copy.visual_order, VisualOrder::Front);
            assert!(
                copy.visible,
                "a copy is shown even when the source's eye was off"
            );
        }
        assert!(!target.add_shared_indicator(&shared, None), "no duplicates");
    }

    #[test]
    fn a_script_is_the_same_when_either_copy_has_no_id() {
        let instance = crate::model::pine::instance::PineInstance::new(1, None, "Mine", "src");
        assert!(same_script(
            &instance,
            &NewScript::new(Some("saved".into()), "Mine", "src")
        ));
        let mut saved = instance.clone();
        saved.script_id = Some("saved".into());
        assert!(same_script(&saved, &NewScript::new(None, "Mine", "src")));
        assert!(!same_script(
            &saved,
            &NewScript::new(Some("other".into()), "Mine", "src")
        ));
    }

    #[test]
    fn a_copy_waiting_for_inputs_is_not_queued_twice_and_keeps_the_focus() {
        use crate::ui::chart::indicator_action::Action;
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(15);
        let add = |workspace: &mut ChartWorkspace, symbol: &str| {
            workspace
                .add_chart_for(&InstrumentId::new(DataSource::Binance, symbol), &ctx)
                .chart_id
        };
        let source = add(&mut workspace, "BTCUSDT");
        let second = add(&mut workspace, "ETHUSDT");
        let third = add(&mut workspace, "SOLUSDT");
        let source_code = "//@version=6\nindicator(\"Asks\")\n\
            len = input.int(14, \"Length\", confirm = true)\nplot(close)";
        let script = || NewScript::new(Some("asks".into()), "Asks", source_code);
        let instance = workspace.insert_script(source, script()).unwrap();
        // One target is already waiting for the same script's inputs.
        assert!(matches!(
            workspace.add_script(second, script()),
            AddOutcome::AwaitingInputs(_)
        ));
        assert_eq!(workspace.script_setups.pending_scripts(second).count(), 1);
        workspace.focus_chart(source);

        assert!(workspace.apply_indicator_action(
            source,
            &Action::AddToTheseCharts(IndicatorKey::Script(instance)),
        ));
        assert_eq!(
            workspace.script_setups.pending_scripts(second).count(),
            1,
            "not queued twice"
        );
        assert_eq!(
            workspace.script_setups.pending_scripts(third).count(),
            1,
            "queued on the third chart"
        );
        assert_eq!(
            workspace.focused,
            Some(source),
            "the copies do not take the focus"
        );
    }

    #[test]
    fn hiding_reordering_and_pane_buttons_are_undo_steps() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(7);
        let btc = InstrumentId::new(DataSource::Binance, "BTCUSDT");
        let chart_id = workspace.add_chart_for(&btc, &ctx).chart_id;
        let first = workspace
            .insert_script(chart_id, NewScript::new(None, "A", "plot(close)"))
            .unwrap();
        let second = workspace
            .insert_script(chart_id, NewScript::new(None, "B", "plot(close)"))
            .unwrap();
        let order = |workspace: &ChartWorkspace| {
            workspace.charts[0]
                .chart
                .pine_instances()
                .iter()
                .map(|instance| instance.id)
                .collect::<Vec<_>>()
        };
        let base = workspace.history.steps();

        workspace.toggle_script(chart_id, first);
        assert!(!workspace.charts[0].chart.pine_instances()[0].visible);
        assert_eq!(workspace.history.steps(), base + 1);

        let moved = ScriptCommand::MoveTo(second, 0);
        assert_eq!(workspace.edit_script(chart_id, &moved), Some(true));
        assert_eq!(order(&workspace), [second, first]);
        assert_eq!(workspace.edit_script(chart_id, &moved), Some(false));
        assert_eq!(workspace.history.steps(), base + 2);

        workspace.undo(&ctx);
        assert_eq!(order(&workspace), [first, second]);
        workspace.undo(&ctx);
        assert!(workspace.charts[0].chart.pine_instances()[0].visible);
    }

    #[test]
    fn a_chart_shows_own_data_through_its_market_or_a_compared_one() {
        let mut workspace = empty_workspace(1);
        let ctx = eframe::egui::Context::default();
        let bitcoin = InstrumentId::new(DataSource::Binance, "BTCUSDT");
        let sales = InstrumentId::new(DataSource::Custom, "SALES");
        let chart = workspace.add_chart_for(&bitcoin, &ctx).chart_id;
        let own = workspace.add_chart_for(&sales, &ctx).chart_id;

        assert!(!workspace.shows_own_data(chart));
        assert!(workspace.shows_own_data(own));
        assert!(!workspace.shows_own_data(99));
        let formula = InstrumentId::new(DataSource::Formula, "CUSTOM:SALES/BINANCE:BTCUSDT");
        let ratio = workspace.add_chart_for(&formula, &ctx).chart_id;
        assert!(workspace.shows_own_data(ratio));
        workspace.add_overlay(chart, sales, None).expect("compared");
        assert!(workspace.shows_own_data(chart));
    }
}
