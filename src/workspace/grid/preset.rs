//! Bringing the tab's charts into one of the grid's named shapes: which charts stay, which are
//! hidden away and which are shown or copied to fill the places left. A smaller shape keeps the
//! charts it has no place for in the tab (they come back with a larger one), so a preset never
//! deletes anything: only the cross on a card does. The shapes and the choice of charts are
//! `degenview_chart_core::grid`'s.

use crate::workspace::ChartWorkspace;
use degenview_chart_core::grid::{PRESETS, Preset};
use eframe::egui;

impl ChartWorkspace {
    /// The preset the grid is in, if it is in one. The charts a smaller preset hid are not in the
    /// grid, so a tab showing one chart is in the one-chart preset however many it keeps.
    pub(in crate::workspace) fn current_preset(&self) -> Option<Preset> {
        PRESETS
            .into_iter()
            .find(|preset| preset.matches(&self.columns))
    }

    /// The most charts a preset can ask for here: the ones the grid shows, the ones a smaller
    /// preset hid (they can be shown again), and a chart to copy for the rest when there is one.
    /// A tab of cards and gauges alone has none to copy.
    pub(in crate::workspace) fn most_preset_charts(&self) -> usize {
        match self.preset_source() {
            Some(_) => usize::MAX,
            None => self.charts.len(),
        }
    }

    /// The chart copied into places no chart is there to take: the focused one, else the first
    /// the grid shows.
    fn preset_source(&self) -> Option<u64> {
        let focused = self.resolved_focused_id();
        let market = |id: Option<u64>| {
            self.visible_charts()
                .find(|chart| chart.can_copy() && id.is_none_or(|id| chart.id == id))
                .map(|chart| chart.id)
        };
        focused
            .and_then(|id| market(Some(id)))
            .or_else(|| market(None))
    }

    /// Brings the grid into `preset`. Charts it has no place for are hidden, not deleted: they
    /// stay in the tab, dark, until a larger preset has a place for them. Places no chart fills
    /// are given to the charts a smaller preset hid, in the order they are kept, and only then to
    /// copies of one shown chart.
    pub(in crate::workspace) fn apply_preset(&mut self, preset: Preset, ctx: &egui::Context) {
        // The shape it is in moves nothing, and a shape the tab has too few charts for (and none
        // to copy) is not one it can be brought into.
        if preset.matches(&self.columns) || preset.charts() > self.most_preset_charts() {
            return;
        }
        let plan = preset.plan(&self.columns, self.resolved_focused_id());
        for chart in plan.close {
            self.hide_chart(chart);
        }
        let mut charts = plan.keep;
        if plan.missing > 0 {
            // The charts a smaller preset hid come back before any is copied.
            let hidden: Vec<u64> = self
                .charts
                .iter()
                .filter(|chart| chart.hidden)
                .map(|chart| chart.id)
                .collect();
            for chart in hidden.into_iter().take(plan.missing) {
                self.unhide_chart(chart, ctx);
                charts.push(chart);
            }
        }
        let missing = preset.charts().saturating_sub(charts.len());
        if let Some(source) = self.preset_source() {
            charts.extend((0..missing).filter_map(|_| self.copy_chart(source, ctx)));
        }
        self.columns = preset.arrange(&charts, &mut self.next_id);
        // A chart that comes back into a tab with linked symbols joins the current market, so the
        // switch never says one thing while the charts show another.
        if self.sync.symbol {
            self.link_symbols(ctx);
        }
        self.follow_shared_drawings();
    }
}
