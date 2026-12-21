//! The watchlist sidebar: drawing it and acting on what it reports.

use super::ChartWorkspace;
use super::alerts::AlertRequest;
use crate::i18n::tr;
use crate::model::alert::AlertAsset;
use crate::model::chart::events::new_york;
use crate::model::watchlist::quote::{ChangeBasis, Freshness, WatchlistQuote, evaluate_freshness};
use crate::model::watchlist::text::ImportReport;
use crate::model::watchlist::{EntryId, WatchlistError, WatchlistInstrument, WatchlistNotice};
use crate::service::system::file_dialog;
use crate::service::watchlist_quotes::WatchlistQuoteBook;
use crate::service::work_queue::{self, Pending};
use crate::ui::fundamentals::financials::Place;
use crate::ui::watchlist::sidebar::{
    self, WatchlistAction, WatchlistSidebarInput, WatchlistSidebarState,
};
use degenview_fundamentals::{Part, Priority};
use degenview_market_core::lock::lock;
use degenview_market_core::market::session::SessionMode;
use degenview_market_core::{DataSource, InstrumentId};
use eframe::egui;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;

/// Shows why a change was refused. A failed save already shows the store's own message.
fn report_watchlist(slot: &mut Option<WatchlistNotice>, result: Result<(), WatchlistError>) {
    match result {
        Ok(()) | Err(WatchlistError::SaveFailed) => {}
        Err(error) => *slot = Some(error.notice()),
    }
}

/// The last close of every chart the tab draws, by `InstrumentId::key()`. A chart is fed by the
/// venue's own kline socket, while a row's quote comes from a ticker feed on another cadence (or
/// from a poll, for a market the streams do not carry): two feeds for one market can only agree by
/// luck. A row for a market that is on a chart reads that chart's price instead.
pub(super) struct ChartedPrices {
    prices: HashMap<String, ChartedPrice>,
}

#[derive(Clone, Copy)]
struct ChartedPrice {
    last: f64,
    /// The hours the chart draws: the regular session alone, or the extended ones as well.
    session: SessionMode,
    /// Wall-clock time the chart's candles last arrived (`Chart::last_data_ms`).
    arrived_ms: Option<i64>,
}

impl ChartedPrices {
    /// The charts of `workspace` the grid draws. A hidden card is drawn nowhere and streams
    /// nothing; a card that is not in a column yet (a copy, before it is placed) is not drawn
    /// either; and a replay shows history up to its position rather than a price. None of them
    /// takes a row.
    fn of(workspace: &ChartWorkspace) -> Self {
        let mut prices = HashMap::new();
        if workspace.replay.is_engaged() {
            return Self { prices };
        }
        let placed: HashSet<u64> = workspace
            .columns
            .iter()
            .flat_map(|column| column.chart_ids().iter().copied())
            .collect();
        for chart in &workspace.charts {
            if chart.hidden || !chart.is_market() || !placed.contains(&chart.id) {
                continue;
            }
            let Some(close) = chart
                .candles
                .last()
                .map(|last| last.close)
                .filter(|close| usable_price(chart.source, *close))
            else {
                continue;
            };
            let price = ChartedPrice {
                last: close,
                session: chart.shown_session,
                arrived_ms: chart.last_data_ms,
            };
            // Several charts of one market, each with its own timeframe, draw the same trade: the
            // one that heard of it last says it best (a `None` arrival is the oldest of all).
            let key = InstrumentId::new(chart.source, chart.symbol.as_str()).key();
            let newer = prices
                .get(&key)
                .is_none_or(|held: &ChartedPrice| price.arrived_ms > held.arrived_ms);
            if newer {
                prices.insert(key, price);
            }
        }
        Self { prices }
    }

    /// What a row for `instrument` shows: its chart's own price while one is drawn, else the
    /// quote book's answer. A chart no ticker feed has reached yet still gives the row its price
    /// and a freshness of its own, so a live chart never sits beside a dash.
    fn quote(
        &self,
        book: &WatchlistQuoteBook,
        instrument: &InstrumentId,
    ) -> Option<WatchlistQuote> {
        let key = instrument.key();
        let quote = book.get_by_key(&key);
        let Some(charted) = self.prices.get(&key) else {
            return quote;
        };
        Some(match quote {
            Some(quote) => quote.at_chart_price(charted.last, charted.session),
            None => {
                let now_ms = crate::clock::now_ms();
                WatchlistQuote {
                    last: Some(charted.last),
                    change_basis: Some(ChangeBasis::for_source(instrument.source)),
                    // A chart whose candles arrived at no time anyone recorded is not known to be
                    // current: say so rather than claim the chart is live.
                    freshness: charted.arrived_ms.map_or(Freshness::Stale, |arrived_ms| {
                        evaluate_freshness(
                            (&instrument.symbol, instrument.source),
                            arrived_ms,
                            now_ms,
                        )
                    }),
                    ..WatchlistQuote::default()
                }
            }
        })
    }
}

/// Whether a bar's close may stand as a market's price. A provider's zero or `NaN` bar is a gap in
/// its history, not a trade, and must not replace a good number the quote book holds; a market
/// whose values may be negative or zero (a spread, the user's own series) keeps its own.
fn usable_price(source: DataSource, close: f64) -> bool {
    close.is_finite() && (close > 0.0 || source.takes_values_below_zero())
}

/// Asks for a file of watchlist symbols and reads it, on the workers that wait on the user. The
/// answer is `None` when the user cancels.
fn read_import_file(ctx: &egui::Context) -> Pending<Result<Option<String>, String>> {
    work_queue::SNAPSHOTS.start(Some(ctx.into()), || {
        file_dialog::choose_csv(tr!("Choose watchlist symbols")).and_then(|path| {
            path.map(|path| {
                file_dialog::read_text_up_to(&path, crate::model::watchlist::text::MAX_IMPORT_BYTES)
            })
            .transpose()
        })
    })
}

/// Asks where to save the watchlist `name` and writes `text` there, on the workers that wait on
/// the user.
fn export_to_file(ctx: &egui::Context, name: &str, text: String) -> Pending<Result<(), String>> {
    let file_name = crate::model::watchlist::text::export_file_name(name);
    work_queue::SNAPSHOTS.start(Some(ctx.into()), move || {
        file_dialog::choose_save_path(tr!("Export watchlist"), &file_name)
            .and_then(|path| {
                path.map(|path| file_dialog::write_text(&path, &text))
                    .transpose()
            })
            .map(|_| ())
    })
}

/// The watchlist sidebar's side of a tab: whether it shows, its own view state, what it last had
/// to say, and the requests it hands to the rest of the tab (a list for the symbol picker to add
/// to, a market to open in a new tab).
#[derive(Default)]
pub(super) struct WatchlistPane {
    /// Saved with the tab and its layouts.
    visible: bool,
    sidebar: WatchlistSidebarState,
    import_report: Option<ImportReport>,
    /// Why the last change was refused, until dismissed.
    notice: Option<WatchlistNotice>,
    /// The export being written.
    file_result: Option<Pending<Result<(), String>>>,
    /// The list a list's plus opened the symbol picker for; a pick is added to it.
    picker_target: Option<EntryId>,
    /// A row asked to open in a new tab; the app opens it after the frame.
    open_in_new_tab: Option<WatchlistInstrument>,
    /// A button under the detail card asked for the Financials window.
    open_financials: Option<(InstrumentId, Place)>,
    /// The detail card asked for the SEC settings.
    open_sec_settings: bool,
}

impl WatchlistPane {
    pub(super) fn is_visible(&self) -> bool {
        self.visible
    }

    pub(super) fn set_visible(&mut self, visible: bool) {
        self.visible = visible;
    }

    pub(super) fn selected_list_id(&self) -> Option<EntryId> {
        self.sidebar.selected_list_id()
    }

    pub(super) fn restore_selected_list(&mut self, id: Option<EntryId>) {
        self.sidebar.restore_selected_list(id);
    }

    #[cfg(test)]
    pub(super) fn shown_list<'a>(
        &self,
        lists: &'a [crate::model::watchlist::Watchlist],
    ) -> Option<&'a crate::model::watchlist::Watchlist> {
        self.sidebar.shown_list(lists)
    }

    #[cfg(test)]
    pub(super) fn select_list(&mut self, id: EntryId) {
        self.sidebar.select_list(id);
    }

    pub(super) fn toggle(&mut self) {
        self.visible = !self.visible;
    }

    /// Shows why a change was refused (a failed save shows the store's own message).
    pub(super) fn report(&mut self, result: Result<(), WatchlistError>) {
        report_watchlist(&mut self.notice, result);
    }

    /// The list the open symbol picker adds to, if it was opened for one.
    pub(super) fn picker_target(&self) -> Option<EntryId> {
        self.picker_target
    }

    /// The picker closed: a list is only its target while it is open.
    pub(super) fn clear_picker_target(&mut self) {
        self.picker_target = None;
    }

    #[cfg(test)]
    pub(super) fn set_picker_target(&mut self, list: Option<EntryId>) {
        self.picker_target = list;
    }

    /// The stock and place the detail card asked the Financials window for, once.
    pub(super) fn take_financials_request(&mut self) -> Option<(InstrumentId, Place)> {
        self.open_financials.take()
    }

    /// Whether the detail card asked for the SEC settings, once.
    pub(super) fn take_sec_settings_request(&mut self) -> bool {
        std::mem::take(&mut self.open_sec_settings)
    }

    /// The market a row asked to open in a new tab, once.
    pub(super) fn take_new_tab_request(&mut self) -> Option<WatchlistInstrument> {
        self.open_in_new_tab.take()
    }

    /// Whether the detail card under the watchlist rows is shown.
    pub(super) fn shows_detail(&self) -> bool {
        self.sidebar.shows_detail()
    }

    /// Sets whether the detail card under the watchlist rows is shown.
    pub(super) fn set_shows_detail(&mut self, shows: bool) {
        self.sidebar.set_shows_detail(shows);
    }
}

impl ChartWorkspace {
    /// The sidebar at the right while it is shown; hidden, its quote demand stops.
    pub(super) fn show_watchlist_panel(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if !self.watchlist_pane.visible {
            self.suspend_watchlist_demand();
            return;
        }
        let minimum_width = self
            .watchlist
            .lock()
            .ok()
            .map(|store| self.watchlist_pane.sidebar.minimum_width(store.lists()))
            .unwrap_or(286.0);
        egui::Panel::right("watchlist")
            .default_size(minimum_width.max(270.0))
            .min_size(minimum_width)
            .max_size(640.0)
            .frame(
                egui::Frame::new()
                    .fill(crate::ui::theme::chrome())
                    .inner_margin(egui::Margin::ZERO),
            )
            .show(ui, |ui| self.show_watchlist(ui, ctx));
    }

    fn show_watchlist(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        if let Some(export) = &mut self.watchlist_pane.file_result {
            if let Some(Err(error)) = export.poll() {
                self.watchlist_pane.notice = Some(WatchlistNotice::new(tr!("File Error"), error));
            }
            if !export.is_pending() {
                self.watchlist_pane.file_result = None;
            }
        }
        let (actions, selected) = {
            let watchlist = Arc::clone(&self.watchlist);
            let store = lock(&watchlist);
            let lists = store.lists();
            let flags = store.flags();
            let charted = ChartedPrices::of(self);
            let quote = |id: &InstrumentId| charted.quote(&self.quote_book, id);
            let trends = crate::service::month_trends().snapshot();
            let focused_market = self
                .resolved_focused_id()
                .and_then(|id| self.charts.iter().find(|chart| chart.id == id))
                .map(|chart| InstrumentId::new(chart.source, &chart.symbol));
            let store_notice = store
                .last_error()
                .map(|message| WatchlistNotice::new(tr!("Couldn\u{2019}t Save"), message));
            let host = self.fundamentals.as_ref();
            let fundamentals = |id: &InstrumentId| {
                let parts = [Part::Actions, Part::Filings, Part::Facts];
                host.and_then(|host| host.view(ctx, id, &parts, Priority::Interactive))
            };
            let volume = |id: &InstrumentId| crate::service::month_trends().volume(&id.key());
            let input = WatchlistSidebarInput {
                volume: &volume,
                fundamentals: &fundamentals,
                today: new_york(crate::clock::now_ms()).0,
                lists,
                flags,
                quote: &quote,
                trends: &trends,
                focused_market: focused_market.as_ref(),
                load_failed: store.load_failed(),
                error: self
                    .watchlist_pane
                    .notice
                    .as_ref()
                    .or(store_notice.as_ref()),
                import_report: self.watchlist_pane.import_report.as_ref(),
            };
            let actions = sidebar::show(ui, &mut self.watchlist_pane.sidebar, &input);
            // The row the sidebar just drew lit: the only stock a focused socket follows.
            let selected = self
                .watchlist_pane
                .sidebar
                .shown_list(lists)
                .and_then(|list| self.watchlist_pane.sidebar.selected_instrument(list));
            (actions, selected)
        };
        // Only the rows on screen ask for prices, not every list in the library.
        self.quote_coordinator.set_sidebar_demand(
            self.id,
            self.watchlist_pane.sidebar.quote_demand().to_vec(),
            true,
        );
        self.quote_coordinator.set_sidebar_focus(self.id, selected);
        let repaint = ctx.clone();
        let arrived: Arc<dyn Fn() + Send + Sync> = Arc::new(move || repaint.request_repaint());
        crate::service::month_trends().request(
            self.watchlist_pane.sidebar.trend_demand(),
            Arc::clone(&arrived),
        );
        // The card's volume comes from the same daily candles as a row's chart.
        if let Some(market) = self.watchlist_pane.sidebar.detail_demand() {
            crate::service::month_trends().request(std::slice::from_ref(market), arrived);
        }
        self.apply_watchlist_actions(actions, ctx);
    }

    /// Closing the sidebar stops its quote demand at once; a background tab or a covered
    /// window never reaches here and is covered by the demand's lease.
    pub(super) fn suspend_watchlist_demand(&self) {
        self.quote_coordinator
            .set_sidebar_demand(self.id, Vec::new(), false);
        self.quote_coordinator.set_sidebar_focus(self.id, None);
    }

    fn apply_watchlist_actions(&mut self, actions: Vec<WatchlistAction>, ctx: &egui::Context) {
        let mut opens: Vec<(bool, WatchlistInstrument)> = Vec::new();
        {
            let mut store = lock(&self.watchlist);
            for action in actions {
                match action {
                    WatchlistAction::Open(item) => opens.push((true, item)),
                    WatchlistAction::AddChart(item) => opens.push((false, item)),
                    WatchlistAction::OpenInNewTab(item) => {
                        // Hand off after the store lock is released.
                        self.watchlist_pane.open_in_new_tab = Some(item);
                    }
                    WatchlistAction::AddSymbol { list } => {
                        if let Some(list_id) = list
                            && let Some(name) = store
                                .lists()
                                .iter()
                                .find(|candidate| candidate.id == list_id)
                                .map(|candidate| candidate.name.clone())
                        {
                            self.watchlist_pane.picker_target = Some(list_id);
                            self.symbol_picker.open_for_watchlist(&name);
                        }
                    }
                    WatchlistAction::OpenFinancials { instrument, place } => {
                        self.watchlist_pane.open_financials = Some((instrument, place));
                    }
                    WatchlistAction::OpenSecSettings => {
                        self.watchlist_pane.open_sec_settings = true;
                    }
                    WatchlistAction::CreateAlert(item) => {
                        self.alerts.request(AlertRequest::market(AlertAsset::new(
                            item.instrument.clone(),
                            item.instrument
                                .short_name(&crate::ui::watchlist::rows::icon_base_symbol(&item)),
                            item.shown_name().to_owned(),
                        )));
                    }
                    WatchlistAction::CreateList { name, with } => {
                        let result = store.create_list(&name, with).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::RenameList { id, name } => {
                        let result = store.rename_list(id, &name).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::DuplicateList { id, name } => {
                        let result = store.duplicate_list(id, &name).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::DeleteList(id) => {
                        let result = store.delete_list(id).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::AddToList { list, item } => {
                        let result = store.add_to_list(list, item).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::RemoveFromList { list, instrument } => {
                        let result = store.remove_from_list(list, &instrument).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::RemoveEntry { list, entry } => {
                        let result = store.remove_entry(list, entry).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::MoveToSection {
                        list,
                        entry,
                        section,
                    } => {
                        let result = store.move_instruments(list, &[entry], section).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::Move { list, mv } => {
                        let result = store.move_entries(list, &mv.ids, mv.before).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::MoveToSectionByDrop { list, mv } => {
                        let result = store
                            .move_instruments(list, &mv.ids, mv.section)
                            .map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::AddSection { list, title } => {
                        let result = store.add_section(list, &title).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::RenameSection {
                        list,
                        section,
                        title,
                    } => {
                        let result = store.rename_section(list, section, &title).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::DeleteSection { list, section } => {
                        let result = store.delete_section(list, section).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::SetSectionCollapsed {
                        list,
                        section,
                        collapsed,
                    } => {
                        let result = store
                            .set_section_collapsed(list, section, collapsed)
                            .map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::SetSort { list, sort } => {
                        let result = store.set_sort(list, sort).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::SetColumn {
                        list,
                        column,
                        visible,
                    } => {
                        let result = store.set_column(list, column, visible).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::SetShowsDescription { list, shows } => {
                        let result = store.set_shows_description(list, shows).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::SetShowsChart { list, shows } => {
                        let result = store.set_shows_chart(list, shows).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::SetSymbolDisplay { list, display } => {
                        let result = store.set_symbol_display(list, display).map(|_| ());
                        report_watchlist(&mut self.watchlist_pane.notice, result);
                    }
                    WatchlistAction::SetFlag { instrument, flag } => {
                        store.set_flag(&instrument, flag);
                    }
                    WatchlistAction::Import { list, text } => {
                        let stocks = crate::service::keychain::api_keys::stock_source();
                        match store.import_into(list, &text, stocks) {
                            Ok(report) => {
                                self.watchlist_pane.import_report = Some(report);
                                self.watchlist_pane.notice = None;
                            }
                            Err(error) => {
                                report_watchlist(&mut self.watchlist_pane.notice, Err(error))
                            }
                        }
                    }
                    WatchlistAction::BeginImport => self.watchlist_pane.import_report = None,
                    WatchlistAction::ChooseImportFile => {
                        self.watchlist_pane
                            .sidebar
                            .read_import_file(read_import_file(ctx));
                    }
                    WatchlistAction::Export { list } => {
                        if let Some(text) = store.export(list) {
                            let name = store
                                .lists()
                                .iter()
                                .find(|candidate| candidate.id == list)
                                .map(|candidate| candidate.name.clone())
                                .unwrap_or_else(|| tr!("Watchlist").to_owned());
                            self.watchlist_pane.file_result =
                                Some(export_to_file(ctx, &name, text));
                        }
                    }
                    WatchlistAction::CopyText(text) => ctx.copy_text(text),
                    WatchlistAction::DismissError => {
                        self.watchlist_pane.notice = None;
                        store.clear_error();
                    }
                }
            }
        }
        for (open, item) in opens {
            if open {
                self.open_watchlist_instrument(&item, ctx);
            } else {
                self.add_chart_from_instrument(&item, ctx);
            }
        }
    }

    pub(super) fn open_watchlist_instrument(
        &mut self,
        item: &WatchlistInstrument,
        ctx: &egui::Context,
    ) {
        // A card is not a market: show the one already here, else add it beside the others
        // (never replace the focused chart's market with it).
        if let Some(card) = item.card {
            self.add_card(card);
            return;
        }
        let instrument = &item.instrument;
        // The chart the click acts on: the tab's leader with the symbols linked, else the focused
        // market chart. A row never jumps to another chart that happens to show its market
        // already: two charts of one market, each with its own timeframe and drawings, are what a
        // layout of several charts is for.
        let linked = self.linked_target(instrument.source);
        // Only a market chart is given the market: a focused portfolio card keeps its own.
        let focused = self.focused_market_chart().map(|chart| chart.id);
        if let Some(target) = linked.or(focused) {
            self.replace_chart_market(target, item, None, ctx);
            self.announce_market(item);
            return;
        }
        // No chart of this tab takes a market: one already showing the row's market comes back
        // (a smaller preset may have hidden it), and otherwise the market gets a chart of its own.
        if let Some(existing) = self.charts.iter().position(|chart| {
            InstrumentId::new(chart.source, &chart.symbol).is_same_market(instrument)
        }) {
            let chart_id = self.charts[existing].id;
            if self.charts[existing].hidden {
                self.unhide_chart(chart_id, ctx);
                self.place_in_grid(chart_id);
            }
            self.charts[existing].apply_watchlist_metadata(item);
            self.focus_chart(chart_id);
            // The focused market is the tab's leader: this is a change of it like any other.
            self.announce_market(item);
            return;
        }
        self.add_chart_from_instrument(item, ctx);
    }

    pub(super) fn add_chart_from_instrument(
        &mut self,
        item: &WatchlistInstrument,
        ctx: &egui::Context,
    ) {
        if let Some(card) = item.card {
            self.add_card(card);
            return;
        }
        let was_empty = self.charts.is_empty();
        let outcome = self.add_chart_for(&item.instrument, ctx);
        if let Some(chart) = self
            .charts
            .iter_mut()
            .find(|chart| chart.id == outcome.chart_id)
        {
            chart.apply_watchlist_metadata(item);
        }
        if was_empty && self.layout.active_view_id().is_some() && self.sync.symbol {
            self.follow_symbol(outcome.chart_id, ctx);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ChartedPrices, usable_price};
    use crate::host::paper::PaperHost;
    use crate::host::tradingview::{Providers, Start, Targets, TradingViewImport};
    use crate::model::watchlist::WatchlistInstrument;
    use crate::model::watchlist::quote::{ChangeBasis, Freshness, WatchlistQuote};
    use crate::service::tradingview::cache::testing::Scratch;
    use crate::store::{SharedStore, Store};
    use crate::workspace::ChartWorkspace;
    use crate::workspace::test_support::{candle, chart_with_drawings, empty_workspace};
    use degenview_market_core::{DataSource, InstrumentId};
    use eframe::egui;
    use std::collections::HashMap;
    use std::sync::{Arc, Mutex};

    fn frame(
        ctx: &egui::Context,
        workspace: &mut ChartWorkspace,
        paper: &Arc<Mutex<PaperHost>>,
        events: Vec<egui::Event>,
    ) {
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(1200.0, 800.0),
            )),
            events,
            focused: true,
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            workspace.ui(ui, paper);
        });
        output.textures_delta.clear();
    }

    fn delete() -> Vec<egui::Event> {
        vec![egui::Event::Key {
            key: egui::Key::Delete,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]
    }

    /// The watchlist is drawn before the import's sheet, and must still not act under it.
    #[test]
    fn delete_does_not_reach_the_watchlist_under_the_import() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(1);
        let paper_store: SharedStore = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let paper = Arc::new(Mutex::new(PaperHost::load(paper_store)));
        let item = WatchlistInstrument::new(
            InstrumentId::new(DataSource::Binance, "BTCUSDT"),
            "BTCUSDT",
            "BTCUSDT",
        );
        let (entry, list) = (
            item.id,
            degenview_market_core::lock::lock(&workspace.watchlist).lists()[0].id,
        );
        let add = |workspace: &ChartWorkspace| {
            degenview_market_core::lock::lock(&workspace.watchlist)
                .add_to_list(list, item.clone())
                .unwrap();
        };
        let entries = |workspace: &ChartWorkspace| {
            degenview_market_core::lock::lock(&workspace.watchlist).lists()[0]
                .instruments()
                .count()
        };
        workspace.watchlist_pane.set_visible(true);
        add(&workspace);
        let select = |ctx: &egui::Context, workspace: &mut ChartWorkspace| {
            frame(ctx, workspace, &paper, Vec::new());
            workspace.watchlist_pane.sidebar.select_entry(entry);
            frame(ctx, workspace, &paper, Vec::new());
        };

        // With nothing over it, the key removes the row: the harness does reach the list.
        select(&ctx, &mut workspace);
        frame(&ctx, &mut workspace, &paper, delete());
        assert_eq!(entries(&workspace), 0);

        add(&workspace);
        select(&ctx, &mut workspace);
        let folder = Scratch::new();
        let targets = Targets {
            store: workspace.store.clone(),
            watchlist: Arc::clone(&workspace.watchlist),
            scripts: Arc::new(|| None),
        };
        let providers = Providers {
            search: Arc::new(|_, _| Ok(Vec::new())),
            candles: Arc::new(|_| None),
        };
        workspace.tradingview = Some(TradingViewImport::with_providers(
            targets,
            providers,
            Some(folder.path().to_owned()),
            Start::Choose,
            &ctx,
        ));
        for _ in 0..2 {
            frame(&ctx, &mut workspace, &paper, Vec::new());
        }
        frame(&ctx, &mut workspace, &paper, delete());
        assert_eq!(entries(&workspace), 1);
    }

    fn row(source: DataSource, symbol: &str) -> WatchlistInstrument {
        WatchlistInstrument::new(InstrumentId::new(source, symbol), symbol, symbol)
    }

    /// What each chart of the tab shows, in the tab's own order.
    fn markets(workspace: &ChartWorkspace) -> Vec<String> {
        workspace
            .charts
            .iter()
            .map(|chart| chart.symbol.clone())
            .collect()
    }

    #[test]
    fn a_row_opens_in_the_focused_chart_even_when_another_shows_it() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(2);
        let first = chart_with_drawings(&mut workspace, "BTCUSDT", &[]);
        let second = chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        workspace.focused = Some(second);

        workspace.open_watchlist_instrument(&row(DataSource::Binance, "BTCUSDT"), &ctx);

        // Both charts show the market, each with its own timeframe and drawings: the click does
        // not jump to the chart that showed it already.
        assert_eq!(markets(&workspace), ["BTCUSDT", "BTCUSDT"]);
        assert_eq!(workspace.chart_count(), 2);
        assert_eq!(workspace.focused, Some(second));
        assert_eq!(workspace.charts[0].id, first);
    }

    #[test]
    fn a_row_on_a_focused_card_adds_the_market_beside_it() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(2);
        let card = crate::model::portfolio::card::PortfolioCard::new(
            crate::model::portfolio::card::CardKind::Value,
            None,
        );
        let card_id = workspace.add_card(card).chart_id;
        workspace.focused = Some(card_id);

        workspace.open_watchlist_instrument(&row(DataSource::Binance, "BTCUSDT"), &ctx);

        assert_eq!(workspace.chart_count(), 2);
        let market = workspace
            .charts
            .iter()
            .find(|chart| chart.is_market())
            .expect("a market chart");
        assert_eq!(market.symbol, "BTCUSDT");
        assert!(workspace.charts.iter().any(|chart| chart.id == card_id));
    }

    #[test]
    fn a_linked_row_moves_every_chart_of_the_tab() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(3);
        chart_with_drawings(&mut workspace, "ETHUSDT", &[]);
        let second = chart_with_drawings(&mut workspace, "SOLUSDT", &[]);
        chart_with_drawings(&mut workspace, "XRPUSDT", &[]);
        let linked = crate::model::ChartSyncSettings {
            symbol: true,
            ..workspace.sync
        };
        workspace.set_sync(linked, &ctx);
        workspace.focused = Some(second);

        workspace.open_watchlist_instrument(&row(DataSource::Binance, "BTCUSDT"), &ctx);

        assert_eq!(markets(&workspace), ["BTCUSDT", "BTCUSDT", "BTCUSDT"]);
    }

    /// A chart of `symbol` on `source` whose newest bar closed at `price`, arrived at `arrived_ms`.
    fn price_chart(
        workspace: &mut ChartWorkspace,
        source: DataSource,
        symbol: &str,
        price: f64,
        arrived_ms: i64,
    ) -> u64 {
        let ctx = egui::Context::default();
        let shared = workspace.shared_timeframe;
        let chart_id = workspace
            .add_chart_for(&InstrumentId::new(source, symbol), &ctx)
            .chart_id;
        let chart = workspace
            .charts
            .iter_mut()
            .find(|chart| chart.id == chart_id)
            .expect("chart");
        chart.candles = vec![candle(0, price)];
        chart.note_arrival(shared, arrived_ms);
        chart_id
    }

    /// Puts a quote of `price` in the book, as the last ticker poll left it.
    fn book_quote(workspace: &ChartWorkspace, source: DataSource, symbol: &str, price: f64) {
        let id = InstrumentId::new(source, symbol);
        workspace.quote_book.apply(HashMap::from([(
            id.key(),
            WatchlistQuote {
                last: Some(price),
                change: Some(-20.0),
                change_percent: Some(-0.04),
                change_basis: Some(ChangeBasis::Rolling24h),
                freshness: Freshness::Live,
                ..WatchlistQuote::default()
            },
        )]));
    }

    /// What the sidebar paints in the price cell of the row for `source`/`symbol`.
    fn row_price(workspace: &ChartWorkspace, source: DataSource, symbol: &str) -> Option<f64> {
        ChartedPrices::of(workspace)
            .quote(&workspace.quote_book, &InstrumentId::new(source, symbol))
            .and_then(|quote| quote.shown().last)
    }

    /// The bug: a perpetual's row is polled every five seconds while its chart streams, so the
    /// two prices trailed one another. One market has one price — the chart's.
    #[test]
    fn a_row_shows_the_price_its_open_chart_draws() {
        let mut workspace = empty_workspace(1);
        price_chart(
            &mut workspace,
            DataSource::Bybit,
            "BTCUSDT.P",
            46_911.0,
            crate::clock::now_ms(),
        );
        book_quote(&workspace, DataSource::Bybit, "BTCUSDT.P", 46_901.0);

        assert_eq!(
            row_price(&workspace, DataSource::Bybit, "BTCUSDT.P"),
            Some(46_911.0)
        );
        // The change, the volume and the freshness are still the quote book's own.
        let quote = ChartedPrices::of(&workspace)
            .quote(
                &workspace.quote_book,
                &InstrumentId::new(DataSource::Bybit, "BTCUSDT.P"),
            )
            .expect("a quote");
        assert_eq!(
            (quote.change, quote.freshness),
            (Some(-20.0), Freshness::Live)
        );
    }

    #[test]
    fn a_market_with_no_chart_keeps_the_books_price() {
        let workspace = {
            let mut workspace = empty_workspace(1);
            price_chart(
                &mut workspace,
                DataSource::Binance,
                "ETHUSDT",
                2_000.0,
                crate::clock::now_ms(),
            );
            book_quote(&workspace, DataSource::Binance, "BTCUSDT", 100.0);
            workspace
        };
        assert_eq!(
            row_price(&workspace, DataSource::Binance, "BTCUSDT"),
            Some(100.0)
        );
    }

    #[test]
    fn a_hidden_chart_does_not_take_the_rows_price() {
        let mut workspace = empty_workspace(1);
        let hidden = price_chart(
            &mut workspace,
            DataSource::Binance,
            "BTCUSDT",
            101.0,
            crate::clock::now_ms(),
        );
        // The tab keeps one chart drawn: a second one gives the first something to hide behind.
        price_chart(
            &mut workspace,
            DataSource::Binance,
            "ETHUSDT",
            2_000.0,
            crate::clock::now_ms(),
        );
        workspace.hide_chart(hidden);
        assert!(workspace.charts[0].hidden, "the card is still in the tab");
        book_quote(&workspace, DataSource::Binance, "BTCUSDT", 100.0);

        assert_eq!(
            row_price(&workspace, DataSource::Binance, "BTCUSDT"),
            Some(100.0)
        );
    }

    #[test]
    fn a_replay_shows_history_and_leaves_the_rows_price_to_the_book() {
        let mut workspace = empty_workspace(1);
        let chart_id = price_chart(
            &mut workspace,
            DataSource::Binance,
            "BTCUSDT",
            101.0,
            crate::clock::now_ms(),
        );
        book_quote(&workspace, DataSource::Binance, "BTCUSDT", 100.0);
        workspace
            .replay_command(crate::model::ReplayCommand::Start {
                chart_id: Some(chart_id),
                at: crate::model::ReplayStart::First,
            })
            .expect("a replay");

        assert_eq!(
            row_price(&workspace, DataSource::Binance, "BTCUSDT"),
            Some(100.0)
        );
    }

    /// Two charts of one market draw the same trade, but their timeframes may hear of it at
    /// different moments: the newest arrival is the row's price.
    #[test]
    fn the_chart_of_a_market_that_heard_of_the_trade_last_says_the_price() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(1);
        // The charts of one market each with its own timeframe: a copy, not another `add`.
        let minute = price_chart(&mut workspace, DataSource::Binance, "BTCUSDT", 101.0, 1_000);
        let day = workspace.copy_chart(minute, &ctx).expect("a second chart");
        workspace.place_in_grid(day);
        let shared = workspace.shared_timeframe;
        let copy = workspace
            .charts
            .iter_mut()
            .find(|chart| chart.id == day)
            .expect("the copy");
        copy.candles = vec![candle(0, 102.0)];
        copy.note_arrival(shared, 2_000);
        book_quote(&workspace, DataSource::Binance, "BTCUSDT", 100.0);

        assert_eq!(
            row_price(&workspace, DataSource::Binance, "BTCUSDT"),
            Some(102.0)
        );
        // The other one is now the newer of the two.
        for (id, price, arrived) in [(minute, 101.0, 3_000), (day, 102.0, 2_500)] {
            let chart = workspace
                .charts
                .iter_mut()
                .find(|chart| chart.id == id)
                .expect("a chart");
            chart.candles = vec![candle(0, price)];
            chart.note_arrival(shared, arrived);
        }
        assert_eq!(
            row_price(&workspace, DataSource::Binance, "BTCUSDT"),
            Some(101.0)
        );
    }

    /// A copy is made aside before the grid places it, and a card the grid does not draw is not a
    /// price on screen: only a chart in a column says what its row shows.
    #[test]
    fn a_chart_the_grid_does_not_draw_does_not_take_the_rows_price() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(1);
        let drawn = price_chart(
            &mut workspace,
            DataSource::Binance,
            "BTCUSDT",
            101.0,
            crate::clock::now_ms(),
        );
        let aside = workspace.copy_chart(drawn, &ctx).expect("a copy");
        let shared = workspace.shared_timeframe;
        let copy = workspace
            .charts
            .iter_mut()
            .find(|chart| chart.id == aside)
            .expect("the copy");
        copy.candles = vec![candle(0, 120.0)];
        copy.note_arrival(shared, crate::clock::now_ms() + 1_000);
        book_quote(&workspace, DataSource::Binance, "BTCUSDT", 100.0);

        // Not in a column: the drawn chart's price is the market's.
        assert_eq!(
            row_price(&workspace, DataSource::Binance, "BTCUSDT"),
            Some(101.0)
        );
        // Placed, it is drawn, and its newer arrival says the price.
        workspace.place_in_grid(aside);
        assert_eq!(
            row_price(&workspace, DataSource::Binance, "BTCUSDT"),
            Some(120.0)
        );
    }

    /// A row's market may be spelled any way its source takes (`xbt/usd`, `BTC-USD`): the chart
    /// and the row still name one market.
    #[test]
    fn a_row_takes_the_price_of_its_chart_however_the_market_is_spelled() {
        let mut workspace = empty_workspace(1);
        price_chart(
            &mut workspace,
            DataSource::Kraken,
            "xbt/usd",
            101.0,
            crate::clock::now_ms(),
        );
        book_quote(&workspace, DataSource::Kraken, "BTC/USD", 100.0);

        assert_eq!(
            row_price(&workspace, DataSource::Kraken, "BTC/USD"),
            Some(101.0)
        );
    }

    /// The book can be empty for a market whose ticker is only polled: the chart still has its
    /// price, and it is current.
    #[test]
    fn a_chart_gives_its_row_a_price_the_ticker_feed_has_not_reached() {
        let mut workspace = empty_workspace(1);
        price_chart(
            &mut workspace,
            DataSource::Binance,
            "BTCUSDT",
            101.0,
            crate::clock::now_ms(),
        );

        let quote = ChartedPrices::of(&workspace)
            .quote(
                &workspace.quote_book,
                &InstrumentId::new(DataSource::Binance, "BTCUSDT"),
            )
            .expect("a quote");
        assert_eq!(quote.shown().last, Some(101.0));
        assert_eq!(quote.freshness, Freshness::Live);
        assert_eq!(
            quote.change_basis,
            Some(ChangeBasis::Rolling24h),
            "the row's move is measured as its market measures it"
        );
    }

    /// A perpetual and its spot pair are two markets: a chart of one never prices the other's row.
    #[test]
    fn a_perpetual_row_keeps_its_own_price_beside_a_spot_chart() {
        let mut workspace = empty_workspace(1);
        price_chart(
            &mut workspace,
            DataSource::Bybit,
            "BTCUSDT",
            101.0,
            crate::clock::now_ms(),
        );
        book_quote(&workspace, DataSource::Bybit, "BTCUSDT.P", 100.0);

        assert_eq!(
            row_price(&workspace, DataSource::Bybit, "BTCUSDT.P"),
            Some(100.0)
        );
        assert_eq!(
            row_price(&workspace, DataSource::Bybit, "BTCUSDT"),
            Some(101.0),
            "and the charted spot row takes its chart's price"
        );
    }

    /// A chart with no bars (still loading, or a market whose history failed) is no price: the
    /// book's answer stands.
    #[test]
    fn a_chart_with_no_bars_leaves_the_rows_price_to_the_book() {
        let ctx = egui::Context::default();
        let mut workspace = empty_workspace(1);
        workspace.add_chart_for(&InstrumentId::new(DataSource::Binance, "BTCUSDT"), &ctx);
        assert!(workspace.charts[0].candles.is_empty());
        book_quote(&workspace, DataSource::Binance, "BTCUSDT", 100.0);

        assert_eq!(
            row_price(&workspace, DataSource::Binance, "BTCUSDT"),
            Some(100.0)
        );
    }

    /// A provider's broken bar is a gap in its history, not a trade, and must not replace a good
    /// number the book holds. A market whose values may be at or below zero keeps its own.
    #[test]
    fn a_broken_bar_does_not_take_the_rows_price() {
        for (label, close) in [
            ("not a number", f64::NAN),
            ("infinite", f64::INFINITY),
            ("zero", 0.0),
            ("negative", -1.0),
        ] {
            let mut workspace = empty_workspace(1);
            price_chart(
                &mut workspace,
                DataSource::Binance,
                "BTCUSDT",
                close,
                crate::clock::now_ms(),
            );
            book_quote(&workspace, DataSource::Binance, "BTCUSDT", 100.0);
            assert_eq!(
                row_price(&workspace, DataSource::Binance, "BTCUSDT"),
                Some(100.0),
                "{label}"
            );
        }
        // A spread or the user's own series may be at or below zero.
        for source in [DataSource::Formula, DataSource::Custom] {
            assert!(usable_price(source, -0.5), "{source:?}");
            assert!(usable_price(source, 0.0), "{source:?}");
        }
    }

    /// A chart whose candles arrived at no time anyone recorded cannot be called current.
    #[test]
    fn a_chart_with_no_known_arrival_reads_stale_not_live() {
        let mut workspace = empty_workspace(1);
        price_chart(
            &mut workspace,
            DataSource::Binance,
            "BTCUSDT",
            101.0,
            crate::clock::now_ms(),
        );
        workspace.charts[0].last_data_ms = None;

        let quote = ChartedPrices::of(&workspace)
            .quote(
                &workspace.quote_book,
                &InstrumentId::new(DataSource::Binance, "BTCUSDT"),
            )
            .expect("a quote");
        assert_eq!(quote.last, Some(101.0));
        assert_eq!(quote.freshness, Freshness::Stale);
    }

    /// Every piece of text the workspace painted in a frame, with where it was put.
    fn painted_texts(
        workspace: &mut ChartWorkspace,
        paper: &Arc<Mutex<PaperHost>>,
    ) -> Vec<(String, egui::Pos2)> {
        fn collect(shape: &egui::Shape, found: &mut Vec<(String, egui::Pos2)>) {
            match shape {
                egui::Shape::Text(text) => found.push((text.galley.text().to_owned(), text.pos)),
                egui::Shape::Vec(shapes) => shapes.iter().for_each(|shape| collect(shape, found)),
                _ => {}
            }
        }
        let ctx = egui::Context::default();
        let mut found = Vec::new();
        // Two frames: egui sizes a panel as it first draws it, and fills it on the next.
        for _ in 0..2 {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(1200.0, 800.0),
                )),
                focused: true,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                workspace.ui(ui, paper);
            });
            output.textures_delta.clear();
            found.clear();
            for clipped in &output.shapes {
                collect(&clipped.shape, &mut found);
            }
        }
        found
    }

    /// The bug as the user saw it, through the workspace's own frame: the sidebar's quote lookup is
    /// what paints a row, so going back to the quote book there makes the row paint 46,901 again
    /// and this frame fails. The chart's price must be the only one of the two on screen.
    #[test]
    fn the_sidebar_paints_the_price_of_the_chart_beside_it() {
        let mut workspace = empty_workspace(1);
        let paper_store: SharedStore = Arc::new(Mutex::new(Store::open_in_memory().unwrap()));
        let paper = Arc::new(Mutex::new(PaperHost::load(paper_store)));
        let item = row(DataSource::Bybit, "BTCUSDT.P");
        let list = degenview_market_core::lock::lock(&workspace.watchlist).lists()[0].id;
        degenview_market_core::lock::lock(&workspace.watchlist)
            .add_to_list(list, item)
            .expect("a row");
        workspace.watchlist_pane.set_visible(true);
        price_chart(
            &mut workspace,
            DataSource::Bybit,
            "BTCUSDT.P",
            46_911.0,
            crate::clock::now_ms(),
        );
        book_quote(&workspace, DataSource::Bybit, "BTCUSDT.P", 46_901.0);

        let painted: Vec<String> = painted_texts(&mut workspace, &paper)
            .into_iter()
            .map(|(text, _)| text)
            .collect();
        assert!(
            painted.iter().any(|text| text == "46,911"),
            "the chart's price is on screen: {painted:?}"
        );
        assert!(
            !painted.iter().any(|text| text == "46,901"),
            "the book's older price is not: {painted:?}"
        );
    }
}
