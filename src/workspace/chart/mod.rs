//! One chart's market data: what it holds, how it fetches, and how older history is paged in.

pub(in crate::workspace) mod collection;
pub(in crate::workspace) mod context;
pub(in crate::workspace) mod drawing_sets;
pub(in crate::workspace) mod extended;
pub(in crate::workspace) mod listing;
pub(in crate::workspace) mod live;
pub(in crate::workspace) mod market_state;
pub(in crate::workspace) mod price;
pub(in crate::workspace) mod session;
pub(in crate::workspace) mod settings;
pub(in crate::workspace) mod snapshot;
pub(in crate::workspace) mod symbol_picker;
mod symbol_sync;

use super::PersistedChart;
use crate::host::portfolio::card::CardRuntime;
use crate::model::IndicatorConfig;
use crate::model::chart::countdown::{Countdown, CountdownInput};
use crate::model::chart::go_to::Moment;
use crate::model::chart::price_scale::PriceScaleMode;
use crate::model::overlay::OverlayList;
use crate::model::portfolio::card::PortfolioCard;
use crate::model::watchlist::WatchlistInstrument;
use crate::model::watchlist::quote::{Freshness, evaluate_freshness};
use crate::service::metatrader::Opening;
use crate::service::notify::Notify;
use crate::service::{self, LiveCandles};
use crate::store::chart_candle_cache::WriteKind;
use crate::ui::ReplayGap;
use crate::ui::{ChartCard, SeriesLine};
use degenview_market::error::{ErrorKind, ProviderError};
use degenview_market::venue::candles::Cancel;
use degenview_market::venue::candles::Refresh;
use degenview_market_core::market;
use degenview_market_core::market::feed::SETTLED_POLL;
use degenview_market_core::market::history::OlderHistory;
use degenview_market_core::market::live::{LiveFold, LiveMark};
use degenview_market_core::market::session::SessionMode;
use degenview_market_core::{DataSource, Kline, PmSeries, Timeframe};
use drawing_sets::ChartDrawings;
use eframe::egui;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

pub(super) use degenview_market_core::market::history::REFRESH_CANDLES as CANDLE_LIMIT;
pub(super) const REFRESH_INTERVAL: Duration = Duration::from_secs(5);
/// How long after one market or timeframe switch another one waits before its fetch is put on a
/// worker: the first switch goes at once, fast repeats replace the pending one, so the first and
/// last reach the provider and the intermediate switches are coalesced.
const SWITCH_DEBOUNCE: Duration = Duration::from_millis(200);
/// The most older pages an automatic script backfill collects before applying them in one
/// prepend, so a folded or slow source that returns few bars per page cannot stall it for minutes.
const OLDER_BATCH_PAGES: usize = 10;
/// How often a chart of a terminal on this computer is asked again: the terminal answers the
/// newest bars in about a millisecond, and has no feed to push them.
const TERMINAL_REFRESH_INTERVAL: Duration = Duration::from_secs(1);

/// A cancel check for the worker of `generation`: true once its owner moved to another
/// generation (another fetch or older page was asked, or the history was reset) or is gone.
fn cancellation(current: &std::sync::Weak<AtomicU64>, generation: u64) -> impl Fn() -> bool + Sync {
    let current = current.clone();
    move || {
        !current
            .upgrade()
            .is_some_and(|state| state.load(Ordering::Acquire) == generation)
    }
}
/// How often a rate-limited provider (one request every few seconds) is asked again, and how long
/// a chart is left alone after an error rather than spending the limiter on retries: the rationed
/// sources on any failure, and every source when it answered a rate limit.
const SLOW_REFRESH_INTERVAL: Duration = Duration::from_secs(15);
const SLOW_RETRY_INTERVAL: Duration = Duration::from_secs(45);

/// Whether a market costs requests its provider gives few of, so that a failure is not asked
/// again at once.
pub(super) fn is_rationed(source: DataSource, symbol: &str) -> bool {
    rationed_poll(source, symbol, None, SLOW_REFRESH_INTERVAL).is_some()
}

/// How long the rationed requests of one refresh take to earn, `paced` being what a request to a
/// provider that spaces them is given; `None` where none is rationed. A formula spends one on each
/// of its markets.
pub(super) fn rationed_poll(
    source: DataSource,
    symbol: &str,
    since_push: Option<Duration>,
    paced: Duration,
) -> Option<Duration> {
    source
        .request_sources(symbol)
        .into_iter()
        .filter_map(|source| {
            source
                .metered_poll(since_push)
                .or_else(|| service::is_paced(source).then_some(paced))
        })
        .reduce(|total, next| total + next)
}

/// A replay that leaves a chart fewer bars than this has it fetch older ones.
const REPLAY_CONTEXT: usize = 200;

#[cfg(test)]
type TestOlderFetch =
    Arc<dyn Fn(i64, Timeframe) -> Result<Vec<Kline>, ProviderError> + Send + Sync>;
#[cfg(test)]
type TestOlderAfterRead = Arc<dyn Fn() + Send + Sync>;

/// How far a chart is from holding the history a moment needs.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(super) enum Reach {
    /// It can move there: it holds the moment, or all the history there is.
    Ready,
    /// Older candles are on their way.
    Waiting,
    /// The provider did not answer.
    Failed,
}

/// One chart's runtime state: market data, fetch result, and view.
pub(super) struct Chart {
    pub(super) id: u64,
    pub(super) symbol: String,
    pub(super) source: DataSource,
    /// A timeframe of its own while the layout's are unlinked (see `workspace::timeframe`).
    pub(super) own_timeframe: Option<Timeframe>,
    pub(super) candles: Vec<Kline>,
    /// The candles are another choice's, standing in while the chart's own market has no history
    /// ([`Fetched::from_choices`]): drawn, but no price of this market (see `market_close`).
    borrowed_candles: bool,
    pub(super) loading: bool,
    pub(super) error: Option<ProviderError>,
    pub(super) last_fetch: Instant,
    /// The version of the user's series the last read was of (`service::custom::changes`).
    data_version: crate::service::custom::changes::Version,
    /// The `restated` of the version `candles` were read at.
    candles_restated: u64,
    /// The [`feed revision`](DataSource::feed_revision) of the candles held, and the one noted
    /// when the latest fetch was asked. Candles of another are no part of these.
    candles_feed: Option<u64>,
    fetch_feed: u64,
    pub(super) inbox: Option<Receiver<Result<Fetched, ProviderError>>>,
    /// What is known of the history behind the oldest candle, and the request for it, if any.
    pub(super) older: OlderHistory,
    pub(super) older_inbox: Option<OlderRequest>,
    /// Cancels an older page job that is queued or in flight (market or timeframe changed).
    older_generation: Arc<AtomicU64>,
    /// Older pages collected for an automatic script backfill, applied in one prepend.
    pub(super) older_batch: Option<OlderBatch>,
    /// History is wanted back to here, for a "Go to".
    pub(super) seek: Option<Moment>,
    pub(super) fetch_generation: Arc<AtomicU64>,
    /// Serializes generation bumps with a worker's generation check and cache write: either a
    /// cancellation lands first and the write is skipped, or the write finishes first and the
    /// cancellation follows it. Never held across the network.
    commit_gate: Arc<std::sync::Mutex<()>>,
    /// A market or timeframe switch whose fetch waits out the switch debounce.
    pub(super) pending_fetch: Option<PendingFetch>,
    /// Whether a non-empty answer has been accepted for the market/timeframe now shown. A
    /// failed, empty, cancelled or hidden initial load stays false so its retry asks for the
    /// initial count again.
    first_load_done: bool,
    /// A restarted eligible series needs a full-depth initial load, not the refresh tail; the
    /// cache is replaced only by that full answer.
    full_reload: bool,
    /// When the last switch was asked for, to coalesce rapid switches.
    last_switch: Option<Instant>,
    /// Tests only: a fixed clock for switch debounce and fetch timestamps.
    #[cfg(test)]
    test_now: Option<Instant>,
    /// Tests only: submitting a fetch records its plan instead of reaching the network.
    #[cfg(test)]
    offline_fetch: bool,
    /// Tests only: `(symbol, count, initial)` of each fetch actually submitted.
    #[cfg(test)]
    test_submits: Vec<(String, u32, bool)>,
    /// Tests only: when set, the next fetch answers with these bars instead of the network.
    #[cfg(test)]
    test_fetch: Option<Result<Vec<Kline>, ProviderError>>,
    /// Tests only: runs in a fetch worker after its answer was read and the first generation
    /// check passed, before the commit gate and cache write, so a test can race a cancellation
    /// against the write.
    #[cfg(test)]
    test_fetch_after_answer: Option<Arc<dyn Fn() + Send + Sync>>,
    /// Tests only: `end` cursor of each older-page request actually submitted.
    #[cfg(test)]
    test_older_ends: Vec<i64>,
    /// Tests only: replaces the provider page in an older-page worker.
    #[cfg(test)]
    test_older_fetch: Option<TestOlderFetch>,
    /// Tests only: runs in an older-page worker after the cache or network answer was read and
    /// the first generation check passed, before the commit gate and cache write, so a test can
    /// race a cancellation against the write.
    #[cfg(test)]
    test_older_after_read: Option<TestOlderAfterRead>,
    /// Tests only: how many older-page workers fell through to the network.
    #[cfg(test)]
    test_older_network_calls: Arc<AtomicU64>,
    pub(super) chart: ChartCard,
    pub(super) scale_mode: PriceScaleMode,
    /// Whether the price scale grows downward ("Invert scale"), set apart from the mode: the
    /// two combine.
    pub(super) scale_inverted: bool,
    /// Whether autoscale counts the price alone, leaving the overlays on the same scale out
    /// (the fork's "Ignore indicator scale"). A view, pushed to the card each frame.
    pub(super) ignore_indicator_scale: bool,
    /// The hours chosen for this chart, kept through markets and timeframes that have none.
    pub(super) session: SessionMode,
    /// The hours of the candles asked for: [`Self::session`] where the market and timeframe have
    /// it, else the regular session ([`session`]).
    pub(super) shown_session: SessionMode,
    pub(super) indicators: IndicatorConfig,
    /// What is drawn on the chart ([`drawing_sets`]).
    pub(super) drawings: ChartDrawings,
    pub(super) last_paper_quote: Option<(f64, Instant)>,
    /// Wall-clock time (epoch ms) the candles last arrived from the provider or its live feed.
    /// Paper trading stamps its quotes with this, never with the time they are read.
    pub(super) last_data_ms: Option<i64>,
    /// When the provider gave the newest candles: [`Self::last_data_ms`], or earlier for an
    /// answer served from what is held.
    provided_ms: Option<i64>,
    /// Wall-clock time (epoch ms) the candles are known to be current as of: when the last fetch
    /// that reached them was begun, or the last live candle arrived. Alerts close a bar by the
    /// clock only once the data covers its close.
    data_as_of_ms: Option<i64>,
    /// Wall-clock time (epoch ms) the fetch out was begun.
    fetch_began_ms: i64,
    /// The timeframe the candles held were fetched for. A timeframe chosen since is not theirs
    /// until its answer arrives, and nothing counts down a bar of a length the candles are not.
    data_timeframe: Option<Timeframe>,
    /// The candles held are a first look at the history (see [`Opening`]).
    partial: bool,
    series_publisher: Option<service::chart_series::ChartPublisher>,
    /// When (epoch ms) the live stream last broke. Only an answer whose request began after that
    /// accounts for what the break missed: the gap stands until one arrives.
    series_gap_since_ms: Option<i64>,
    /// Whether the provider's latest quote says the market is trading, asked for the sources
    /// that publish no hours ([`market_state`]).
    said_open: bool,
    /// The newest bar the live feed delivered: a refresh begun before it keeps it.
    pub(super) live: Option<LiveMark>,
    /// The socket drew a bar that closed since the last fetch, and the venue's own final figures
    /// of it are still to be asked for: the next refresh asks with a tail that reads past every
    /// cache (`Refresh::Forced`), once. Set by a later opening than [`Self::live`] holds, and
    /// taken by the fetch that follows it.
    pub(super) confirm_closed: bool,
    /// The live klines of the bucket forming, when the timeframe is folded from finer ones.
    pub(super) live_fold: LiveFold,
    /// The time of the newest trade drawn into the candles (`apply_trades`): an older one is not
    /// drawn, nor one older than the fetch now out (`fetch_began_ms`), which is left to its
    /// answer.
    pub(super) last_trade_ms: Option<i64>,
    /// Prediction markets: the choices charted together as lines, when there are several.
    pub(super) pm_series: Vec<PmSeries>,
    /// Markets compared on this chart, in visual order. Configuration only: their candles live in
    /// the workspace's `OverlayHub`. Nothing a script, alert, drawing or order reads looks here.
    pub(super) overlays: OverlayList,
    /// Provider artwork carried into watchlists without another metadata search.
    pub(super) image_url: Option<String>,
    /// A portfolio card instead of a market: `symbol` is the card's key and `source` a
    /// placeholder nothing reads. Cards never fetch, stream, trade or run scripts.
    pub(super) card: Option<PortfolioCard>,
    /// The card's own price demand and feeds, made the first frame it is drawn with an app that
    /// has portfolios (`ChartWorkspace::set_card_env`). Dropping it releases the demand.
    pub(super) card_runtime: Option<CardRuntime>,
    /// The chart is kept in the tab but not shown in the grid: a smaller preset hid it instead of
    /// deleting it, and a larger one brings it back. A hidden chart is in no column, fetches no
    /// candles, streams no live bar and runs no script until it is shown again.
    pub(super) hidden: bool,
    /// The visible scripts have been let out to run on the bars this series holds below
    /// [`market::history::SCRIPT_DEPTH`] (a failed, exhausted or partial backfill). A later older
    /// retry does not hold them back or drop what they drew; a fresh series resets this.
    scripts_settled: bool,
}

/// The market a chart shows, as undo puts it back: what names it and how it is titled, never the
/// candles, which are fetched again.
#[derive(Clone, PartialEq)]
pub(super) struct MarketState {
    pub(in crate::workspace) symbol: String,
    pub(in crate::workspace) source: DataSource,
    pub(in crate::workspace) title: Option<String>,
    pub(in crate::workspace) image_url: Option<String>,
    pub(in crate::workspace) pm_series: Vec<PmSeries>,
}

impl MarketState {
    /// Whether a chart showing this market can have indicators and scripts.
    pub(super) fn takes_indicators(&self) -> bool {
        self.source.takes_indicators()
    }
}

/// What one fetch brought back: the candles the chart reads, and for a multi-choice prediction
/// market each choice's own history.
pub(super) struct Fetched {
    candles: Vec<Kline>,
    /// The base candles of the newest candle's bucket (see [`service::LiveCandles`]).
    bars: Vec<Kline>,
    series: Vec<(String, Vec<Kline>)>,
    /// The number of newest candles the request asked for: an initial load and a refresh keep
    /// their own limits through the merge.
    limit: u32,
    /// The candles are not yet the chart's whole history: the rest is asked for next.
    opening: Option<Opening>,
    /// The candles are not the history of the chart's own market.
    borrowed: bool,
    /// When the provider gave the candles, read as the answer reaches the worker (see
    /// [`service::LiveCandles::age`]): a tab that is not drawn may collect it much later.
    provided_ms: i64,
}

impl Fetched {
    /// The candles are the history of the chart's own choice, `symbol`, or while it has none
    /// that of the first choice that has any; the rest only draw their lines.
    fn from_choices(
        source: DataSource,
        symbol: &str,
        histories: Vec<(String, Vec<Kline>)>,
        limit: u32,
    ) -> Result<Self, ProviderError> {
        let mut traded = histories.iter().filter(|(_, history)| !history.is_empty());
        let own = traded.clone().find(|(token, _)| token == symbol);
        let borrowed = own.is_none();
        let candles = own
            .or_else(|| traded.next())
            .map(|(_, history)| history.clone())
            .ok_or_else(|| ProviderError::new(source, ErrorKind::NoData))?;
        Ok(Self {
            borrowed,
            provided_ms: crate::clock::now_ms(),
            candles,
            bars: Vec::new(),
            series: histories,
            limit,
            opening: None,
        })
    }
}

/// A pending fetch of a fast market/timeframe switch, waiting out [`SWITCH_DEBOUNCE`].
pub(super) struct PendingFetch {
    deadline: Instant,
    source: DataSource,
    symbol: String,
    job: Box<dyn FnOnce() + Send>,
    /// Whether this was the first load when planned, and the number of bars it asks for.
    initial: bool,
    count: u32,
}

/// Older pages collected for an automatic script backfill, oldest first.
#[derive(Default)]
pub(super) struct OlderBatch {
    pub(super) bars: Vec<Kline>,
    pub(super) pages: usize,
}

impl Chart {
    pub(super) fn new(
        id: u64,
        symbol: impl Into<String>,
        source: DataSource,
        timeframe: Timeframe,
        ctx: &egui::Context,
    ) -> Self {
        let mut chart = Self::blank(id, symbol, source);
        chart.fetch(timeframe, ctx);
        chart
    }

    /// A chart that has not fetched yet, for callers that set up its prediction choices first.
    fn blank(id: u64, symbol: impl Into<String>, source: DataSource) -> Self {
        Self {
            id,
            symbol: symbol.into(),
            source,
            own_timeframe: None,
            candles: Vec::new(),
            borrowed_candles: false,
            loading: false,
            error: None,
            last_fetch: Instant::now(),
            data_version: Default::default(),
            candles_restated: 0,
            candles_feed: None,
            fetch_feed: 0,
            inbox: None,
            older: OlderHistory::default(),
            seek: None,
            older_inbox: None,
            older_generation: Arc::new(AtomicU64::new(0)),
            older_batch: None,
            fetch_generation: Arc::new(AtomicU64::new(0)),
            commit_gate: Arc::new(std::sync::Mutex::new(())),
            pending_fetch: None,
            first_load_done: false,
            full_reload: false,
            last_switch: None,
            #[cfg(test)]
            test_now: None,
            #[cfg(test)]
            offline_fetch: false,
            #[cfg(test)]
            test_submits: Vec::new(),
            #[cfg(test)]
            test_fetch: None,
            #[cfg(test)]
            test_fetch_after_answer: None,
            #[cfg(test)]
            test_older_ends: Vec::new(),
            #[cfg(test)]
            test_older_fetch: None,
            #[cfg(test)]
            test_older_after_read: None,
            #[cfg(test)]
            test_older_network_calls: Arc::new(AtomicU64::new(0)),
            chart: {
                let mut card = ChartCard::default();
                card.offer_go_to();
                card
            },
            scale_mode: PriceScaleMode::default(),
            scale_inverted: false,
            ignore_indicator_scale: false,
            session: SessionMode::Regular,
            shown_session: SessionMode::Regular,
            indicators: IndicatorConfig::default(),
            drawings: ChartDrawings::default(),
            last_paper_quote: None,
            last_data_ms: None,
            provided_ms: None,
            data_as_of_ms: None,
            fetch_began_ms: 0,
            data_timeframe: None,
            partial: false,
            series_publisher: None,
            series_gap_since_ms: None,
            said_open: false,
            live: None,
            confirm_closed: false,
            live_fold: LiveFold::default(),
            last_trade_ms: None,
            pm_series: Vec::new(),
            overlays: OverlayList::new(),
            image_url: None,
            card: None,
            card_runtime: None,
            hidden: false,
            scripts_settled: false,
        }
    }

    /// A portfolio card. It has no market data, so it never fetches.
    pub(super) fn portfolio_card(id: u64, card: PortfolioCard) -> Self {
        let mut chart = Self::blank(id, card.key(), DataSource::Binance);
        chart.card = Some(card);
        chart
    }

    /// Whether this is a market chart (candles, indicators, alerts, scripts) rather than a
    /// portfolio card. Every loop that reads market data skips the cards.
    pub(super) fn is_market(&self) -> bool {
        self.card.is_none()
    }

    /// Whether a tab may hold a second one: a market chart. A portfolio card and a CoinMarketCap
    /// gauge show one thing there is only one of.
    pub(super) fn can_copy(&self) -> bool {
        self.is_market() && self.source != DataSource::CoinMarketCap
    }

    /// Whether the source answered that it lists no such market: nothing to stream, and some
    /// venues close the whole connection that asks.
    pub(super) fn is_unlisted(&self) -> bool {
        self.error
            .as_ref()
            .is_some_and(ProviderError::is_unknown_symbol)
    }

    /// Whether indicators and scripts can be put on this chart: a market chart whose source has
    /// a price to study (not a prediction market or a CoinMarketCap gauge).
    pub(super) fn takes_indicators(&self) -> bool {
        self.is_market() && self.source.takes_indicators()
    }

    /// The name shown for the chart: an explicit display title, else its provider symbol.
    pub(super) fn display_title(&self) -> String {
        if let Some(card) = &self.card {
            return card.kind.display_title().to_owned();
        }
        self.chart
            .title()
            .map_or_else(|| self.source.display_symbol(&self.symbol), str::to_owned)
    }

    /// What the chart's market is called beside a figure or an order: its symbol as the venue
    /// writes it, or the chart's title where the id says nothing.
    pub(super) fn market_name(&self) -> String {
        if self.source.is_opaque(&self.symbol) {
            self.display_title()
        } else {
            self.source.display_symbol(&self.symbol)
        }
    }

    /// What the symbol picker searches for when it opens on this chart: the market's own ticker,
    /// or for a DEX pair (whose id is an address) its base token. Nothing for a market the picker
    /// does not list.
    pub(super) fn picker_query(&self) -> String {
        match self.source {
            DataSource::Binance
            | DataSource::Coinbase
            | DataSource::Okx
            | DataSource::Kraken
            | DataSource::Bybit
            | DataSource::Bitget
            | DataSource::KuCoin
            | DataSource::BingX
            | DataSource::Gate
            | DataSource::Mexc
            | DataSource::Bitvavo
            | DataSource::Bitstamp
            | DataSource::Bitpanda
            | DataSource::Robinhood
            | DataSource::CoinGecko
            | DataSource::Alpaca
            | DataSource::Yahoo
            | DataSource::Ibkr
            | DataSource::Moex
            | DataSource::Bcs
            | DataSource::Oanda
            | DataSource::Tiingo
            | DataSource::TwelveData
            | DataSource::DxFeed
            | DataSource::Biquote
            | DataSource::MetaTrader
            | DataSource::Deriv
            | DataSource::Vci
            | DataSource::CryptoCap
            | DataSource::Custom => self.source.display_symbol(&self.symbol),
            DataSource::Hyperliquid if !self.source.is_opaque(&self.symbol) => {
                self.source.display_symbol(&self.symbol)
            }
            DataSource::DexScreener | DataSource::Hyperliquid => {
                self.source.base_asset(&self.display_title())
            }
            // With its venues, so that it reads as the same formula again.
            DataSource::Formula => self.symbol.clone(),
            DataSource::Polymarket | DataSource::Kalshi | DataSource::CoinMarketCap => {
                String::new()
            }
        }
    }

    /// Titles a prediction market and sets the choices it draws as lines (none for a single one).
    pub(super) fn set_prediction(&mut self, title: String, series: Vec<PmSeries>) {
        self.chart.set_title(Some(title));
        self.pm_series = if series.len() > 1 { series } else { Vec::new() };
    }

    /// Applies the display metadata retained by a watchlist row.
    pub(super) fn apply_watchlist_metadata(&mut self, item: &WatchlistInstrument) {
        let source = item.instrument.source;
        self.chart.set_title(
            (source.is_opaque(&item.instrument.symbol) || source.is_prediction_market()).then(
                || {
                    item.display_name
                        .clone()
                        .unwrap_or_else(|| item.name.clone())
                },
            ),
        );
        self.image_url = item.image_url.clone();
    }

    /// Replaces the market-specific state while preserving this card's presentation settings.
    /// A market that takes no indicators leaves the chart without the ones it had.
    pub(super) fn replace_market(&mut self, item: &WatchlistInstrument) {
        let from = self.drawing_market();
        self.symbol = item.instrument.symbol.clone();
        self.source = item.instrument.source;
        self.apply_watchlist_metadata(item);
        self.clear_market_data();
        self.file_drawings(&from);
        if !self.source.takes_indicators() {
            self.indicators = IndicatorConfig::default();
            self.chart.set_pine_instances(Vec::new());
        }
    }

    /// What names this chart's market, to put back when a replacement is undone.
    pub(super) fn market_state(&self) -> MarketState {
        MarketState {
            symbol: self.symbol.clone(),
            source: self.source,
            title: self.chart.title().map(str::to_owned),
            image_url: self.image_url.clone(),
            pm_series: self.pm_series.clone(),
        }
    }

    /// Puts `state` on the chart, dropping the candles of the market it had, and returns what the
    /// chart showed. The caller reloads the candles.
    pub(super) fn swap_market(&mut self, state: MarketState) -> MarketState {
        let current = self.market_state();
        let from = self.drawing_market();
        self.symbol = state.symbol;
        self.source = state.source;
        self.chart.set_title(state.title);
        self.image_url = state.image_url;
        self.clear_market_data();
        self.file_drawings(&from);
        self.pm_series = state.pm_series;
        current
    }

    /// Advances the fetch generation under the commit gate, cancelling the previous job and
    /// returning the new generation.
    fn advance_fetch_generation(&mut self) -> u64 {
        let _gate = degenview_market_core::lock::lock(&self.commit_gate);
        self.fetch_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Advances the older-page generation under the commit gate.
    fn advance_older_generation(&mut self) -> u64 {
        let _gate = degenview_market_core::lock::lock(&self.commit_gate);
        self.older_generation.fetch_add(1, Ordering::AcqRel) + 1
    }

    /// Cancels the older-page job in flight under the commit gate.
    fn cancel_older_generation(&mut self) {
        let _gate = degenview_market_core::lock::lock(&self.commit_gate);
        self.older_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Cancels both the candle fetch and the older-page job under the commit gate.
    fn cancel_generations(&mut self) {
        let _gate = degenview_market_core::lock::lock(&self.commit_gate);
        self.fetch_generation.fetch_add(1, Ordering::AcqRel);
        self.older_generation.fetch_add(1, Ordering::AcqRel);
    }

    /// Drops the candles held and all that came of asking for them: they answer a market or
    /// timeframe the chart is leaving, and so do the error shown and the request still out. The
    /// caller fetches.
    pub(super) fn forget_candles(&mut self) {
        let had_candles = !self.candles.is_empty();
        self.candles.clear();
        if had_candles {
            self.chart.note_candles_changed();
        }
        // The old market's or timeframe's answer must not reach this one.
        self.cancel_generations();
        self.pending_fetch = None;
        self.first_load_done = false;
        self.full_reload = false;
        self.chart.forget_script_outputs_cache();
        self.chart.set_scripts_waiting(false);
        self.candles_feed = None;
        self.series_publisher = None;
        self.series_gap_since_ms = None;
        self.data_as_of_ms = None;
        self.provided_ms = None;
        self.borrowed_candles = false;
        self.error = None;
        self.inbox = None;
        self.loading = false;
        self.last_data_ms = None;
        self.data_timeframe = None;
        self.partial = false;
        self.seek = None;
        self.forget_live();
        self.reset_history();
    }

    /// Drops every request in flight or about to be started (a hidden chart is not watched).
    pub(super) fn cancel_requests(&mut self) {
        self.cancel_generations();
        self.pending_fetch = None;
        self.inbox = None;
        self.loading = false;
        // A chart hidden before its first answer retries as an initial load when shown again;
        // one that already has bars keeps its loaded state.
        if self.candles.is_empty() {
            self.first_load_done = false;
        }
        self.older_inbox = None;
        self.older_batch = None;
        self.older.abandoned();
        self.chart.forget_script_outputs_cache();
        // The wait is recomputed from the history when the chart is shown again: a hidden chart
        // keeps whether its scripts were already settled so unhiding cannot run them early.
    }

    #[cfg(test)]
    pub(super) fn set_test_now(&mut self, now: Option<Instant>) {
        self.test_now = now;
    }

    #[cfg(test)]
    pub(super) fn go_offline(&mut self) {
        self.offline_fetch = true;
    }

    #[cfg(test)]
    pub(super) fn answer_next_fetch_with(&mut self, bars: Vec<Kline>) {
        self.offline_fetch = false;
        self.test_fetch = Some(Ok(bars));
    }

    #[cfg(test)]
    pub(super) fn answer_next_fetch_with_error(&mut self, error: ProviderError) {
        self.offline_fetch = false;
        self.test_fetch = Some(Err(error));
    }

    fn now(&self) -> Instant {
        #[cfg(test)]
        if let Some(now) = self.test_now {
            return now;
        }
        Instant::now()
    }

    /// How long the chart has waited for the first answer to what it shows now, `None` when it is
    /// not waiting. A refresh is no wait: a market that answered with no candles has answered,
    /// however often it is asked again. Each request begins a wait of its own, so a change of
    /// market or timeframe starts afresh.
    pub(super) fn awaited_for(&self) -> Option<Duration> {
        (self.loading && self.last_data_ms.is_none()).then(|| self.last_fetch.elapsed())
    }

    fn clear_market_data(&mut self) {
        self.chart.set_series(Vec::new());
        self.pm_series.clear();
        self.last_paper_quote = None;
        self.forget_candles();
    }

    /// Everything a session or a layout keeps of the chart, and a copy of it is made from.
    pub(super) fn persisted(&self) -> PersistedChart {
        PersistedChart {
            id: self.id,
            symbol: self.symbol.clone(),
            source: self.source,
            timeframe: self.own_timeframe,
            log_scale: self.scale_mode.is_logarithmic(),
            scale_mode: Some(self.scale_mode),
            scale_inverted: self.scale_inverted,
            ignore_indicator_scale: self.ignore_indicator_scale,
            session: self.session,
            y_zoom: self.chart.y_zoom(),
            indicators: self.indicators,
            appearance: self.chart.appearance(),
            drawings: self.stored_drawings(),
            pine_instances: self.chart.pine_instances().to_vec(),
            candle_count: self.chart.visible_candles() as i64,
            viewport: self.chart.saved_viewport(),
            title: self.chart.title().map(str::to_owned),
            pm_series: self.pm_series.clone(),
            image_url: self.image_url.clone(),
            card: self.card,
            overlays: self.overlays.clone(),
            legend_collapsed: self.chart.legend_collapsed(),
            hidden: self.hidden,
        }
    }

    pub(super) fn restored(
        saved: PersistedChart,
        timeframe: Timeframe,
        ctx: &egui::Context,
    ) -> Self {
        let (indicators, instances) = saved.opened_studies();
        let scale_mode = saved.price_scale_mode();
        let mut chart = Self::blank(saved.id, saved.symbol, saved.source);
        chart.card = saved.card;
        chart.hidden = saved.hidden;
        chart.chart.set_title(saved.title);
        chart.pm_series = saved.pm_series;
        chart.overlays = saved.overlays;
        chart.image_url = saved.image_url;
        chart.own_timeframe = saved.timeframe;
        // Before the fetch, which asks for its hours.
        chart.session = saved.session;
        // A chart a smaller preset hid is kept for a larger one, not watched: it fetches nothing
        // until it is shown again, which asks for its candles then.
        if !chart.hidden {
            chart.fetch(saved.timeframe.unwrap_or(timeframe), ctx);
        }
        chart.scale_mode = scale_mode;
        chart.scale_inverted = saved.scale_inverted;
        chart.ignore_indicator_scale = saved.ignore_indicator_scale;
        chart.chart.set_y_zoom(saved.y_zoom);
        chart.chart.set_appearance(saved.appearance);
        chart.chart.set_pine_instances(instances);
        chart.chart.set_legend_collapsed(saved.legend_collapsed);
        chart.chart.set_visible_candles(saved.candle_count as usize);
        chart.chart.restore_viewport(saved.viewport);
        chart.indicators = indicators;
        chart.set_stored_drawings(saved.drawings);
        chart
    }

    pub(super) fn fetch(&mut self, timeframe: Timeframe, ctx: &egui::Context) {
        self.fetch_with(timeframe, ctx, false);
    }

    /// A market or timeframe switch: the first one is fetched at once, and repeats within
    /// [`SWITCH_DEBOUNCE`] replace a pending request, so intermediate switches never reach the
    /// provider and the first and last do.
    pub(super) fn fetch_switch(&mut self, timeframe: Timeframe, ctx: &egui::Context) {
        self.fetch_with(timeframe, ctx, true);
    }

    fn fetch_with(&mut self, timeframe: Timeframe, ctx: &egui::Context, switch: bool) {
        // A hidden chart is kept in the tab, not watched: nothing is asked of the provider for
        // it, whatever asked (a restore, a timeframe change, a market change).
        if !self.is_market() || self.hidden {
            return;
        }
        let now = self.now();
        let debounce = switch
            && self
                .last_switch
                .is_some_and(|at| now.saturating_duration_since(at) < SWITCH_DEBOUNCE);
        if switch {
            self.last_switch = Some(now);
        }
        crate::perf::count("fetch_requested", 1);
        // A bar the socket closed since the last fetch is confirmed by this one: the venue is
        // asked with a tail that reads past every cache, and the flag goes here so that no later
        // fetch reads it again.
        let refresh = if self.take_confirm() {
            Refresh::Forced
        } else {
            Refresh::Cached
        };
        let (sender, receiver) = mpsc::channel();
        let symbol = self.symbol.clone();
        let job_symbol = symbol.clone();
        let source = self.source;
        self.show_session_of(timeframe);
        let market = self.venue_symbol();
        self.publish_series(timeframe, now);
        let initial = !self.first_load_done;
        let choices = self.pm_series.clone();
        let holds_none = self.candles.is_empty();
        // The cache handle and eligibility are read on the caller's side; the worker checks them
        // again (and the clear generation) before reading or storing a bar.
        let cache = crate::service::candle_cache::CacheAccess::for_current();
        let cache_key = cache.key_if_eligible(
            source,
            &symbol,
            self.shown_session,
            timeframe,
            choices.is_empty(),
        );
        let read_key = (initial && holds_none).then(|| cache_key.clone()).flatten();
        let reload_full = self.full_reload && cache_key.is_some();
        // A refresh is written to the cache before the chart sees its answer. Its open times at
        // request time let the worker tell whether that answer leaves a gap from the held series
        // (which the chart treats as a restart): such a tail must not be upserted into the old
        // cached series.
        let refresh_held: Option<Arc<[i64]>> = (cache_key.is_some() && !initial && !reload_full)
            .then(|| {
                self.candles
                    .iter()
                    .map(|bar| bar.open_time)
                    .collect::<Vec<_>>()
                    .into()
            });
        let newest = if initial {
            let usual =
                source.opening_candles(service::chart_series::initial_count_of(&market, timeframe));
            // An eligible initial load (including a full reload after a restarted history)
            // fills the cache's window in one go where the source is fast (its usual initial
            // load is already the larger INITIAL_CANDLES); paced, folded and short-page sources
            // keep their smaller count and skip extra requests.
            if cache_key.is_some() && usual >= market::history::INITIAL_CANDLES {
                usual.max(market::history::SCRIPT_DEPTH as u32)
            } else {
                usual
            }
        } else {
            source.opening_candles(CANDLE_LIMIT)
        };
        let count = market::history::refresh_count(source, &symbol, self.candles.len(), newest);
        crate::perf::count("fetch_requested_bars", count as u64);
        self.fetch_feed = source.feed_revision(&symbol);
        let request_feed = self.fetch_feed;
        // Noted before the read, so that what arrives during it is read again.
        self.data_version = crate::service::custom::changes::version_of(source, &symbol);
        self.chart.set_market(source, &symbol, timeframe);
        let repaint = Notify::from(ctx);
        #[cfg(test)]
        let test_fetch = self.test_fetch.clone();
        #[cfg(test)]
        let test_fetch_after_answer = self.test_fetch_after_answer.clone();

        let generation = self.advance_fetch_generation();
        let current = Arc::downgrade(&self.fetch_generation);
        let commit_gate = self.commit_gate.clone();
        let limit = count;
        let job = move || {
            if !current
                .upgrade()
                .is_some_and(|state| state.load(Ordering::Acquire) == generation)
            {
                crate::perf::count("fetch_stale_start", 1);
                return;
            }
            let cancel_flag = cancellation(&current, generation);
            let cancel = Cancel::new(&cancel_flag);
            // Counted here, after the generation check: a replaced debounce or a cancelled job
            // never reaches the provider and is not an initial/refresh request.
            if initial {
                crate::perf::count("fetch_initial_requests", 1);
                crate::perf::count("fetch_initial_bars", count as u64);
            } else {
                crate::perf::count("fetch_refresh_requests", 1);
                crate::perf::count("fetch_refresh_bars", count as u64);
            }
            // A cache hit is only of the feed this request was asked on: if the feed changed
            // since, the cached series is of another feed and must not stand in for this one.
            let cached = read_key.as_ref().and_then(|key| {
                (source.feed_revision(&job_symbol) == request_feed)
                    .then(|| {
                        let bars = cache.load(key, market::history::SCRIPT_DEPTH);
                        (!bars.is_empty()).then(|| (key.clone(), bars))
                    })
                    .flatten()
            });
            if read_key.is_some() {
                crate::perf::count(
                    if cached.is_some() {
                        "candle_cache_hit"
                    } else {
                        "candle_cache_miss"
                    },
                    1,
                );
            }
            let cache_hit = cached.is_some();
            let result = if let Some((_, bars)) = cached {
                let bars_len = bars.len() as u32;
                Ok(Fetched {
                    candles: bars,
                    bars: Vec::new(),
                    series: Vec::new(),
                    limit: count.max(bars_len),
                    // Shown at once, but kept bars are not current: `partial` asks for a network
                    // refresh next frame and nothing treats them as live.
                    opening: Some(Opening::Kept),
                    borrowed: false,
                    provided_ms: crate::clock::now_ms(),
                })
            } else if choices.is_empty() {
                let fetch = |count| {
                    service::fetch_klines_live_until(
                        &market,
                        timeframe,
                        count,
                        refresh,
                        Some(cancel),
                    )
                };
                let answered = {
                    #[cfg(test)]
                    let injected = test_fetch
                        .clone()
                        .map(|bars| bars.map(|candles| (LiveCandles::from(candles), None)));
                    #[cfg(not(test))]
                    let injected: Option<
                        Result<(LiveCandles, Option<Opening>), ProviderError>,
                    > = None;
                    match injected {
                        Some(answer) => answer,
                        None if source == DataSource::MetaTrader => service::metatrader::bridge()
                            .chart_candles(&market, timeframe, count, holds_none, fetch),
                        None => fetch(count).map(|live| (live, None)),
                    }
                };
                answered.map(|(live, opening)| Fetched {
                    candles: live.candles,
                    bars: live.bars,
                    series: Vec::new(),
                    limit,
                    opening,
                    borrowed: false,
                    provided_ms: crate::clock::now_ms() - live.age.as_millis() as i64,
                })
            } else {
                service::fetch_choices_until(source, &choices, timeframe, count, Some(cancel))
                    .and_then(|histories| {
                        Fetched::from_choices(source, &job_symbol, histories, limit)
                    })
            };
            if !current
                .upgrade()
                .is_some_and(|state| state.load(Ordering::Acquire) == generation)
            {
                crate::perf::count("fetch_stale_result", 1);
                return;
            }
            #[cfg(test)]
            if let Some(after) = &test_fetch_after_answer {
                after();
            }
            let committed = {
                let _gate = degenview_market_core::lock::lock(&commit_gate);
                if !current
                    .upgrade()
                    .is_some_and(|state| state.load(Ordering::Acquire) == generation)
                {
                    false
                } else {
                    if !cache_hit
                        && source.feed_revision(&job_symbol) == request_feed
                        && let Ok(fetched) = &result
                        && let Some(key) = &cache_key
                    {
                        let gap = refresh_held.as_deref().is_some_and(|held| {
                            refresh_leaves_gap(held, &fetched.candles, limit as usize)
                        });
                        if reload_full {
                            // The series restarted: the full-depth answer replaces what the
                            // cache held.
                            cache.replace(key, &fetched.candles);
                        } else if gap {
                            // The refresh answer left a gap from the history held, so the chart
                            // is about to treat the series as restarted and reload it in full.
                            // Writing this partial tail into the old series would leave a mix of
                            // stale bars and the new tail; invalidate the old series instead and
                            // let the full reload write the fresh one.
                            cache.remove(key);
                        } else {
                            cache.store(
                                key,
                                &fetched.candles,
                                if initial {
                                    WriteKind::Initial
                                } else {
                                    WriteKind::Refresh
                                },
                            );
                        }
                    }
                    true
                }
            };
            if !committed {
                crate::perf::count("fetch_stale_result", 1);
                return;
            }
            let _ = sender.send(result);
            repaint.notify();
        };

        // Refreshed again by `flush_pending_fetch` when a debounced job is actually sent.
        self.last_fetch = now;
        self.fetch_began_ms = crate::clock::now_ms();
        if debounce {
            crate::perf::count("fetch_debounced", 1);
            if self
                .pending_fetch
                .replace(PendingFetch {
                    deadline: now + SWITCH_DEBOUNCE,
                    source,
                    symbol: self.symbol.clone(),
                    job: Box::new(job),
                    initial,
                    count,
                })
                .is_some()
            {
                crate::perf::count("fetch_debounce_replaced", 1);
            }
        } else {
            self.pending_fetch = None;
            self.submit_fetch_job(source, &symbol, Box::new(job), initial, count);
        }

        self.inbox = Some(receiver);
        self.loading = true;
    }

    /// Sends a planned fetch job now, or records it in tests instead of reaching the network.
    fn submit_fetch_job(
        &mut self,
        source: DataSource,
        symbol: &str,
        job: Box<dyn FnOnce() + Send>,
        initial: bool,
        count: u32,
    ) {
        crate::perf::count("fetch_submit", 1);
        let _ = (initial, count);
        #[cfg(test)]
        self.test_submits.push((symbol.to_owned(), count, initial));
        #[cfg(test)]
        if self.offline_fetch {
            return;
        }
        service::work_queue::submit_for_market(source, symbol, job);
    }

    /// Starts a debounced fetch whose wait is over, updating the request's timestamps to the
    /// actual launch, and keeps the frame loop awake for one still waiting.
    pub(super) fn flush_pending_fetch(&mut self, ctx: &egui::Context, now: Instant) {
        let Some(pending) = &self.pending_fetch else {
            return;
        };
        if now < pending.deadline {
            ctx.request_repaint_after(pending.deadline.saturating_duration_since(now));
            return;
        }
        let PendingFetch {
            source,
            symbol,
            job,
            initial,
            count,
            ..
        } = self.pending_fetch.take().expect("checked above");
        crate::perf::count("fetch_debounce_flush", 1);
        // The job reaches the provider now, not when it was planned: freshness, live-bar guards
        // and the next refresh count from this launch.
        self.last_fetch = now;
        self.fetch_began_ms = crate::clock::now_ms();
        self.data_version = crate::service::custom::changes::version_of(source, &symbol);
        self.submit_fetch_job(source, &symbol, job, initial, count);
    }

    /// Makes the chart's unconstructed bars available to alerts of the same live dataset.
    pub(super) fn publish_series(&mut self, timeframe: Timeframe, now: Instant) {
        // A hidden chart is not watched: it publishes nothing and holds no publication.
        // A multi-choice chart can substitute another outcome's bars for its base symbol.
        if self.hidden || !self.is_market() || !self.pm_series.is_empty() {
            self.series_publisher = None;
            return;
        }
        let market = self.venue_symbol();
        if self
            .series_publisher
            .as_ref()
            .is_none_or(|publisher| !publisher.matches(&market, timeframe))
        {
            self.series_publisher = Some(service::chart_series::ChartPublisher::new(
                market, timeframe, now,
            ));
        }
        let bars = if self.data_timeframe == Some(timeframe) {
            self.candles.as_slice()
        } else {
            &[]
        };
        let revision = self.chart.candles_revision();
        if let Some(publisher) = &self.series_publisher {
            let warmed = bars.len() >= market::history::SCRIPT_DEPTH
                || self.older.is_exhausted()
                || !service::pages_back(self.source, timeframe);
            let start = bars
                .len()
                .saturating_sub(market::history::SCRIPT_DEPTH + market::history::PAGE);
            let stream_gap = self
                .series_gap_since_ms
                .map(|_| ProviderError::interrupted(self.source));
            publisher.publish_revision(
                now,
                &bars[start..],
                revision,
                self.candles_restated,
                self.candles_feed.unwrap_or_default(),
                self.error.as_ref().or(stream_gap.as_ref()),
                service::chart_series::Freshness {
                    as_of_ms: self.data_as_of_ms,
                    gap: self.series_gap_since_ms.is_some(),
                },
                warmed,
            );
        }
    }

    /// How long after a fetch began the next one is due at `now_ms`.
    pub(super) fn refresh_after(&self, now_ms: i64) -> Duration {
        let cadence = self.refresh_cadence();
        if let Some(error) = &self.error {
            // A failed fetch is asked again as soon as any other, open market or not; where
            // requests are rationed, and where the provider itself said they came too fast, it is
            // left alone rather than spending them on retries. A `429` waits the long interval on
            // every source: asked again in five seconds the storm only re-arms itself.
            return if error.is_rate_limited() || is_rationed(self.source, &self.symbol) {
                cadence.max(SLOW_RETRY_INTERVAL)
            } else {
                cadence
            };
        }
        if self
            .source
            .bars_are_settled(&self.symbol, self.shown_session, now_ms)
        {
            cadence.max(SETTLED_POLL)
        } else {
            cadence
        }
    }

    /// Records that candles for `timeframe` have just arrived, from a refresh or the live feed.
    /// The newest candle is what a countdown reads, so a live bar accepted for the timeframe is
    /// a bar of it even while the history behind it is still on its way. The card learns the
    /// timeframe here too: a snapshot of a chart no frame has drawn since reads it.
    pub(super) fn note_arrival(&mut self, timeframe: Timeframe, now_ms: i64) {
        self.chart.set_timeframe(timeframe);
        self.last_data_ms = Some(now_ms);
        self.provided_ms = Some(now_ms);
        self.data_timeframe = Some(timeframe);
    }

    /// A live candle arrived at `now_ms`: the candles are current as of then.
    pub(super) fn note_live_arrival(&mut self, timeframe: Timeframe, now_ms: i64) {
        self.data_as_of_ms = self.data_as_of_ms.max(Some(now_ms));
        self.note_arrival(timeframe, now_ms);
    }

    /// How often the source is asked for candles while it answers.
    fn refresh_cadence(&self) -> Duration {
        let since_push = self.live.map(|mark| mark.age());
        rationed_poll(self.source, &self.symbol, since_push, SLOW_REFRESH_INTERVAL).unwrap_or(
            if self.source.reads_terminal(&self.symbol) {
                TERMINAL_REFRESH_INTERVAL
            } else {
                REFRESH_INTERVAL
            },
        )
    }

    /// The time the forming bar has left, for a chart of `timeframe` at `now_ms`, or `None` where
    /// the chart has nothing to promise: the setting is off, a replay cuts it, or the data is not
    /// a live bar of this timeframe (see [`Countdown::resolve`]).
    pub(super) fn bar_countdown(
        &self,
        timeframe: Timeframe,
        replay: bool,
        now_ms: i64,
    ) -> Option<Countdown> {
        let appearance = self.chart.appearance();
        if !appearance.canvas.bar_countdown || self.data_timeframe != Some(timeframe) {
            return None;
        }
        Countdown::resolve(&CountdownInput {
            chart_type: self.chart.effective_chart_type(self.source),
            source: self.source,
            symbol: &self.symbol,
            timeframe,
            session: self.shown_session,
            newest: self.candles.last(),
            now_ms,
            data_age_ms: self.last_data_ms.map(|at| now_ms - at),
            refresh_ms: self.refresh_cadence().as_millis() as i64,
            replay,
            said_open: self.said_open,
        })
    }

    /// Forgets what the live feed delivered: the candles are another market's or timeframe's.
    pub(super) fn forget_live(&mut self) {
        self.live = None;
        self.confirm_closed = false;
        self.live_fold.reset();
        self.last_trade_ms = None;
    }

    /// Whether there is a bar the venue must still confirm: the socket drew it closed, and the
    /// market is open — a settled one closes nothing, so nothing is asked of it. The refresh loop
    /// takes this as its cue, before the cadence is up.
    pub(super) fn confirm_due(&self, now_ms: i64) -> bool {
        self.confirm_closed
            && !self
                .source
                .bars_are_settled(&self.symbol, self.shown_session, now_ms)
    }

    /// Takes the closed bar's confirmation, if there is one to take: the fetch that follows asks
    /// the venue once with a tail that reads past every cache, and no later fetch repeats it.
    pub(super) fn take_confirm(&mut self) -> bool {
        let due = self.confirm_due(crate::clock::now_ms());
        self.confirm_closed = false;
        due
    }

    /// Whether the refresh loop should fetch again: a request is not out, the time is up, and the
    /// last answer was not that the source has no such timeframe, which asking again cannot
    /// change. A bar the socket closed asks at once, whatever the cadence says. The market and the
    /// timeframe are fetched when they change, whatever this says.
    pub(super) fn refresh_due(&self) -> bool {
        self.is_market()
            && !self.hidden
            && self.inbox.is_none()
            && (self.confirm_due(crate::clock::now_ms())
                || self.has_news()
                || (self.partial && self.error.is_none())
                || (self.full_reload && self.error.is_none())
                || self.last_fetch.elapsed() >= self.refresh_after(crate::clock::now_ms()))
            && !self
                .error
                .as_ref()
                .is_some_and(ProviderError::is_unsupported_interval)
    }

    /// Tells the card whether the user's series on it has gone quiet. A provider's market says
    /// that through its fetches.
    pub(super) fn mark_stale(&mut self, now_ms: i64) {
        // A formula's is as old as the oldest of the data it is made with.
        let stale = self.source.own_series(&self.symbol).iter().any(|series| {
            crate::service::custom::changes::known_ms(series, now_ms).is_some_and(|known| {
                evaluate_freshness((series, DataSource::Custom), known, now_ms) == Freshness::Stale
            })
        });
        self.chart.set_stale(stale);
    }

    /// Whether the user's series on the chart changed since it was last read.
    fn has_news(&self) -> bool {
        (self.source.restates_history(&self.symbol) || self.source == DataSource::MetaTrader)
            && crate::service::custom::changes::version_of(self.source, &self.symbol).any
                != self.data_version.any
    }

    /// The candles held are of a feed no longer served: only a refresh may touch them.
    pub(in crate::workspace) fn of_another_feed(&self) -> bool {
        self.candles_feed
            .is_some_and(|held| held != self.source.feed_revision(&self.symbol))
    }

    /// Has history loaded back to `moment`, for a "Go to". A request that failed a moment ago is
    /// asked again at once: someone is waiting.
    pub(super) fn seek_back_to(&mut self, moment: Moment) {
        self.older.retry_now();
        if self.first_look_failed() {
            self.error = None;
        }
        self.seek = Some(moment);
    }

    /// Whether the history behind a first look was asked for and did not come. A terminal that
    /// is still downloading it has not failed.
    fn first_look_failed(&self) -> bool {
        self.partial
            && self
                .error
                .as_ref()
                .is_some_and(|error| error.kind != ErrorKind::Downloading)
    }

    /// Whether the history held reaches `moment`, or the chart will not get there.
    pub(super) fn reach(&self, timeframe: Timeframe, moment: Moment) -> Reach {
        if self.candles.is_empty() {
            // A chart whose first candles are on their way; one that failed has nothing to move.
            return if self.loading {
                Reach::Waiting
            } else {
                Reach::Ready
            };
        }
        // A first look is on its way to being the whole history.
        if self.partial {
            return if !self.first_look_failed() {
                Reach::Waiting
            } else if moment.is_held(&self.candles, self.grid()) {
                Reach::Ready
            } else {
                Reach::Failed
            };
        }
        if moment.is_held(&self.candles, self.grid())
            || !self.is_market()
            || !self.pm_series.is_empty()
            || !service::pages_back(self.source, timeframe)
            || self.older.is_exhausted()
            || self.candles.len() >= market::history::FULL_CANDLES
        {
            // As far back as there is to go.
            Reach::Ready
        } else if self.older.has_failed() {
            Reach::Failed
        } else {
            Reach::Waiting
        }
    }

    /// Forgets what was learnt of the history behind the candles: they are another market's or
    /// timeframe's now, and any older page still on its way is cancelled. What scripts drew over
    /// the old bars is dropped with them.
    pub(super) fn reset_history(&mut self) {
        self.cancel_older_generation();
        self.older = OlderHistory::default();
        self.older_inbox = None;
        self.older_batch = None;
        self.scripts_settled = false;
        self.chart.forget_script_outputs_cache();
        self.chart.stop_scripts();
    }

    /// Whether the chart's visible scripts should wait for more history before starting: they
    /// run over [`market::history::SCRIPT_DEPTH`] bars or all the source has, and a standard
    /// backfill is still under way (or a restarted cached series is reloading its full depth).
    /// A short, exhausted, failed or cached first look is ready at once, as is a chart with no
    /// visible script.
    pub(super) fn scripts_wait_for_history(&self, timeframe: Timeframe) -> bool {
        if !self.is_market()
            || self.hidden
            || !self.chart.runs_scripts()
            || self.candles.is_empty()
            || self.candles.len() >= market::history::SCRIPT_DEPTH
        {
            return false;
        }
        // Cached bars are shown at once and kept current by a tail refresh; a script may start
        // on them without waiting for the network, and a short first look is all there is yet.
        // A terminal's newest-first look (whose bars are already marked for the timeframe) is
        // followed by the rest of its window, so scripts wait for that answer unless it failed.
        if self.partial {
            return self.data_timeframe.is_some() && self.error.is_none();
        }
        // A restarted cached series reloads its full depth; wait for that answer unless it failed.
        if self.full_reload {
            return self.error.is_none();
        }
        // Scripts already ran on the bars a short series has after a failed, exhausted or partial
        // backfill: a later older retry keeps that output on screen instead of stopping and
        // rebuilding it every time the request enters the wait again.
        if self.scripts_settled {
            return false;
        }
        if !self.pm_series.is_empty()
            || !crate::service::pages_back(self.source, timeframe)
            || self.older.is_exhausted()
            || self.older.is_backing_off(self.now())
        {
            return false;
        }
        // Wait only while a page is buffered or in flight, or the backfill is due to start; with
        // no request under way the bars on hand are the most the chart is going to get now.
        self.older.untouched()
            || self.older.is_loading()
            || self.older_inbox.is_some()
            || self.older_batch.is_some()
    }

    /// Brings the card's script wait in line with the history held now. Called after every market
    /// update and before a card's body draws, so unhiding, presets and script visibility changes
    /// take effect before `pine_outputs` can start a worker.
    pub(super) fn refresh_scripts_waiting(&mut self, timeframe: Timeframe) {
        if self.hidden {
            return;
        }
        let waiting = self.scripts_wait_for_history(timeframe);
        if !waiting
            && !self.scripts_settled
            && self.chart.runs_scripts()
            && self.is_market()
            && !self.candles.is_empty()
            && self.candles.len() < market::history::SCRIPT_DEPTH
        {
            self.scripts_settled = true;
        }
        self.chart.set_scripts_waiting(waiting);
    }

    /// Whether paging back could give a replay cut at `cut` its bars before the chart is full.
    fn reaches_back_to(&self, timeframe: Timeframe, cut: i64) -> bool {
        let Some(oldest) = market::history::page_end(&self.candles) else {
            return false;
        };
        let gap = (oldest - cut).max(0) / timeframe.nominal_ms();
        // A market with closing hours trades a part of the clock, so it needs that much less:
        // US equities six and a half hours of five days in seven, currencies five days in seven.
        let week = self.source.open_week(&self.symbol, self.grid());
        let (trading, clock) = if timeframe.is_intraday() {
            (week.ms / 60_000, 7 * 24 * 60)
        } else {
            (week.days, 7)
        };
        let needed = usize::try_from(gap.saturating_mul(trading) / clock).unwrap_or(usize::MAX);
        needed.saturating_add(self.candles.len()) < market::history::FULL_CANDLES
    }

    /// Whether a replay cut at `cut` leaves the chart too little to show, and older candles
    /// would help: the history a chart first loads covers far less on a short timeframe than on
    /// a long one, so a replay may start before all of it.
    fn replay_wants_older(&self, timeframe: Timeframe, cut: Option<i64>) -> bool {
        cut.is_some_and(|cut| {
            displayed_candles(&self.candles, Some(cut)).len() < REPLAY_CONTEXT
                && self.reaches_back_to(timeframe, cut)
        })
    }

    /// Why a replay leaves the chart with no bar at all, if it does.
    pub(super) fn replay_gap(&self, timeframe: Timeframe, cut: Option<i64>) -> Option<ReplayGap> {
        let cut = cut?;
        if self.candles.is_empty() || !displayed_candles(&self.candles, Some(cut)).is_empty() {
            return None;
        }
        let coming = self.pm_series.is_empty()
            && crate::service::pages_back(self.source, timeframe)
            && !self.older.is_exhausted()
            && self.reaches_back_to(timeframe, cut);
        Some(if coming {
            ReplayGap::Loading
        } else {
            ReplayGap::Unavailable
        })
    }

    /// Asks the provider for the page before the oldest candle once the view has come near it,
    /// or a replay cut at `replay_cut` needs the bars before it.
    pub(super) fn request_older(
        &mut self,
        timeframe: Timeframe,
        replay_cut: Option<i64>,
        ctx: &egui::Context,
    ) {
        // The history behind a first look is on its way: a page asked now would hold it up.
        if !self.is_market()
            || self.hidden
            || !self.pm_series.is_empty()
            || self.partial
            || self.full_reload
        {
            return;
        }
        if self.older_inbox.is_some() {
            return;
        }
        // Candles of a feed that is no longer served wait for the refresh that replaces them.
        if self.of_another_feed() {
            return;
        }
        let now = self.now();
        let continuing = self.older_batch.is_some();
        let near_oldest = self.chart.near_oldest_bar();
        let short_for_replay = self.replay_wants_older(timeframe, replay_cut);
        let sought = self
            .seek
            .is_some_and(|moment| !moment.is_held(&self.candles, self.grid()));
        if continuing && (near_oldest || short_for_replay || sought) {
            // The user scrolled to the oldest bar, or a replay step needs older bars: apply what
            // the automatic batch has already collected at once and stop batching, so the next
            // update asks for a single page at manual edge speed.
            self.finish_older_batch(false, None);
            return;
        }
        let batching = if continuing {
            // Continue collecting a script's backfill page by page; once it is long enough (or the
            // history ended) the whole stretch goes in front in one prepend.
            let buffered = self
                .older_batch
                .as_ref()
                .map_or(0, |batch| batch.bars.len());
            let still_short = market::history::short_for_scripts(
                self.chart.runs_scripts()
                    || self
                        .series_publisher
                        .as_ref()
                        .is_some_and(service::chart_series::ChartPublisher::has_readers),
                self.candles.len() + buffered,
            );
            let exhausted = self.older.is_exhausted();
            if !still_short || exhausted {
                self.finish_older_batch(exhausted, None);
                return;
            }
            true
        } else {
            if market::history::page_end(&self.candles).is_none() {
                return;
            }
            // Near the oldest candle, ahead of the user once, while the scripts on the chart have
            // fewer candles than they are meant to run over, or for a replay that starts further back.
            let untouched = self.older.untouched() && !self.source.reads_terminal(&self.symbol);
            let short_scripts = market::history::short_for_scripts(
                self.chart.runs_scripts()
                    || self
                        .series_publisher
                        .as_ref()
                        .is_some_and(service::chart_series::ChartPublisher::has_readers),
                self.candles.len(),
            );
            let wanted = self.older.should_request(
                crate::service::pages_back(self.source, timeframe),
                near_oldest || untouched || short_scripts || short_for_replay || sought,
                self.candles.len(),
                now,
            );
            if !wanted {
                return;
            }
            crate::perf::count("older_submit", 1);
            if untouched {
                crate::perf::count("older_untouched", 1);
            }
            if near_oldest {
                crate::perf::count("older_near_oldest", 1);
            }
            if short_scripts {
                crate::perf::count("older_short_scripts", 1);
            }
            if short_for_replay {
                crate::perf::count("older_replay", 1);
            }
            let batch = batches_older_for_scripts(near_oldest, short_scripts, short_for_replay);
            if batch {
                crate::perf::count("older_batch_begin", 1);
                self.older_batch = Some(OlderBatch::default());
            }
            self.older.started();
            batch
        };
        let end = if batching {
            self.older_batch
                .as_ref()
                .and_then(|batch| market::history::page_end(&batch.bars))
                .or_else(|| market::history::page_end(&self.candles))
        } else {
            market::history::page_end(&self.candles)
        };
        let Some(end) = end else {
            return;
        };
        let feed = self.source.feed_revision(&self.symbol);
        if batching && continuing {
            crate::perf::count("older_submit", 1);
            crate::perf::count("older_short_scripts", 1);
        }
        let (sender, receiver) = mpsc::channel();
        let (source, symbol) = (self.source, self.symbol.clone());
        let session = self.shown_session;
        let repaint = Notify::from(ctx);
        let asked = self.venue_symbol();
        let room = market::history::FULL_CANDLES.saturating_sub(self.candles.len());
        let cache = crate::service::candle_cache::CacheAccess::for_current();
        let cache_key = cache.key_if_eligible(
            self.source,
            &self.symbol,
            session,
            timeframe,
            self.pm_series.is_empty(),
        );
        let max_page = market::history::page(source);
        let rolling_history = service::rolling_history(source);
        let generation = self.advance_older_generation();
        let current = Arc::downgrade(&self.older_generation);
        let commit_gate = self.commit_gate.clone();
        #[cfg(test)]
        let test_older_fetch = self.test_older_fetch.clone();
        #[cfg(test)]
        let test_older_after_read = self.test_older_after_read.clone();
        #[cfg(test)]
        let test_older_network_calls = self.test_older_network_calls.clone();
        let job = move || {
            if !current
                .upgrade()
                .is_some_and(|state| state.load(Ordering::Acquire) == generation)
            {
                crate::perf::count("older_stale_start", 1);
                return;
            }
            let cancel_flag = cancellation(&current, generation);
            let cancel = Cancel::new(&cancel_flag);
            let loaded = cache_key
                .as_ref()
                .and_then(|key| {
                    (asked.source().feed_revision(asked.as_str()) == feed)
                        .then(|| cache.load_older(key, end, max_page))
                        .flatten()
                })
                .map(|mut bars| {
                    // As the shared store's hit, hand back no more than the chart has room for.
                    if bars.len() > room {
                        bars.drain(..bars.len() - room);
                    }
                    bars
                });
            let (result, needs_store) = if let Some(bars) = loaded {
                crate::perf::count("older_cache_hit", 1);
                (Ok(bars), false)
            } else {
                crate::perf::count("older_cache_miss", 1);
                #[cfg(test)]
                test_older_network_calls.fetch_add(1, Ordering::Relaxed);
                #[cfg(test)]
                let injected = test_older_fetch.as_ref().map(|fetch| fetch(end, timeframe));
                #[cfg(not(test))]
                let injected: Option<Result<Vec<Kline>, ProviderError>> = None;
                let page = match injected {
                    Some(page) => page,
                    None => service::chart_series::page_until(&asked, timeframe, end, Some(cancel)),
                };
                (page, true)
            };
            if !current
                .upgrade()
                .is_some_and(|state| state.load(Ordering::Acquire) == generation)
            {
                crate::perf::count("older_stale_result", 1);
                return;
            }
            #[cfg(test)]
            if let Some(after_read) = &test_older_after_read {
                after_read();
            }
            let committed = {
                let _gate = degenview_market_core::lock::lock(&commit_gate);
                if !current
                    .upgrade()
                    .is_some_and(|state| state.load(Ordering::Acquire) == generation)
                {
                    false
                } else {
                    // Coverage is decided on what the cache actually keeps after normalization,
                    // time filtering and trimming. An empty venue answer is the start of history
                    // only for a source whose history is not rolling; a non-empty page proves
                    // `oldest..end_ms` (never `0..end_ms`), short or full.
                    let storeable = |bars: &[Kline]| -> Option<Vec<Kline>> {
                        if bars.is_empty() {
                            return (!rolling_history).then(Vec::new);
                        }
                        let kept = crate::store::chart_candle_cache::normalize_older_bars(
                            bars, end, max_page,
                        );
                        if kept.is_empty() {
                            return None;
                        }
                        (kept.len() == max_page || room >= max_page).then_some(kept)
                    };
                    if needs_store
                        && asked.source().feed_revision(asked.as_str()) == feed
                        && let (Ok(bars), Some(key)) = (&result, &cache_key)
                        && let Some(kept) = storeable(bars)
                    {
                        cache.store_older(key, end, max_page, &kept);
                    }
                    true
                }
            };
            if !committed {
                crate::perf::count("older_stale_result", 1);
                return;
            }
            // Keep the chart within `FULL_CANDLES`: hand back at most the room it has, keeping
            // the bars closest to the oldest one held.
            let result = result.map(|mut bars| {
                if bars.len() > room {
                    bars.drain(..bars.len() - room);
                }
                bars
            });
            let _ = sender.send(result);
            repaint.notify();
        };
        #[cfg(test)]
        if self.offline_fetch && self.test_older_fetch.is_none() {
            self.test_older_ends.push(end);
            let _ = job;
            return;
        }
        service::work_queue::submit_for_older(source, &self.symbol, job);
        self.older_inbox = Some(OlderRequest {
            receiver,
            source,
            symbol,
            session,
            timeframe,
            generation,
            batching,
            feed,
        });
    }

    /// Applies the collected script-backfill pages in one prepend, and records whether the
    /// provider's history ended (`exhausted`) or the last page failed (`failed`).
    fn finish_older_batch(&mut self, exhausted: bool, failed: Option<Instant>) {
        let Some(batch) = self.older_batch.take() else {
            return;
        };
        if batch.bars.is_empty() {
            if let Some(now) = failed {
                self.older.failed(now);
            } else if exhausted {
                self.older.arrived_batch(0, true);
            } else {
                // Applying an empty buffer at a manual edge or replay step says nothing about
                // the end of history; just release the batch's in-flight marker.
                self.older.abandoned();
            }
            return;
        }
        let added = crate::perf::timing("older_prepend.ns", || {
            market::history::prepend(&mut self.candles, batch.bars)
        });
        crate::perf::count("older_added", added as u64);
        crate::perf::count("older_prepend_ops", 1);
        crate::perf::count("older_batch_applies", 1);
        crate::perf::count("older_batch_pages_applied", batch.pages as u64);
        if added > 0 {
            // One older stretch in front is one new series: scripts replay from it once.
            self.chart.note_candles_changed();
        }
        if let Some(now) = failed {
            if added > 0 {
                self.older.arrived_batch(added, false);
            }
            self.older.failed(now);
        } else {
            self.older.arrived_batch(added, exhausted);
        }
    }

    /// Takes one page of the automatic script backfill: buffered until the stretch is long enough
    /// (or ends), then applied once.
    fn receive_older_batch_page(&mut self, result: Result<Vec<Kline>, ProviderError>) {
        if self.older_batch.is_none() {
            debug_assert!(false, "a batching older page arrived without a batch");
            self.older.abandoned();
            return;
        }
        match result {
            Ok(page) => {
                let base = self.candles.len();
                let (added, pages, held) = {
                    let batch = self.older_batch.as_mut().expect("checked above");
                    let added = crate::perf::timing("older_buffer_prepend.ns", || {
                        market::history::prepend(&mut batch.bars, page)
                    });
                    batch.pages += 1;
                    (added, batch.pages, base + batch.bars.len())
                };
                if added > 0 && held < market::history::SCRIPT_DEPTH && pages < OLDER_BATCH_PAGES {
                    crate::perf::count("older_buffered_pages", 1);
                    return;
                }
                let exhausted = added == 0;
                self.finish_older_batch(exhausted, None);
            }
            Err(error) if matches!(error.kind, ErrorKind::NoData | ErrorKind::NoOlderData) => {
                self.finish_older_batch(true, None);
            }
            Err(_) => self.finish_older_batch(false, Some(Instant::now())),
        }
    }

    pub(super) fn receive_older(&mut self, timeframe: Timeframe) {
        crate::perf::timing("older_receive.ns", || {
            let Some(request) = &self.older_inbox else {
                return;
            };
            let result = match request.receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(ProviderError::interrupted(request.source))
                }
            };
            crate::perf::count("older_received", 1);
            let current = request.generation == self.older_generation.load(Ordering::Acquire)
                && request.source == self.source
                && request.symbol == self.symbol
                && request.session == self.shown_session
                && request.timeframe == timeframe
                && request.feed == self.source.feed_revision(&self.symbol);
            let batching = request.batching;
            self.older_inbox = None;
            if !current {
                crate::perf::count("older_stale", 1);
                self.older_batch = None;
                self.older.abandoned();
                return;
            }
            if batching {
                self.receive_older_batch_page(result);
                return;
            }
            match result {
                Ok(page) => {
                    let added = crate::perf::timing("older_prepend.ns", || {
                        market::history::prepend(&mut self.candles, page)
                    });
                    crate::perf::count("older_added", added as u64);
                    crate::perf::count("older_prepend_ops", 1);
                    if added > 0 {
                        // Older history in front is another series: scripts replay from it.
                        self.chart.note_candles_changed();
                    }
                    self.older.arrived(added);
                }
                Err(error) if matches!(error.kind, ErrorKind::NoData | ErrorKind::NoOlderData) => {
                    self.older.arrived(0);
                }
                Err(_) => self.older.failed(Instant::now()),
            }
        });
    }

    pub(super) fn receive_fetch(&mut self, timeframe: Timeframe) {
        crate::perf::timing("fetch_receive.ns", || {
            let Some(receiver) = &self.inbox else {
                return;
            };
            let result = match receiver.try_recv() {
                Ok(result) => result,
                Err(mpsc::TryRecvError::Empty) => return,
                Err(mpsc::TryRecvError::Disconnected) => {
                    Err(ProviderError::interrupted(self.source))
                }
            };
            crate::perf::count("fetch_received", 1);

            self.loading = false;
            self.inbox = None;
            self.pending_fetch = None;
            match result {
                Ok(fetched) => {
                    let fetched_len = fetched.candles.len();
                    let fetched_nonempty = !fetched.candles.is_empty();
                    let limit = if fetched.limit > 0 {
                        fetched.limit as usize
                    } else {
                        market::history::refresh_count(
                            self.source,
                            &self.symbol,
                            fetched_len,
                            self.source.opening_candles(CANDLE_LIMIT),
                        ) as usize
                    };
                    // Candles of another feed, or of a fetch a change of feed overtook, take nothing
                    // from what is held.
                    let feed = self.fetch_feed;
                    let another_feed = self.candles_feed.replace(feed).is_some_and(|held| {
                        held != feed || feed != self.source.feed_revision(&self.symbol)
                    });
                    let held: &[Kline] = if another_feed { &[] } else { &self.candles };
                    let live_open = self
                        .live
                        .and_then(|mark| mark.guard_for(self.last_fetch))
                        .filter(|_| !another_feed);
                    let grid = self.grid();
                    let fresh = self.live_fold.merge_fetched(
                        grid,
                        timeframe,
                        fetched.candles,
                        fetched.bars,
                        held,
                        live_open,
                        limit,
                    );
                    let rewritten = self.data_version.restated != self.candles_restated;
                    let refreshed = crate::perf::timing("history_refreshed.ns", || {
                        market::history::refreshed(
                            self.source,
                            &self.candles,
                            fresh,
                            rewritten || another_feed,
                        )
                    });
                    if refreshed.restarted || rewritten || another_feed {
                        if refreshed.restarted {
                            crate::perf::count("fetch_restarted", 1);
                        }
                        // The bars now mean something else even where their open times match: no
                        // cached script output of this timeframe may stand on them.
                        self.chart.invalidate_script_outputs(timeframe);
                        self.reset_history();
                    }
                    let change =
                        refreshed_change(&self.candles, &refreshed.candles, refreshed.restarted);
                    if change != CandlesChange::Same {
                        self.candles = refreshed.candles;
                    }
                    let was_full_reload = self.full_reload;
                    let reload_needed = if refreshed.restarted || rewritten || another_feed {
                        !self.candles.is_empty()
                            && crate::service::candle_cache::CacheAccess::for_current()
                                .key_if_eligible(
                                    self.source,
                                    &self.symbol,
                                    self.shown_session,
                                    timeframe,
                                    self.pm_series.is_empty(),
                                )
                                .is_some()
                    } else {
                        false
                    };
                    if reload_needed {
                        // A series that restarted cannot join what the cache held before it,
                        // and its 500-bar tail must not replace the full cached history either:
                        // reload the full depth and let that answer replace the cache.
                        self.full_reload = true;
                    } else if was_full_reload {
                        self.full_reload = false;
                    }
                    self.borrowed_candles = fetched.borrowed;
                    self.candles_restated = self.data_version.restated;
                    match change {
                        CandlesChange::Same => {}
                        CandlesChange::Tail => self.chart.note_candle_tick(),
                        CandlesChange::Full => self.chart.note_candles_changed(),
                    }
                    if !self.pm_series.is_empty() {
                        self.chart
                            .set_series(SeriesLine::build(&self.pm_series, fetched.series));
                    }
                    self.error = None;
                    self.partial = fetched.opening.is_some();
                    // Only an accepted non-empty answer completes the initial load (a restarted
                    // series waits for its full-depth reload); a refresh that came back empty is
                    // retried as an initial load.
                    self.first_load_done =
                        fetched_nonempty && !self.candles.is_empty() && !self.full_reload;
                    // A full script window needs no automatic first older page: it would prepend
                    // more bars and replay every script once more. Scrolling back still pages.
                    if self.candles.len() >= market::history::SCRIPT_DEPTH {
                        self.older.satisfied();
                    }
                    // Candles from an earlier run are shown and nothing more: they are not
                    // current, so no alert reads them and no countdown runs on them.
                    if fetched.opening == Some(Opening::Kept) {
                        return;
                    }
                    // A REST snapshot accounts for the candles a reconnect missed only if it was
                    // asked for after the stream broke: an older request can still be answered with
                    // candles that stop short of the break.
                    if self
                        .series_gap_since_ms
                        .is_some_and(|broke| self.fetch_began_ms > broke)
                    {
                        self.series_gap_since_ms = None;
                    }
                    self.data_as_of_ms = self.data_as_of_ms.max(Some(self.fetch_began_ms));
                    let now_ms = crate::clock::now_ms();
                    self.note_arrival(timeframe, now_ms);
                    self.provided_ms = Some(fetched.provided_ms);
                }
                Err(error) => {
                    // The first load did not succeed: its retry asks for the initial count again.
                    self.first_load_done = false;
                    // The user's data was cleared or replaced by nothing: what was drawn is gone.
                    if self.source.restates_history(&self.symbol) && error.kind == ErrorKind::NoData
                    {
                        let had_candles = !self.candles.is_empty();
                        self.candles.clear();
                        if had_candles {
                            self.chart.note_candles_changed();
                        }
                        self.chart.invalidate_script_outputs(timeframe);
                        self.reset_history();
                    }
                    self.error = Some(error);
                }
            }
        });
    }
}

/// A request for the candles before the oldest one, with what it was asked for: an answer for a
/// market or timeframe the chart has left is dropped.
pub(super) struct OlderRequest {
    receiver: Receiver<Result<Vec<Kline>, ProviderError>>,
    source: DataSource,
    symbol: String,
    session: SessionMode,
    timeframe: Timeframe,
    /// The chart's older generation when the request was made; a later one drops the answer.
    generation: u64,
    /// Whether the page belongs to an automatic script backfill (`older_batch`).
    batching: bool,
    /// The feed revision the page was asked on.
    feed: u64,
}

/// What a refresh did to the chart's candles, as far as scripts and readers care.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum CandlesChange {
    Same,
    /// Only the newest candle's values changed.
    Tail,
    /// Candles were added, removed or rewritten somewhere else.
    Full,
}

/// Whether two bars are the same bit for bit (NaNs equal themselves, `-0.0` is not `0.0`).
fn same_bar_bits(a: &Kline, b: &Kline) -> bool {
    a.open_time == b.open_time
        && a.close_time == b.close_time
        && a.open.to_bits() == b.open.to_bits()
        && a.high.to_bits() == b.high.to_bits()
        && a.low.to_bits() == b.low.to_bits()
        && a.close.to_bits() == b.close.to_bits()
        && a.volume.to_bits() == b.volume.to_bits()
}

fn same_bars_bits(a: &[Kline], b: &[Kline]) -> bool {
    a.len() == b.len() && a.iter().zip(b).all(|(a, b)| same_bar_bits(a, b))
}

/// Whether a refresh answer begins after a gap from the open times held when it was requested:
/// the same test [`market::history::refreshed`] uses for `restarted`. The bars are normalized and
/// cut to `limit` as the cache store and the chart merge do, so a worker and the chart agree on
/// the first candle of the answer.
fn refresh_leaves_gap(held_open: &[i64], fresh: &[Kline], limit: usize) -> bool {
    let mut fresh = crate::store::chart_candle_cache::normalize_bars(fresh.to_vec());
    if fresh.len() > limit {
        fresh.drain(..fresh.len() - limit);
    }
    let Some(first) = fresh.first() else {
        return false;
    };
    let older = held_open.partition_point(|&time| time < first.open_time);
    older > 0 && held_open.get(older) != Some(&first.open_time)
}

/// Classifies a refresh's answer against the held candles; a refreshed restarted history is
/// always full. Comparison happens once per fetch answer, never per frame or tick.
fn refreshed_change(old: &[Kline], new: &[Kline], restarted: bool) -> CandlesChange {
    if restarted {
        return CandlesChange::Full;
    }
    if same_bars_bits(old, new) {
        return CandlesChange::Same;
    }
    if old.len() == new.len()
        && !old.is_empty()
        && old[0].open_time == new[0].open_time
        && same_bars_bits(&old[..old.len() - 1], &new[..new.len() - 1])
    {
        return CandlesChange::Tail;
    }
    CandlesChange::Full
}

/// Whether an older page asked for away from the oldest edge is part of the automatic script
/// backfill: pages are collected and applied together instead of one script replay each.
fn batches_older_for_scripts(
    near_oldest: bool,
    short_scripts: bool,
    short_for_replay: bool,
) -> bool {
    short_scripts && !near_oldest && !short_for_replay
}

pub(super) fn displayed_candles(candles: &[Kline], replay_ms: Option<i64>) -> &[Kline] {
    let Some(replay_ms) = replay_ms else {
        return candles;
    };
    let end = candles.partition_point(|candle| candle.open_time <= replay_ms);
    &candles[..end]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::workspace::test_support::{candle, empty_workspace};
    use degenview_pine::compiler::NoLibraries;
    use degenview_pine::runtime::execution::ExecutionController;
    use std::collections::VecDeque;
    use std::sync::{Condvar, Mutex};

    /// A chart holding `times`, with a request for older candles outstanding that answers `page`.
    fn chart_awaiting_older(times: &[i64], page: Result<Vec<Kline>, ProviderError>) -> Chart {
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = times.iter().map(|time| candle(*time, 1.0)).collect();
        let (sender, receiver) = mpsc::channel();
        sender.send(page).unwrap();
        chart.older.started();
        chart.older_inbox = Some(OlderRequest {
            session: Default::default(),
            receiver,
            source: DataSource::Binance,
            symbol: "BTCUSDT".into(),
            timeframe: Timeframe::HOUR_1,
            generation: 0,
            batching: false,
            feed: 0,
        });
        chart
    }

    const NOW: i64 = 1_800_000_000_000;

    /// A Binance chart of 5-minute bars whose newest candle is the bar of `NOW`, answered a
    /// second ago.
    fn live_chart() -> Chart {
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        let open = degenview_market_core::market::bucket::bucket_start_ms(Timeframe::MINUTE_5, NOW);
        let mut newest = candle(open, 1.0);
        newest.close_time = open + 5 * 60_000 - 1;
        chart.candles = vec![newest];
        chart.last_data_ms = Some(NOW - 1_000);
        chart.data_timeframe = Some(Timeframe::MINUTE_5);
        chart
    }

    fn seconds_left(chart: &Chart, timeframe: Timeframe, replay: bool) -> Option<i64> {
        chart
            .bar_countdown(timeframe, replay, NOW)
            .map(|countdown| countdown.remaining_ms / 1_000)
    }

    #[test]
    fn a_live_chart_counts_down_to_the_close_of_its_bar() {
        let chart = live_chart();
        let left = seconds_left(&chart, Timeframe::MINUTE_5, false).expect("counts");
        assert!((0..=300).contains(&left), "{left}");
    }

    #[test]
    fn a_countdown_belongs_to_the_timeframe_the_candles_were_fetched_for() {
        let mut chart = live_chart();
        assert_eq!(seconds_left(&chart, Timeframe::MINUTE_1, false), None);
        // The answer for the new timeframe arrives: candles of one minute.
        chart.data_timeframe = Some(Timeframe::MINUTE_1);
        let open = degenview_market_core::market::bucket::bucket_start_ms(Timeframe::MINUTE_1, NOW);
        let mut minute = candle(open, 1.0);
        minute.close_time = open + 60_000 - 1;
        chart.candles = vec![minute];
        assert!(seconds_left(&chart, Timeframe::MINUTE_1, false).is_some());
        chart.clear_market_data();
        assert_eq!(seconds_left(&chart, Timeframe::MINUTE_1, false), None);
    }

    #[test]
    fn a_countdown_is_off_in_a_replay_and_when_the_setting_is_off() {
        let mut chart = live_chart();
        assert_eq!(seconds_left(&chart, Timeframe::MINUTE_5, true), None);
        chart.chart.appearance_mut().canvas.bar_countdown = false;
        assert_eq!(seconds_left(&chart, Timeframe::MINUTE_5, false), None);
    }

    #[test]
    fn a_failed_refresh_alone_does_not_hide_a_countdown_but_silence_does() {
        let mut chart = live_chart();
        chart.error = Some(ProviderError::refused(
            degenview_market_core::DataSource::Binance,
            "down",
        ));
        assert!(seconds_left(&chart, Timeframe::MINUTE_5, false).is_some());
        chart.last_data_ms = Some(NOW - 16_000);
        assert_eq!(
            seconds_left(&chart, Timeframe::MINUTE_5, false),
            None,
            "three refreshes without an answer"
        );
    }

    #[test]
    fn a_chart_of_a_session_market_has_no_countdown() {
        let mut chart = live_chart();
        chart.source = DataSource::Alpaca;
        assert_eq!(seconds_left(&chart, Timeframe::MINUTE_5, false), None);
    }

    /// 11:00 New York on Monday 30 November 2026, and the Saturday before it.
    const MIDSESSION: i64 = 1_796_054_400_000;
    const SATURDAY: i64 = 1_795_881_600_000;

    #[test]
    fn a_stock_chart_asks_less_often_while_the_market_is_shut() {
        let mut chart = Chart::blank(1, "AAPL", DataSource::Alpaca);
        assert_eq!(chart.refresh_after(MIDSESSION), REFRESH_INTERVAL);
        assert_eq!(chart.refresh_after(SATURDAY), SETTLED_POLL);
        // A failed fetch is not left for half a minute.
        chart.error = Some(ProviderError::refused(DataSource::Alpaca, "down"));
        assert_eq!(chart.refresh_after(SATURDAY), REFRESH_INTERVAL);
        let binance = Chart::blank(2, "BTCUSDT", DataSource::Binance);
        assert_eq!(binance.refresh_after(SATURDAY), REFRESH_INTERVAL);
    }

    #[test]
    fn a_terminal_on_this_computer_is_asked_every_second() {
        let mut chart = Chart::blank(1, "EURUSD", DataSource::MetaTrader);
        assert_eq!(chart.refresh_after(MIDSESSION), TERMINAL_REFRESH_INTERVAL);
        // A formula reading it is asked as often; one that does not is not.
        let formula = Chart::blank(2, "MT5:EURUSD/MT5:GBPUSD", DataSource::Formula);
        assert_eq!(formula.refresh_after(MIDSESSION), TERMINAL_REFRESH_INTERVAL);
        let web = Chart::blank(3, "BTCUSDT/ETHUSDT", DataSource::Formula);
        assert_eq!(web.refresh_after(MIDSESSION), REFRESH_INTERVAL);
        chart.error = Some(ProviderError::refused(DataSource::MetaTrader, "down"));
        assert_eq!(chart.refresh_after(MIDSESSION), TERMINAL_REFRESH_INTERVAL);
    }

    #[test]
    fn rate_limited_sources_refresh_less_often_and_back_off_after_an_error() {
        let mut binance = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        let mut dex = Chart::blank(2, "0xpool", DataSource::DexScreener);
        assert_eq!(binance.refresh_after(MIDSESSION), REFRESH_INTERVAL);
        assert_eq!(dex.refresh_after(MIDSESSION), SLOW_REFRESH_INTERVAL);
        binance.error = Some(ProviderError::refused(
            degenview_market_core::DataSource::Binance,
            "down",
        ));
        dex.error = Some(ProviderError::http(
            DataSource::DexScreener,
            degenview_market::ports::http::Error::Status(429),
        ));
        assert_eq!(binance.refresh_after(MIDSESSION), REFRESH_INTERVAL);
        assert_eq!(dex.refresh_after(MIDSESSION), SLOW_RETRY_INTERVAL);
    }

    #[test]
    fn a_rate_limited_chart_waits_as_long_as_a_rationed_one() {
        let mut bcs = Chart::blank(1, "SBER", DataSource::Bcs);
        // BCS's requests are spaced rather than a budget a minute, so its chart asks as often as
        // any other: its own freshness answers a redraw.
        assert_eq!(bcs.refresh_after(MIDSESSION), REFRESH_INTERVAL);
        // A `429` is the provider saying the requests are the storm: asked again in five seconds
        // the storm re-arms itself, so the chart waits the long interval on any source.
        bcs.error = Some(ProviderError::http(
            DataSource::Bcs,
            degenview_market::ports::http::Error::Status(429),
        ));
        assert_eq!(
            bcs.error.as_ref().map(ProviderError::is_rate_limited),
            Some(true)
        );
        assert_eq!(bcs.refresh_after(MIDSESSION), SLOW_RETRY_INTERVAL);
        // Every other failure keeps the old wait.
        bcs.error = Some(ProviderError::refused(DataSource::Bcs, "down"));
        assert_eq!(bcs.refresh_after(MIDSESSION), REFRESH_INTERVAL);
    }

    #[test]
    fn a_metered_chart_asks_seldom_while_its_socket_delivers() {
        let mut chart = Chart::blank(1, "BTC", DataSource::Hyperliquid);
        let quiet = chart.refresh_after(MIDSESSION);
        assert_eq!(Some(quiet), DataSource::Hyperliquid.metered_poll(None));
        chart.live = Some(LiveMark::new(0, Instant::now()));
        assert!(chart.refresh_after(MIDSESSION) >= Duration::from_secs(60));
        chart.live = Some(LiveMark::new(0, Instant::now() - Duration::from_secs(30)));
        assert_eq!(chart.refresh_after(MIDSESSION), quiet);
        chart.error = Some(ProviderError::refused(DataSource::Hyperliquid, "down"));
        assert_eq!(chart.refresh_after(MIDSESSION), SLOW_RETRY_INTERVAL);
    }

    #[test]
    fn kraken_charts_refresh_slowly_because_the_socket_keeps_them_live() {
        let mut kraken = Chart::blank(1, "BTC/USD", DataSource::Kraken);
        assert_eq!(kraken.refresh_after(MIDSESSION), SLOW_REFRESH_INTERVAL);
        kraken.error = Some(ProviderError::http(
            DataSource::Kraken,
            degenview_market::ports::http::Error::Status(429),
        ));
        assert_eq!(kraken.refresh_after(MIDSESSION), SLOW_RETRY_INTERVAL);
    }

    #[test]
    fn a_source_with_no_such_timeframe_is_not_refreshed_until_something_changes() {
        let mut chart = Chart::blank(1, "bitcoin", DataSource::CoinGecko);
        chart.last_fetch = Instant::now() - SLOW_REFRESH_INTERVAL - Duration::from_secs(1);
        assert!(chart.refresh_due());

        let (sender, receiver) = mpsc::channel();
        let unsupported = ProviderError::unsupported(DataSource::CoinGecko, Timeframe::MINUTE_1);
        sender.send(Err(unsupported.clone())).unwrap();
        chart.inbox = Some(receiver);
        chart.receive_fetch(Timeframe::HOUR_1);
        // The chart says why, in the slot every error uses.
        assert_eq!(chart.error, Some(unsupported));
        assert_eq!(
            chart
                .error
                .as_ref()
                .map(crate::service::provider_message::message)
                .as_deref(),
            Some("CoinGecko has no 1m history")
        );
        chart.last_fetch = Instant::now() - Duration::from_secs(3_600);
        assert!(
            !chart.refresh_due(),
            "asking again cannot change the answer"
        );

        // Any other failure is retried as before, and a fetch for another timeframe or market
        // (which does not wait for this check) replaces the error with its own answer.
        chart.error = Some(ProviderError::refused(
            degenview_market_core::DataSource::Binance,
            "down",
        ));
        assert!(chart.refresh_due());
    }

    fn open_times(chart: &Chart) -> Vec<i64> {
        chart.candles.iter().map(|bar| bar.open_time).collect()
    }

    #[test]
    fn a_first_look_at_a_terminals_history_is_followed_by_the_rest() {
        for opening in [Opening::Kept, Opening::Newest] {
            let mut chart = Chart::blank(1, "EURUSD", DataSource::MetaTrader);
            let (sender, receiver) = mpsc::channel();
            sender
                .send(Ok(Fetched {
                    candles: vec![candle(1, 1.0), candle(2, 1.0)],
                    bars: Vec::new(),
                    series: Vec::new(),
                    limit: CANDLE_LIMIT,
                    opening: Some(opening),
                    borrowed: false,
                    provided_ms: crate::clock::now_ms(),
                }))
                .unwrap();
            chart.inbox = Some(receiver);
            chart.receive_fetch(Timeframe::HOUR_1);
            assert_eq!(open_times(&chart), [1, 2]);
            assert!(
                chart.refresh_due(),
                "{opening:?}: the rest is asked at once"
            );
            // Candles kept from an earlier run are not current: nothing may act on them.
            let current = chart.data_as_of_ms.is_some() && chart.data_timeframe.is_some();
            assert_eq!(current, opening == Opening::Newest, "{opening:?}");
            // No page is asked that would hold the rest up.
            chart.request_older(Timeframe::HOUR_1, None, &egui::Context::default());
            assert!(chart.older_inbox.is_none(), "{opening:?}");
        }
    }

    #[test]
    fn an_older_page_goes_in_front_and_a_refresh_does_not_lose_it() {
        let mut chart =
            chart_awaiting_older(&[10, 11, 12], Ok(vec![candle(7, 1.0), candle(8, 1.0)]));
        chart.receive_older(Timeframe::HOUR_1);
        assert_eq!(open_times(&chart), vec![7, 8, 10, 11, 12]);
        assert!(chart.older_inbox.is_none());

        // The next refresh brings only the newest candles.
        refresh(
            &mut chart,
            vec![candle(11, 2.0), candle(12, 2.0), candle(13, 2.0)],
        );
        assert_eq!(open_times(&chart), vec![7, 8, 10, 11, 12, 13]);
    }

    /// Delivers `candles` to `chart` as the answer to a refresh.
    fn refresh(chart: &mut Chart, candles: Vec<Kline>) {
        let (sender, receiver) = mpsc::channel();
        sender
            .send(Ok(Fetched {
                candles,
                bars: Vec::new(),
                series: Vec::new(),
                limit: CANDLE_LIMIT,
                opening: None,
                borrowed: false,
                provided_ms: crate::clock::now_ms(),
            }))
            .unwrap();
        chart.inbox = Some(receiver);
        chart.receive_fetch(Timeframe::HOUR_1);
    }

    #[test]
    fn candles_of_another_feed_keep_nothing_of_the_one_held() {
        let mut chart = Chart::blank(1, "AAPL", DataSource::Alpaca);
        refresh(&mut chart, vec![candle(10, 1.0), candle(20, 2.0)]);
        refresh(&mut chart, vec![candle(20, 2.0)]);
        assert_eq!(chart.candles.len(), 2, "one feed's refresh keeps the older");
        chart.candles_feed = Some(u64::MAX);
        refresh(&mut chart, vec![candle(20, 2.0)]);
        assert_eq!(chart.candles.len(), 1);
    }

    #[test]
    fn a_page_out_when_the_series_is_rewritten_is_not_put_before_it() {
        let mut chart = chart_awaiting_older(&[20], Ok(vec![candle(10, 1.0)]));
        chart.data_version.restated += 1;
        refresh(&mut chart, vec![candle(20, 2.0)]);
        chart.receive_older(Timeframe::HOUR_1);
        assert_eq!(chart.candles.len(), 1);
    }

    #[test]
    fn an_older_page_asked_on_another_feed_is_dropped() {
        let mut chart = chart_awaiting_older(&[20], Ok(vec![candle(10, 1.0)]));
        chart.older_inbox.as_mut().expect("asked").feed = u64::MAX;
        chart.receive_older(Timeframe::HOUR_1);
        assert_eq!(chart.candles.len(), 1);
    }

    /// A refresh asked for before the live stream broke can be answered after it, with candles
    /// that stop short of the break: the gap stands until an answer to a later request.
    #[test]
    fn a_refresh_asked_before_the_stream_broke_leaves_the_gap_open() {
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.fetch_began_ms = 1_000;
        chart.series_gap_since_ms = Some(1_500);
        refresh(&mut chart, vec![candle(10, 1.0)]);
        assert_eq!(chart.series_gap_since_ms, Some(1_500));
        chart.fetch_began_ms = 1_501;
        refresh(&mut chart, vec![candle(10, 1.0), candle(11, 1.0)]);
        assert_eq!(chart.series_gap_since_ms, None);
    }

    #[test]
    fn a_formula_is_read_again_when_the_users_data_in_it_changes() {
        let symbol = "CUSTOM:CHART_LEG/BINANCE:BTCUSDT";
        let mut chart = Chart::blank(1, symbol, DataSource::Formula);
        chart.last_fetch = Instant::now();
        assert!(!chart.refresh_due());
        let code = degenview_data_core::SymbolCode::parse("CHART_LEG").unwrap();
        crate::service::custom::changes::note_for_test(&code, true);
        assert!(chart.refresh_due());
    }

    #[test]
    fn the_users_series_is_read_again_when_it_changes_and_replaces_what_is_drawn() {
        let mut chart = Chart::blank(1, "CHART_NEWS", DataSource::Custom);
        chart.last_fetch = Instant::now();
        assert!(!chart.refresh_due());
        let code = degenview_data_core::SymbolCode::parse("CHART_NEWS").unwrap();
        let store = {
            use degenview_market::ports::series::SeriesLibrary;
            crate::service::custom::library().observations().unwrap()
        };
        let tick = degenview_data_core::Values::Tick { price: 1.0 };
        store
            .write(&code, &[degenview_data_core::Observation::at(1, tick)])
            .unwrap();
        assert!(chart.refresh_due(), "what arrived is read at once");

        // What `fetch` notes before it reads.
        let noted = |chart: &mut Chart| {
            chart.data_version = crate::service::custom::changes::version("CHART_NEWS");
        };
        noted(&mut chart);
        refresh(&mut chart, vec![candle(1, 1.0), candle(2, 1.0)]);
        // A history rewritten without its oldest bar does not keep it.
        crate::service::custom::changes::note_for_test(&code, true);
        noted(&mut chart);
        refresh(&mut chart, vec![candle(2, 2.0), candle(3, 2.0)]);
        assert_eq!(open_times(&chart), vec![2, 3]);
        // One that only grew keeps it, so a script on it goes on instead of starting over.
        crate::service::custom::changes::note_for_test(&code, false);
        noted(&mut chart);
        refresh(&mut chart, vec![candle(3, 2.0), candle(4, 2.0)]);
        assert_eq!(open_times(&chart), vec![2, 3, 4]);

        // Cleared: nothing is left to draw.
        let (sender, receiver) = mpsc::channel();
        let nothing = ProviderError::new(DataSource::Custom, ErrorKind::NoData);
        sender.send(Err(nothing)).unwrap();
        chart.inbox = Some(receiver);
        chart.receive_fetch(Timeframe::HOUR_1);
        assert!(chart.candles.is_empty());
    }

    #[test]
    fn history_filled_in_backwards_is_paged_to_after_the_start_was_reached() {
        let mut chart = Chart::blank(1, "CHART_FILLED", DataSource::Custom);
        refresh(&mut chart, vec![candle(10, 1.0)]);
        // Asked while the history was still being read: there was nothing older yet.
        chart.older.started();
        chart.older.arrived(0);
        assert!(chart.older.is_exhausted());
        chart.data_version.restated += 1;
        refresh(&mut chart, vec![candle(10, 1.0)]);
        assert!(!chart.older.is_exhausted());
    }

    #[test]
    fn a_series_gone_quiet_is_marked_and_no_longer_once_it_speaks() {
        use degenview_data_core::{DataKind, Observation, SymbolCode, SymbolDefinition, Values};
        use degenview_market::ports::series::SeriesLibrary;
        let code = SymbolCode::parse("CHART_QUIET").unwrap();
        let mut definition = SymbolDefinition::new(code.clone(), "test", DataKind::Ticks);
        definition.stale_after_secs = Some(60);
        crate::service::custom::add_for_test(definition);
        let mut chart = Chart::blank(1, "CHART_QUIET", DataSource::Custom);
        let tick = |at| Observation::at(at, Values::Tick { price: 1.0 });
        let store = crate::service::custom::library().observations().unwrap();
        store.write(&code, &[tick(1_000)]).unwrap();
        chart.mark_stale(61_000);
        assert!(!chart.chart.shown_stale());
        chart.mark_stale(61_001);
        assert!(chart.chart.shown_stale());
        store.write(&code, &[tick(62_000)]).unwrap();
        chart.mark_stale(62_000);
        assert!(!chart.chart.shown_stale());
    }

    #[test]
    fn a_refresh_keeps_the_candles_it_did_not_bring() {
        let mut chart = Chart::blank(1, "bitcoin", DataSource::CoinGecko);
        refresh(&mut chart, vec![candle(1, 1.0), candle(2, 1.0)]);
        refresh(&mut chart, vec![candle(2, 2.0), candle(3, 2.0)]);
        assert_eq!(open_times(&chart), vec![1, 2, 3]);
    }

    #[test]
    fn a_refresh_that_leaves_a_gap_starts_the_history_again() {
        let mut chart = chart_awaiting_older(&[10, 11], Ok(Vec::new()));
        chart.receive_older(Timeframe::HOUR_1);
        assert!(!chart.older.should_request(true, true, 2, Instant::now()));
        refresh(&mut chart, vec![candle(20, 1.0), candle(21, 1.0)]);
        assert_eq!(open_times(&chart), vec![20, 21]);
        assert!(
            chart.older.should_request(true, true, 2, Instant::now()),
            "what was behind the old candles says nothing about these"
        );
    }

    /// A source that answers a window of its newest candles leaves one out for each that opens.
    /// The scripts must go on running over the same history: a replay raises no alert, and it
    /// takes the new bar's `alert()`, once per bar unless the script says otherwise, with it.
    #[test]
    fn a_new_bar_raises_its_alert_while_the_source_slides_its_window() {
        const HOUR: i64 = 3_600_000;
        let window = |from: i64| -> Vec<Kline> {
            (from..from + 5)
                .map(|hour| Kline {
                    close_time: (hour + 1) * HOUR - 1,
                    ..candle(hour * HOUR, 1.0)
                })
                .collect()
        };
        let mut script = ExecutionController::new(
            "//@version=6\nindicator(\"S\")\nalert(\"hi\")",
            Default::default(),
            Default::default(),
            None,
            Default::default(),
            &NoLibraries,
            None,
            None,
        )
        .expect("compiles")
        .with_alert_mode();
        let mut chart = Chart::blank(1, "bitcoin", DataSource::CoinGecko);
        refresh(&mut chart, window(0));
        script.update(&chart.candles, None, 4 * HOUR + 1);
        // The app ticks several times a second: one passes the close before the next candle comes.
        script.update(&chart.candles, None, 5 * HOUR);

        refresh(&mut chart, window(1));
        let update = script.update(&chart.candles, None, 5 * HOUR + 5_000);
        assert!(!update.rebuilt, "the same history, one candle longer");
        assert_eq!(update.alerts.len(), 1);
    }

    /// A chart holding live bar 2 (closing 9.0), refreshing since `begun` with a fetch that
    /// answers bar 2 closing 2.0; the live bar arrived `live_after` after the fetch began.
    fn refreshed_over_live_bar(live_after: Duration, quiet: bool) -> Chart {
        let begun = Instant::now();
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = vec![candle(1, 1.0), candle(2, 9.0)];
        chart.last_fetch = begun;
        let arrived = if quiet {
            begun - live_after
        } else {
            begun + live_after
        };
        chart.live = Some(LiveMark::new(2, arrived));
        let (sender, receiver) = mpsc::channel();
        sender
            .send(Ok(Fetched {
                candles: vec![candle(1, 1.0), candle(2, 2.0)],
                bars: Vec::new(),
                series: Vec::new(),
                limit: CANDLE_LIMIT,
                opening: None,
                borrowed: false,
                provided_ms: crate::clock::now_ms(),
            }))
            .unwrap();
        chart.inbox = Some(receiver);
        chart.receive_fetch(Timeframe::HOUR_1);
        chart
    }

    #[test]
    fn an_answer_is_as_old_as_the_provider_gave_it_not_as_it_was_collected() {
        let mut chart = Chart::blank(1, "pair", DataSource::DexScreener);
        let given_ms = crate::clock::now_ms() - 90_000;
        let (sender, receiver) = mpsc::channel();
        sender
            .send(Ok(Fetched {
                candles: vec![candle(1, 1.0)],
                bars: Vec::new(),
                series: Vec::new(),
                limit: CANDLE_LIMIT,
                opening: None,
                borrowed: false,
                provided_ms: given_ms,
            }))
            .unwrap();
        chart.inbox = Some(receiver);
        chart.receive_fetch(Timeframe::HOUR_1);
        assert_eq!(chart.provided_ms, Some(given_ms));
        assert!(chart.last_data_ms.is_some_and(|at| at > given_ms));
    }

    #[test]
    fn a_refresh_keeps_a_live_bar_that_arrived_while_it_was_out() {
        let chart = refreshed_over_live_bar(Duration::from_millis(200), false);
        assert_eq!(chart.candles[1].close, 9.0);
    }

    #[test]
    fn a_refresh_updates_the_forming_bar_once_the_socket_went_quiet() {
        let chart = refreshed_over_live_bar(Duration::from_secs(30), true);
        assert_eq!(chart.candles[1].close, 2.0);
    }

    #[test]
    fn an_older_page_for_a_timeframe_the_chart_left_is_dropped() {
        let mut chart = chart_awaiting_older(&[10, 11], Ok(vec![candle(7, 1.0)]));
        chart.receive_older(Timeframe::DAY_1);
        assert_eq!(open_times(&chart), vec![10, 11]);
        assert!(chart.older_inbox.is_none());
    }

    #[test]
    fn a_failed_older_page_is_not_retried_at_once() {
        let mut chart = chart_awaiting_older(
            &[10, 11],
            Err(ProviderError::refused(
                degenview_market_core::DataSource::Binance,
                "offline",
            )),
        );
        chart.receive_older(Timeframe::HOUR_1);
        assert_eq!(open_times(&chart), vec![10, 11]);
        assert!(
            !chart.older.should_request(true, true, 2, Instant::now()),
            "it waits before asking again"
        );
    }

    #[test]
    fn an_empty_older_page_is_the_start_of_history() {
        let mut chart = chart_awaiting_older(&[10, 11], Ok(Vec::new()));
        chart.receive_older(Timeframe::HOUR_1);
        assert!(!chart.older.should_request(true, true, 2, Instant::now()));
    }

    #[test]
    fn changing_the_market_forgets_the_history_behind_the_old_one() {
        let mut chart = chart_awaiting_older(&[10, 11], Ok(Vec::new()));
        chart.receive_older(Timeframe::HOUR_1);
        chart.reset_history();
        assert!(chart.older.should_request(true, true, 2, Instant::now()));
    }

    #[test]
    fn a_history_that_restarts_is_still_wanted_back_to_the_date_asked() {
        let mut chart = chart_awaiting_older(&[10, 11], Ok(Vec::new()));
        chart.seek_back_to(Moment::At(0));
        // A newer page that does not join the candles held replaces them.
        chart.reset_history();
        assert_eq!(chart.seek, Some(Moment::At(0)));
        chart.forget_candles();
        assert_eq!(chart.seek, None, "another market's candles");
    }

    #[test]
    fn a_first_look_whose_history_failed_is_not_waited_for() {
        let mut chart = chart_awaiting_older(&[10, 11], Ok(Vec::new()));
        chart.partial = true;
        let before = Moment::At(0);
        let reach = |chart: &Chart| chart.reach(Timeframe::HOUR_1, before);
        assert!(matches!(reach(&chart), Reach::Waiting));
        chart.error = Some(ProviderError::new(
            DataSource::MetaTrader,
            ErrorKind::Downloading,
        ));
        assert!(matches!(reach(&chart), Reach::Waiting), "still coming");
        chart.error = Some(ProviderError::interrupted(DataSource::MetaTrader));
        assert!(matches!(reach(&chart), Reach::Failed));
        // Asking again asks the provider again.
        chart.seek_back_to(before);
        assert!(matches!(reach(&chart), Reach::Waiting));
    }

    #[test]
    fn a_new_market_is_not_told_what_the_old_one_answered() {
        let mut chart = Chart::blank(1, "GONE", DataSource::Binance);
        chart.error = Some(ProviderError::new(
            DataSource::Binance,
            ErrorKind::UnknownSymbol,
        ));
        let (_sender, receiver) = mpsc::channel();
        chart.inbox = Some(receiver);
        chart.loading = true;

        chart.replace_market(&WatchlistInstrument::from_market(
            DataSource::Binance,
            "BTCUSDT",
            "BTCUSDT",
        ));

        assert_eq!(chart.error, None);
        assert!(!chart.is_unlisted(), "the new market is streamed at once");
        assert!(chart.inbox.is_none() && !chart.loading);
    }

    /// A request is out, and `answer` is what came back for it.
    fn answer_fetch(chart: &mut Chart, answer: Result<Vec<Kline>, ProviderError>) {
        let (sender, receiver) = mpsc::channel();
        let fetched = answer.map(|candles| Fetched {
            candles,
            bars: Default::default(),
            series: Vec::new(),
            limit: CANDLE_LIMIT,
            opening: None,
            borrowed: false,
            provided_ms: crate::clock::now_ms(),
        });
        sender.send(fetched).expect("the chart holds the receiver");
        chart.inbox = Some(receiver);
        chart.loading = true;
        chart.receive_fetch(Timeframe::MINUTE_1);
    }

    #[test]
    fn a_chart_awaits_its_first_answer_once_for_each_series_it_is_put_on() {
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Kraken);
        assert!(chart.awaited_for().is_none(), "nothing is asked yet");
        chart.loading = true;
        chart.last_fetch = Instant::now() - Duration::from_secs(5);
        assert!(chart.awaited_for().is_some_and(|wait| wait.as_secs() >= 5));

        // The market has no candles: that is an answer, and asking again is only a refresh.
        answer_fetch(&mut chart, Ok(Vec::new()));
        assert!(chart.awaited_for().is_none());
        chart.loading = true;
        assert!(chart.candles.is_empty() && chart.awaited_for().is_none());

        // Another timeframe or session drops the candles, and what arrived with them. The request
        // for the new one begins a wait of its own, not a continuation of the last.
        answer_fetch(&mut chart, Ok(vec![candle(1, 1.0)]));
        chart.forget_candles();
        chart.loading = true;
        chart.last_fetch = Instant::now();
        assert!(chart.awaited_for().is_some_and(|wait| wait.as_secs() < 5));
    }

    #[test]
    fn replacing_a_chart_from_a_watchlist_updates_its_market_metadata() {
        let mut chart = Chart::blank(1, "OldPairAddress", DataSource::DexScreener);
        chart.chart.set_title(Some("OLD/USDC".into()));
        chart.pm_series.push(PmSeries {
            token_id: "old-choice".into(),
            label: "Old choice".into(),
        });

        let mut prediction = WatchlistInstrument::from_market(
            DataSource::Polymarket,
            "Will it rain?",
            "CaseSensitiveToken",
        );
        prediction.image_url = Some("https://img/rain.png".into());
        chart.replace_market(&prediction);

        assert_eq!(chart.symbol, "CaseSensitiveToken");
        assert_eq!(chart.source, DataSource::Polymarket);
        assert_eq!(chart.display_title(), "Will it rain?");
        assert_eq!(chart.image_url, prediction.image_url);
        assert!(chart.pm_series.is_empty());

        let bitcoin = WatchlistInstrument::from_market(DataSource::Binance, "BTCUSDT", "BTCUSDT");
        chart.replace_market(&bitcoin);
        assert_eq!(chart.symbol, "BTCUSDT");
        assert_eq!(chart.display_title(), "BTCUSDT");
        assert_eq!(chart.chart.title(), None);
        assert_eq!(chart.image_url, None);
    }

    #[test]
    fn a_multi_choice_fetch_reads_candles_from_the_first_choice_with_history() {
        let bar = |time: i64| Kline {
            open_time: time,
            close_time: time + 1,
            open: 0.5,
            high: 0.5,
            low: 0.5,
            close: 0.5,
            volume: 0.0,
        };
        let choices = || {
            vec![
                ("a".into(), Vec::new()),
                ("b".into(), vec![bar(1), bar(2)]),
                ("c".into(), vec![bar(3)]),
            ]
        };
        // The lead choice has no history: the next one's stands in, and says so.
        let fetched = Fetched::from_choices(DataSource::Polymarket, "a", choices(), CANDLE_LIMIT)
            .expect("some history");
        assert_eq!(fetched.candles.len(), 2);
        assert_eq!(fetched.series.len(), 3);
        assert!(fetched.borrowed);
        let own = Fetched::from_choices(DataSource::Polymarket, "c", choices(), CANDLE_LIMIT)
            .expect("some history");
        assert_eq!((own.candles.len(), own.borrowed), (1, false));
        let none = Fetched::from_choices(
            DataSource::Polymarket,
            "a",
            vec![("a".into(), Vec::new())],
            CANDLE_LIMIT,
        );
        assert_eq!(
            none.err(),
            Some(ProviderError::new(
                DataSource::Polymarket,
                ErrorKind::NoData
            ))
        );
    }

    #[test]
    fn a_prediction_chart_keeps_its_title_and_choices_through_a_save() {
        let mut saved = PersistedChart {
            session: Default::default(),
            timeframe: None,
            id: 1,
            symbol: "111".into(),
            source: DataSource::Polymarket,
            log_scale: false,
            scale_mode: None,
            scale_inverted: false,
            ignore_indicator_scale: false,
            y_zoom: 1.0,
            indicators: IndicatorConfig::default(),
            appearance: crate::model::ChartAppearance::default(),
            drawings: Default::default(),
            pine_instances: Vec::new(),
            candle_count: 0,
            viewport: Default::default(),
            title: Some("Fed decision".into()),
            card: None,
            pm_series: vec![
                PmSeries {
                    token_id: "111".into(),
                    label: "Cut".into(),
                },
                PmSeries {
                    token_id: "222".into(),
                    label: "Hold".into(),
                },
            ],
            image_url: Some("https://img/fed.png".into()),
            overlays: Default::default(),
            legend_collapsed: false,
            hidden: false,
        };
        let encoded = serde_json::to_value(&saved).expect("serialize");
        assert_eq!(encoded["pm_series"][0]["tokenID"], "111");
        let decoded: PersistedChart = serde_json::from_value(encoded.clone()).expect("round trip");
        assert_eq!(decoded.title.as_deref(), Some("Fed decision"));
        assert_eq!(decoded.pm_series, saved.pm_series);
        // A row from before prediction titles decodes with neither.
        let mut old = encoded;
        old.as_object_mut().unwrap().remove("title");
        old.as_object_mut().unwrap().remove("pm_series");
        old.as_object_mut().unwrap().remove("image_url");
        saved.title = None;
        saved.pm_series.clear();
        saved.image_url = None;
        let decoded: PersistedChart = serde_json::from_value(old).expect("old row");
        assert_eq!(decoded.title, None);
        assert!(decoded.pm_series.is_empty());
        assert_eq!(decoded.image_url, None);
    }

    #[test]
    fn a_pending_market_pin_survives_the_saved_chart_and_an_old_row_restores_auto_on() {
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.chart.place_prices_for_test(90_000.0, 100_000.0);
        chart.chart.reset_view_for_market();
        assert!(
            !chart.chart.prices_fit_screen(),
            "Auto is off pending the pin"
        );
        let saved = chart.persisted();
        assert!(saved.viewport.pin_prices_on_draw);
        assert_eq!(saved.viewport.price_range, None);

        // Hidden so restoring does not start a fetch.
        let restored = Chart::restored(
            PersistedChart {
                hidden: true,
                ..saved.clone()
            },
            Timeframe::HOUR_1,
            &egui::Context::default(),
        );
        assert!(
            !restored.chart.prices_fit_screen(),
            "Auto stays off across saved chart persistence"
        );
        assert_eq!(restored.chart.saved_viewport().price_range, None);
        assert!(restored.persisted().viewport.pin_prices_on_draw);

        // A saved row from before the pending pin has nothing to wait for: Auto is on.
        let mut old = saved;
        old.viewport.pin_prices_on_draw = false;
        let old_restored = Chart::restored(
            PersistedChart {
                hidden: true,
                ..old
            },
            Timeframe::HOUR_1,
            &egui::Context::default(),
        );
        assert!(old_restored.chart.prices_fit_screen());
    }

    #[test]
    fn a_chart_keeps_the_candle_count_a_layout_saved() {
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.chart.set_visible_candles(37);
        let saved = chart.persisted();
        assert_eq!(
            saved.candle_count, 37,
            "the count is written as it is shown"
        );
        // A hidden chart is restored without a fetch, which the count does not need.
        let restored = Chart::restored(
            PersistedChart {
                hidden: true,
                ..saved
            },
            Timeframe::HOUR_1,
            &egui::Context::default(),
        );
        assert_eq!(restored.chart.visible_candles(), 37);
        assert_eq!(restored.persisted().candle_count, 37, "and written again");
    }

    /// An exchange open a few hours a day is reached from much further back than a market open
    /// around the clock: the same stretch of time holds that many fewer bars.
    #[test]
    fn a_replay_reaches_further_back_on_an_exchange_with_short_hours() {
        let quarter = Timeframe::parse("15m").unwrap();
        let step = quarter.nominal_ms();
        let start = 2_000_000 * step;
        let back = Some(start - 2 * market::history::FULL_CANDLES as i64 * step);
        for (symbol, source, reaches) in [
            ("BTCUSDT", DataSource::Binance, false),
            ("2222.SR", DataSource::Yahoo, true),
            ("FPT", DataSource::Vci, true),
        ] {
            let mut chart = Chart::blank(1, symbol, source);
            chart.candles = (0..1_000).map(|n| candle(start + n * step, 1.0)).collect();
            assert_eq!(chart.replay_wants_older(quarter, back), reaches, "{symbol}");
        }
    }

    /// The history a chart first loads covers days on a short timeframe and years on a long one:
    /// a replay that starts before it has the chart fetch back, or say why it cannot.
    #[test]
    fn a_replay_before_the_loaded_history_asks_for_older_candles() {
        let quarter = Timeframe::parse("15m").unwrap();
        let step = quarter.nominal_ms();
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        let start = 2_000_000 * step;
        chart.candles = (0..1_000).map(|n| candle(start + n * step, 1.0)).collect();

        // Live, or replaying well inside the history: nothing to fetch.
        assert!(!chart.replay_wants_older(quarter, None));
        assert!(!chart.replay_wants_older(quarter, Some(start + 600 * step)));
        assert_eq!(chart.replay_gap(quarter, Some(start + 600 * step)), None);
        // A few bars in, or before all of them.
        assert!(chart.replay_wants_older(quarter, Some(start + 10 * step)));
        assert_eq!(chart.replay_gap(quarter, Some(start + 10 * step)), None);
        let before = Some(start - 3_000 * step);
        assert!(chart.replay_wants_older(quarter, before));
        assert_eq!(chart.replay_gap(quarter, before), Some(ReplayGap::Loading));

        // Further back than a chart ever holds: not worth a page.
        let out_of_reach = Some(start - 200_000 * step);
        assert!(!chart.replay_wants_older(quarter, out_of_reach));
        assert_eq!(
            chart.replay_gap(quarter, out_of_reach),
            Some(ReplayGap::Unavailable)
        );
        // The provider has nothing older.
        chart.older.started();
        chart.older.arrived(0);
        assert_eq!(
            chart.replay_gap(quarter, before),
            Some(ReplayGap::Unavailable)
        );
    }

    #[test]
    fn batches_older_for_scripts_only_away_from_a_manual_edge_or_replay() {
        assert!(batches_older_for_scripts(false, true, false));
        assert!(!batches_older_for_scripts(true, true, false));
        assert!(!batches_older_for_scripts(false, true, true));
        assert!(!batches_older_for_scripts(false, false, false));
    }

    #[test]
    fn a_script_backfill_buffers_pages_and_prepends_them_once() {
        let step = Timeframe::HOUR_1.nominal_ms();
        let start = 10_000 * step;
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = (0..500)
            .map(|index| candle(start + index as i64 * step, 1.0))
            .collect();
        let revision = chart.chart.candles_revision();
        chart.older.started();
        chart.older_batch = Some(OlderBatch::default());
        let mut oldest = chart.candles[0].open_time;
        for page in 0..5usize {
            let bars: Vec<Kline> = (0..1_000)
                .map(|index| candle(oldest - (1_000 - index as i64) * step, 1.0))
                .collect();
            oldest -= 1_000 * step;
            let (sender, receiver) = mpsc::channel();
            sender.send(Ok(bars)).expect("page");
            chart.older_inbox = Some(OlderRequest {
                receiver,
                source: DataSource::Binance,
                symbol: "BTCUSDT".into(),
                session: Default::default(),
                timeframe: Timeframe::HOUR_1,
                generation: chart.older_generation.load(Ordering::Acquire),
                batching: true,
                feed: 0,
            });
            chart.receive_older(Timeframe::HOUR_1);
            if page < 4 {
                assert_eq!(chart.candles.len(), 500, "page {page} stays buffered");
                assert_eq!(
                    chart.chart.candles_revision(),
                    revision,
                    "no script replay per page"
                );
                assert_eq!(
                    chart.older_batch.as_ref().map(|batch| batch.pages),
                    Some(page + 1)
                );
            }
        }
        assert_eq!(chart.candles.len(), 5_500, "one prepend of all five pages");
        assert_eq!(chart.chart.candles_revision(), revision.wrapping_add(1));
        assert!(chart.older_batch.is_none());
        assert!(!chart.older.is_loading());
        assert!(
            chart
                .candles
                .windows(2)
                .all(|pair| pair[0].open_time < pair[1].open_time)
        );
        assert_eq!(
            chart.candles.first().map(|bar| bar.open_time),
            Some(5_000 * step)
        );
    }

    #[test]
    fn a_script_backfill_applies_what_it_collected_when_history_ends() {
        let step = Timeframe::HOUR_1.nominal_ms();
        let start = 10_000 * step;
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = (0..500)
            .map(|index| candle(start + index as i64 * step, 1.0))
            .collect();
        chart.older.started();
        chart.older_batch = Some(OlderBatch::default());
        let oldest = chart.candles[0].open_time;
        let feed = |chart: &mut Chart, page: Vec<Kline>| {
            let (sender, receiver) = mpsc::channel();
            sender.send(Ok(page)).expect("page");
            chart.older_inbox = Some(OlderRequest {
                receiver,
                source: DataSource::Binance,
                symbol: "BTCUSDT".into(),
                session: Default::default(),
                timeframe: Timeframe::HOUR_1,
                generation: chart.older_generation.load(Ordering::Acquire),
                batching: true,
                feed: 0,
            });
            chart.receive_older(Timeframe::HOUR_1);
        };
        feed(
            &mut chart,
            (0..1_000)
                .map(|index| candle(oldest - (1_000 - index as i64) * step, 1.0))
                .collect(),
        );
        assert_eq!(chart.candles.len(), 500);
        feed(&mut chart, Vec::new());
        assert_eq!(chart.candles.len(), 1_500);
        assert!(chart.older_batch.is_none());
        assert!(chart.older.is_exhausted());
    }

    #[test]
    fn an_older_page_from_a_superseded_generation_is_dropped() {
        let mut chart = chart_awaiting_older(&[10, 11], Ok(vec![candle(7, 1.0)]));
        chart.cancel_older_generation();
        chart.receive_older(Timeframe::HOUR_1);
        assert_eq!(open_times(&chart), vec![10, 11]);
        assert!(chart.older_inbox.is_none());
        assert!(chart.older_batch.is_none());
    }

    #[test]
    fn rapid_switches_fetch_the_first_and_coalesce_the_repeats_without_network() {
        let ctx = egui::Context::default();
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        let start = Instant::now();
        chart.set_test_now(Some(start));
        chart.go_offline();
        chart.fetch_switch(Timeframe::HOUR_1, &ctx);
        assert!(
            chart.pending_fetch.is_none(),
            "the first choice goes at once"
        );
        assert_eq!(
            chart.test_submits,
            [("BTCUSDT".to_owned(), market::history::INITIAL_CANDLES, true)]
        );

        let first_repeat = start + Duration::from_millis(50);
        chart.set_test_now(Some(first_repeat));
        chart.symbol = "ETHUSDT".into();
        chart.fetch_switch(Timeframe::HOUR_1, &ctx);
        assert!(
            chart.pending_fetch.is_some(),
            "a repeat waits out the window"
        );
        assert!(chart.inbox.is_some() && chart.loading);
        let first_deadline = chart.pending_fetch.as_ref().expect("pending").deadline;
        assert_eq!(first_deadline, first_repeat + SWITCH_DEBOUNCE);
        assert_eq!(
            chart.test_submits.len(),
            1,
            "the repeat did not reach a worker"
        );

        let second_repeat = start + Duration::from_millis(100);
        chart.set_test_now(Some(second_repeat));
        chart.symbol = "SOLUSDT".into();
        chart.fetch_switch(Timeframe::HOUR_1, &ctx);
        let second_deadline = chart.pending_fetch.as_ref().expect("pending").deadline;
        assert_eq!(second_deadline, second_repeat + SWITCH_DEBOUNCE);
        assert_eq!(
            chart.test_submits.len(),
            1,
            "the replaced pending job never runs"
        );

        chart.flush_pending_fetch(&ctx, second_deadline - Duration::from_millis(1));
        assert!(chart.pending_fetch.is_some(), "not quiet yet");
        assert_eq!(chart.test_submits.len(), 1);
        chart.flush_pending_fetch(&ctx, second_deadline);
        assert!(chart.pending_fetch.is_none(), "once quiet it is submitted");
        assert_eq!(
            chart.test_submits,
            [
                ("BTCUSDT".to_owned(), market::history::INITIAL_CANDLES, true),
                ("SOLUSDT".to_owned(), market::history::INITIAL_CANDLES, true),
            ],
            "only the first and the last switch reach the worker"
        );
        assert_eq!(
            chart.last_fetch, second_deadline,
            "flush stamps the launch time"
        );
    }

    #[test]
    fn a_failed_or_empty_first_fetch_retries_with_the_initial_count() {
        let ctx = egui::Context::default();
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        let start = Instant::now();
        chart.set_test_now(Some(start));
        chart.go_offline();
        chart.fetch(Timeframe::HOUR_1, &ctx);
        assert_eq!(
            chart.test_submits.last(),
            Some(&("BTCUSDT".to_owned(), market::history::INITIAL_CANDLES, true))
        );
        // The offline job was dropped: its receiver sees an interrupted first load.
        chart.receive_fetch(Timeframe::HOUR_1);
        assert!(chart.error.is_some());
        assert!(chart.candles.is_empty());

        chart.set_test_now(Some(start + Duration::from_secs(10)));
        chart.fetch(Timeframe::HOUR_1, &ctx);
        assert_eq!(
            chart.test_submits.last(),
            Some(&("BTCUSDT".to_owned(), market::history::INITIAL_CANDLES, true)),
            "a failed first load retries as an initial load, not a 500-bar refresh"
        );

        answer_fetch(&mut chart, Ok(vec![candle(1, 1.0)]));
        assert_eq!(chart.candles.len(), 1, "the initial load succeeded");
        chart.set_test_now(Some(start + Duration::from_secs(16)));
        chart.fetch(Timeframe::HOUR_1, &ctx);
        assert_eq!(
            chart.test_submits.last(),
            Some(&("BTCUSDT".to_owned(), CANDLE_LIMIT, false)),
            "once loaded, a refresh asks for 500"
        );

        // An empty answer does not complete a first load either.
        chart.candles.clear();
        chart.chart.note_candles_changed();
        answer_fetch(&mut chart, Ok(Vec::new()));
        chart.fetch(Timeframe::HOUR_1, &ctx);
        assert_eq!(
            chart.test_submits.last(),
            Some(&("BTCUSDT".to_owned(), market::history::INITIAL_CANDLES, true))
        );
    }

    /// Delivers one page or error to a chart that is collecting an automatic script backfill.
    fn feed_batch_page(chart: &mut Chart, page: Result<Vec<Kline>, ProviderError>) {
        let (sender, receiver) = mpsc::channel();
        sender.send(page).expect("page");
        chart.older_inbox = Some(OlderRequest {
            receiver,
            source: DataSource::Binance,
            symbol: "BTCUSDT".into(),
            session: Default::default(),
            timeframe: Timeframe::HOUR_1,
            generation: chart.older_generation.load(Ordering::Acquire),
            batching: true,
            feed: 0,
        });
        chart.receive_older(Timeframe::HOUR_1);
    }

    #[test]
    fn an_older_batch_continues_from_the_buffered_cursor() {
        let step = Timeframe::HOUR_1.nominal_ms();
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = (0..500)
            .map(|index| candle((10_000 + index) * step, 1.0))
            .collect();
        chart.chart.add_pine_instance(None, "S", "indicator(\"S\")");
        chart.go_offline();
        chart.older.started();
        chart.older_batch = Some(OlderBatch {
            bars: (0..100)
                .map(|index| candle((9_000 + index) * step, 1.0))
                .collect(),
            pages: 1,
        });
        let ctx = egui::Context::default();
        chart.request_older(Timeframe::HOUR_1, None, &ctx);
        assert_eq!(
            chart.test_older_ends,
            [9_000 * step],
            "the next page ends at the oldest buffered bar, not the oldest held one"
        );
        assert!(chart.older_batch.is_some(), "the batch is still collecting");
    }

    #[test]
    fn a_script_backfill_stops_batching_at_the_page_cap() {
        let step = Timeframe::HOUR_1.nominal_ms();
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = (0..500)
            .map(|index| candle((10_000 + index) * step, 1.0))
            .collect();
        let mut oldest = chart.candles[0].open_time;
        chart.older.started();
        chart.older_batch = Some(OlderBatch::default());
        for page in 1..=OLDER_BATCH_PAGES {
            let bars: Vec<Kline> = (0..100)
                .map(|index| candle(oldest - (100 - index as i64) * step, 1.0))
                .collect();
            oldest -= 100 * step;
            feed_batch_page(&mut chart, Ok(bars));
            if page < OLDER_BATCH_PAGES {
                assert_eq!(chart.candles.len(), 500, "page {page} stays buffered");
                assert_eq!(
                    chart.older_batch.as_ref().map(|batch| batch.pages),
                    Some(page)
                );
            }
        }
        assert_eq!(chart.candles.len(), 500 + OLDER_BATCH_PAGES * 100);
        assert!(chart.older_batch.is_none());
        assert!(!chart.older.is_loading());
        assert!(!chart.older.is_exhausted());
    }

    #[test]
    fn a_partial_batch_applies_its_buffer_and_backs_off_after_an_error() {
        let step = Timeframe::HOUR_1.nominal_ms();
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = (0..500)
            .map(|index| candle((10_000 + index) * step, 1.0))
            .collect();
        let oldest = chart.candles[0].open_time;
        chart.older.started();
        chart.older_batch = Some(OlderBatch::default());
        let bars: Vec<Kline> = (0..100)
            .map(|index| candle(oldest - (100 - index as i64) * step, 1.0))
            .collect();
        feed_batch_page(&mut chart, Ok(bars));
        assert_eq!(chart.candles.len(), 500, "the page is buffered");
        feed_batch_page(
            &mut chart,
            Err(ProviderError::refused(DataSource::Binance, "offline")),
        );
        assert_eq!(chart.candles.len(), 600, "the buffered stretch is applied");
        assert_eq!(chart.candles[0].open_time, oldest - 100 * step);
        assert!(chart.older_batch.is_none());
        assert!(!chart.older.is_loading());
        let now = Instant::now();
        assert!(
            !chart.older.should_request(true, true, 600, now),
            "a failed batch backs off"
        );
        assert!(chart.older.should_request(
            true,
            true,
            600,
            now + market::history::RETRY_AFTER + Duration::from_millis(1)
        ));
    }

    #[test]
    fn forgetting_or_cancelling_drops_a_buffered_older_batch() {
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = vec![candle(10_000, 1.0)];
        chart.older.started();
        chart.older_batch = Some(OlderBatch {
            bars: vec![candle(9_000, 1.0)],
            pages: 1,
        });
        chart.reset_history();
        assert!(chart.older_batch.is_none());
        assert!(!chart.older.is_loading());
        assert!(chart.older.untouched());
        assert_eq!(
            chart.candles.len(),
            1,
            "reset_history only forgets the batch"
        );

        chart.older.started();
        chart.older_batch = Some(OlderBatch {
            bars: vec![candle(9_000, 1.0)],
            pages: 1,
        });
        chart.first_load_done = true;
        chart.candles.clear();
        chart.cancel_requests();
        assert!(chart.older_batch.is_none());
        assert!(!chart.older.is_loading());
        assert!(
            !chart.first_load_done,
            "a chart hidden before its data arrives retries as a first load"
        );
    }

    #[test]
    fn reaching_the_manual_edge_or_entering_replay_applies_an_active_batch_at_once() {
        let step = Timeframe::HOUR_1.nominal_ms();
        let build = |start: i64| {
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.candles = (0..500)
                .map(|index| candle((start + index) * step, 1.0))
                .collect();
            chart.chart.add_pine_instance(None, "S", "indicator(\"S\")");
            chart.older.started();
            chart.older_batch = Some(OlderBatch {
                bars: (0..300)
                    .map(|index| candle((start - 300 + index) * step, 1.0))
                    .collect(),
                pages: 3,
            });
            chart
        };
        let ctx = egui::Context::default();

        // Manual scroll to the oldest bar.
        let mut manual = build(10_000);
        manual.chart.set_near_oldest_for_test(true);
        manual.go_offline();
        manual.request_older(Timeframe::HOUR_1, None, &ctx);
        assert_eq!(manual.candles.len(), 800);
        assert_eq!(manual.candles[0].open_time, 9_700 * step);
        assert!(manual.older_batch.is_none());
        assert!(manual.test_older_ends.is_empty(), "no new page yet");
        // The next update is a plain single page from the new oldest candle.
        manual.request_older(Timeframe::HOUR_1, None, &ctx);
        assert_eq!(manual.test_older_ends, [9_700 * step]);
        assert!(manual.older_batch.is_none());

        // Replay cut before the held candles.
        let mut replay = build(10_000);
        replay.go_offline();
        let cut = Some((10_000 - 100) * step);
        replay.request_older(Timeframe::HOUR_1, cut, &ctx);
        assert_eq!(replay.candles.len(), 800);
        assert_eq!(replay.candles[0].open_time, 9_700 * step);
        assert!(replay.older_batch.is_none());
        assert!(replay.test_older_ends.is_empty());
    }

    fn perf_value(snapshot: &[(&'static str, u64)], name: &str) -> u64 {
        snapshot
            .iter()
            .find(|(key, _)| *key == name)
            .map_or(0, |(_, value)| *value)
    }

    /// Baseline of the workspace chart's backfill merge path, without a network request or a
    /// script: a held 500-bar series with 5 older pages of 1000 bars delivered to
    /// `receive_older` (no `ChartRuns` on this level, so reruns is always 0; script reruns are
    /// measured by the Pine pan/tick tests). Prints `PERF backfill ...` and a `history::refreshed`
    /// copy over 5500 bars. Counters are process-global, so run it with
    /// `cargo test --release --lib perf_backfill_pages -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore]
    fn perf_backfill_pages() {
        crate::perf::enable_for_tests();
        let step = Timeframe::HOUR_1.nominal_ms();
        let start = 10_000 * step;
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = (0..500)
            .map(|index| candle(start + index as i64 * step, 1.0))
            .collect();
        let initial_bars = chart.candles.len();
        crate::perf::reset();
        let pages = 5usize;
        let page_size = 1_000usize;
        let started = Instant::now();
        for _ in 0..pages {
            let oldest = chart.candles.first().expect("some bars").open_time;
            let page: Vec<Kline> = (0..page_size)
                .map(|index| {
                    let time = oldest - (page_size as i64 - index as i64) * step;
                    candle(time, 1.0)
                })
                .collect();
            let (sender, receiver) = mpsc::channel();
            sender.send(Ok(page)).expect("the page is sent");
            let session = chart.shown_session;
            let symbol = chart.symbol.clone();
            chart.older.started();
            chart.older_inbox = Some(OlderRequest {
                session,
                receiver,
                source: DataSource::Binance,
                symbol,
                timeframe: Timeframe::HOUR_1,
                generation: 0,
                batching: false,
                feed: 0,
            });
            chart.receive_older(Timeframe::HOUR_1);
        }
        let ms = started.elapsed().as_secs_f64() * 1_000.0;
        let refreshed_started = Instant::now();
        // An empty fetch of a plain source copies `held` back unchanged: the merge cost over 5500
        // bars, what `receive_fetch` pays when no newer candle arrived.
        let refreshed =
            market::history::refreshed(DataSource::Binance, &chart.candles, Vec::new(), false);
        let refreshed_ns = refreshed_started.elapsed().as_nanos() as u64;
        let refresh_count = market::history::refresh_count(
            DataSource::Binance,
            &chart.symbol,
            chart.candles.len(),
            CANDLE_LIMIT,
        );
        let snapshot = crate::perf::snapshot();
        // `older_submit` stays 0 on purpose: the test feeds pages straight to `receive_older`
        // without a `request_older`/network pass (the submit path needs a windowed chart).
        let initial_count = crate::service::chart_series::initial_count(
            DataSource::Binance,
            &chart.symbol,
            Timeframe::HOUR_1,
        );
        println!(
            "PERF backfill pages={pages} bars={} reruns=0 ms={ms:.3} received={} added={} prepend_ns={} refreshed_ns={refreshed_ns} refreshed_bars={} refreshed_restarted={} prepend_ops={} refreshed_ops=1 short_scripts_before={} short_scripts_now={} short_scripts_no_scripts={} untouched={} initial_count={initial_count} refresh_count={refresh_count} older_submit={} older_submit_note=not_triggered_without_request_older",
            chart.candles.len(),
            perf_value(&snapshot, "older_received"),
            perf_value(&snapshot, "older_added"),
            perf_value(&snapshot, "older_prepend.ns"),
            refreshed.candles.len(),
            refreshed.restarted,
            perf_value(&snapshot, "older_prepend_ops"),
            market::history::short_for_scripts(true, initial_bars),
            market::history::short_for_scripts(true, chart.candles.len()),
            market::history::short_for_scripts(false, chart.candles.len()),
            chart.older.untouched(),
            perf_value(&snapshot, "older_submit"),
        );
    }

    /// A script's auto-backfill: five older pages delivered to a batching chart (500 held
    /// bars), collected and put in front in one prepend. Prints pages against `older_prepend_ops`
    /// and the card's revision before/after; the scripts replay once, not per page. Run with
    /// `cargo test --release --lib perf_script_backfill_batch -- --ignored --nocapture --test-threads=1`.
    #[test]
    #[ignore]
    fn perf_script_backfill_batch() {
        crate::perf::enable_for_tests();
        let step = Timeframe::HOUR_1.nominal_ms();
        let start = 10_000 * step;
        let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
        chart.candles = (0..500)
            .map(|index| candle(start + index as i64 * step, 1.0))
            .collect();
        let initial_bars = chart.candles.len();
        let revision_before = chart.chart.candles_revision();
        crate::perf::reset();
        chart.older.started();
        chart.older_batch = Some(OlderBatch::default());
        let mut oldest = chart.candles[0].open_time;
        let pages = 5usize;
        let page_size = 1_000usize;
        let started = Instant::now();
        for page in 0..pages {
            let bars: Vec<Kline> = (0..page_size)
                .map(|index| candle(oldest - (page_size as i64 - index as i64) * step, 1.0))
                .collect();
            oldest -= page_size as i64 * step;
            let (sender, receiver) = mpsc::channel();
            sender.send(Ok(bars)).expect("page");
            chart.older_inbox = Some(OlderRequest {
                receiver,
                source: DataSource::Binance,
                symbol: "BTCUSDT".into(),
                session: Default::default(),
                timeframe: Timeframe::HOUR_1,
                generation: chart.older_generation.load(Ordering::Acquire),
                batching: true,
                feed: 0,
            });
            chart.receive_older(Timeframe::HOUR_1);
            if page + 1 < pages {
                debug_assert_eq!(chart.candles.len(), initial_bars);
            }
        }
        let ms = started.elapsed().as_secs_f64() * 1_000.0;
        let snapshot = crate::perf::snapshot();
        let revision_after = chart.chart.candles_revision();
        let initial_count = crate::service::chart_series::initial_count(
            DataSource::Binance,
            &chart.symbol,
            Timeframe::HOUR_1,
        );
        let refresh_count = market::history::refresh_count(
            DataSource::Binance,
            &chart.symbol,
            chart.candles.len(),
            CANDLE_LIMIT,
        );
        println!(
            "PERF backfill_batch pages={pages} bars={} received={} added={} prepend_ops={} batch_applies={} batch_pages_applied={} buffered_pages={} prepend_ns={} ms={ms:.3} revision_before={revision_before} revision_after={revision_after} revision_steps={} reruns=1 initial_count={initial_count} refresh_count={refresh_count}",
            chart.candles.len(),
            perf_value(&snapshot, "older_received"),
            perf_value(&snapshot, "older_added"),
            perf_value(&snapshot, "older_prepend_ops"),
            perf_value(&snapshot, "older_batch_applies"),
            perf_value(&snapshot, "older_batch_pages_applied"),
            perf_value(&snapshot, "older_buffered_pages"),
            perf_value(&snapshot, "older_prepend.ns"),
            revision_after.wrapping_sub(revision_before),
        );
    }

    /// Prints the initial and refresh request sizes for representative markets: a native
    /// timeframe of a fast unpaced source asks for 2,000 bars, short-page/paced sources and
    /// folded timeframes keep 500, and every refresh asks for 500 (or all held for a source that
    /// restates history). The `initial_count` column is what a chart would request; OKX (300 a
    /// page), Coinbase (290) and Alpaca (sparse windows) keep 500.
    #[test]
    #[ignore]
    fn perf_initial_refresh_limits() {
        crate::perf::enable_for_tests();
        let folded = Timeframe::parse("22m").unwrap();
        for (source, symbol, timeframe) in [
            (DataSource::Binance, "BTCUSDT", Timeframe::HOUR_1),
            (DataSource::Bybit, "BTCUSDT", Timeframe::HOUR_1),
            (DataSource::Gate, "BTC_USDT", Timeframe::HOUR_1),
            (DataSource::Hyperliquid, "BTC", Timeframe::HOUR_1),
            (DataSource::Bitvavo, "BTC-EUR", Timeframe::HOUR_1),
            (DataSource::Okx, "BTC-USDT", Timeframe::HOUR_1),
            (DataSource::Coinbase, "BTC-USD", Timeframe::HOUR_1),
            (DataSource::Bitget, "BTCUSDT", Timeframe::HOUR_1),
            (DataSource::Mexc, "BTCUSDT", Timeframe::HOUR_1),
            (DataSource::Alpaca, "AAPL", Timeframe::HOUR_1),
            (DataSource::Bcs, "SBER", Timeframe::HOUR_1),
            (DataSource::Binance, "BTCUSDT", folded),
            (DataSource::Okx, "BTC-USDT", folded),
            (DataSource::Kraken, "BTC/USD", Timeframe::HOUR_1),
            (DataSource::CoinGecko, "bitcoin", Timeframe::DAY_1),
        ] {
            let initial = crate::service::chart_series::initial_count(source, symbol, timeframe);
            let refresh = market::history::refresh_count(source, symbol, 0, CANDLE_LIMIT);
            let refresh_held = market::history::refresh_count(source, symbol, 5_000, CANDLE_LIMIT);
            println!(
                "PERF limits source={source:?} symbol={symbol} timeframe={} initial_count={initial} refresh_count={refresh} refresh_count_held5000={refresh_held}",
                timeframe.label()
            );
        }
        assert_eq!(
            crate::service::chart_series::initial_count(
                DataSource::Binance,
                "BTCUSDT",
                Timeframe::HOUR_1
            ),
            market::history::INITIAL_CANDLES
        );
        for (source, symbol) in [
            (DataSource::Okx, "BTC-USDT"),
            (DataSource::Coinbase, "BTC-USD"),
            (DataSource::Alpaca, "AAPL"),
            (DataSource::Bcs, "SBER"),
        ] {
            assert_eq!(
                crate::service::chart_series::initial_count(source, symbol, Timeframe::HOUR_1),
                CANDLE_LIMIT,
                "{source:?}"
            );
        }
        assert_eq!(
            crate::service::chart_series::initial_count(DataSource::Okx, "BTC-USDT", folded),
            CANDLE_LIMIT
        );
        assert_eq!(
            crate::service::chart_series::initial_count(DataSource::Binance, "BTCUSDT", folded),
            CANDLE_LIMIT
        );
    }

    // MARK: On-disk candle cache

    fn wait_for_fetch(chart: &mut Chart, timeframe: Timeframe) {
        crate::service::work_queue::wait_until("chart fetch completes", || {
            chart.receive_fetch(timeframe);
            chart.inbox.is_none() && !chart.loading
        });
    }

    fn cache_key(symbol: &str) -> crate::store::chart_candle_cache::SeriesKey {
        crate::store::chart_candle_cache::SeriesKey::new(
            DataSource::Binance,
            symbol,
            SessionMode::Regular,
            Timeframe::MINUTE_1,
        )
    }

    fn allow_only(
        cache: &std::sync::Arc<crate::store::chart_candle_cache::CandleCache>,
        keys: &[crate::store::chart_candle_cache::SeriesKey],
    ) {
        let allowed = crate::store::chart_candle_cache::AllowedSeries::new(
            keys.iter().map(|key| key.asset_key()),
            [Timeframe::MINUTE_1.label().to_owned()],
        );
        crate::store::chart_candle_cache::apply_enabled_on(cache, true, allowed);
        crate::store::chart_candle_cache::wait_for_background();
    }

    #[test]
    fn an_eligible_cached_series_is_shown_at_once_and_a_refresh_is_due() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let bars = vec![
            candle(60_000, 1.0),
            candle(120_000, 2.0),
            candle(180_000, 3.0),
        ];
        let key = cache_key("BTCUSDT");
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            temp.cache.storage().store_bars(&key, &bars);
            let mut chart =
                Chart::new(1, "BTCUSDT", DataSource::Binance, Timeframe::MINUTE_1, &ctx);
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(
                chart.candles, bars,
                "the cached bars are drawn without a network fetch"
            );
            assert!(chart.error.is_none());
            assert!(chart.partial, "cached bars are a first look, not live data");
            assert_eq!(
                chart.candles_feed,
                Some(0),
                "the cached series belongs to the source's stable feed"
            );
            assert!(chart.refresh_due(), "the tail is refreshed straight away");
            assert!(
                chart.data_as_of_ms.is_none() && chart.provided_ms.is_none(),
                "alerts and scripts must not take kept bars for current ones"
            );
            // The follow-up fetch is a normal refresh of the newest tail.
            chart.go_offline();
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            assert_eq!(
                chart.test_submits.last(),
                Some(&("BTCUSDT".to_owned(), CANDLE_LIMIT, false)),
                "the follow-up is a normal refresh of the newest tail"
            );
        });
    }

    #[test]
    fn an_eligible_network_fetch_is_normalized_and_written_to_the_cache() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let mut broken = candle(60_000, 1.0);
        broken.close = f64::NAN;
        let later = candle(120_000, 4.0);
        let earlier = candle(60_000, 2.0);
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.answer_next_fetch_with(vec![later.clone(), broken, earlier.clone()]);
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            assert_eq!(
                chart.test_submits,
                [(
                    "BTCUSDT".to_owned(),
                    market::history::SCRIPT_DEPTH as u32,
                    true
                )],
                "a fast eligible first load asks for the cache's 5000 bars"
            );
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            let cached = temp.cache.storage().load(&key, 5_000);
            assert_eq!(
                cached.iter().map(|bar| bar.close).collect::<Vec<_>>(),
                [2.0, 4.0],
                "only finite, sorted, deduplicated bars reach the cache"
            );
        });
    }

    #[test]
    fn with_the_setting_off_the_cache_is_neither_read_nor_written() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let cached = vec![candle(60_000, 1.0)];
        let network = vec![candle(60_000, 9.0), candle(120_000, 10.0)];
        with_cache(temp.cache.clone(), || {
            crate::store::chart_candle_cache::apply_enabled_on(
                &temp.cache,
                false,
                crate::store::chart_candle_cache::AllowedSeries::new(
                    [key.asset_key()],
                    [Timeframe::MINUTE_1.label().to_owned()],
                ),
            );
            crate::store::chart_candle_cache::wait_for_background();
            temp.cache.storage().store_bars(&key, &cached);
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.answer_next_fetch_with(network.clone());
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            assert_eq!(
                chart.test_submits.last(),
                Some(&("BTCUSDT".to_owned(), market::history::INITIAL_CANDLES, true)),
                "the initial count is unchanged while the cache is off"
            );
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.candles, network, "the network answer is shown");
            assert_eq!(
                temp.cache.storage().load(&key, 5_000),
                cached,
                "the cache was not written"
            );
        });
    }

    #[test]
    fn a_non_favorite_pair_is_not_cached() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let btc = cache_key("BTCUSDT");
        let eth = cache_key("ETHUSDT");
        let cached = vec![candle(60_000, 1.0)];
        let network = vec![candle(60_000, 7.0)];
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&eth));
            temp.cache.storage().store_bars(&btc, &cached);
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.answer_next_fetch_with(network.clone());
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.candles, network, "the cache hit was not used");
            assert_eq!(
                temp.cache.storage().load(&btc, 5_000),
                cached,
                "a pair outside Favorites is not written"
            );
        });
    }

    #[test]
    fn meta_trader_and_rewritten_sources_are_excluded_from_the_cache() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let mt = crate::store::chart_candle_cache::SeriesKey::new(
            DataSource::MetaTrader,
            "EURUSD",
            SessionMode::Regular,
            Timeframe::MINUTE_1,
        );
        let custom = crate::store::chart_candle_cache::SeriesKey::new(
            DataSource::Custom,
            "MYDATA",
            SessionMode::Regular,
            Timeframe::MINUTE_1,
        );
        let formula = crate::store::chart_candle_cache::SeriesKey::new(
            DataSource::Formula,
            "BTCUSDT/ETHUSDT",
            SessionMode::Regular,
            Timeframe::MINUTE_1,
        );
        let alpaca = crate::store::chart_candle_cache::SeriesKey::new(
            DataSource::Alpaca,
            "AAPL",
            SessionMode::Regular,
            Timeframe::MINUTE_1,
        );
        let cached = vec![candle(60_000, 1.0)];
        with_cache(temp.cache.clone(), || {
            let allowed = crate::store::chart_candle_cache::AllowedSeries::new(
                [
                    mt.asset_key(),
                    custom.asset_key(),
                    formula.asset_key(),
                    alpaca.asset_key(),
                ],
                [Timeframe::MINUTE_1.label().to_owned()],
            );
            crate::store::chart_candle_cache::apply_enabled_on(&temp.cache, true, allowed);
            crate::store::chart_candle_cache::wait_for_background();
            for (key, source, symbol) in [
                (&mt, DataSource::MetaTrader, "EURUSD"),
                (&custom, DataSource::Custom, "MYDATA"),
                (&formula, DataSource::Formula, "BTCUSDT/ETHUSDT"),
                (&alpaca, DataSource::Alpaca, "AAPL"),
            ] {
                temp.cache.storage().store_bars(key, &cached);
                let mut chart = Chart::blank(1, symbol, source);
                let network = vec![candle(60_000, 5.0)];
                chart.answer_next_fetch_with(network.clone());
                chart.fetch(Timeframe::MINUTE_1, &ctx);
                wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
                assert_eq!(chart.candles, network, "{source:?} read the network");
                assert_eq!(
                    temp.cache.storage().load(key, 5_000),
                    cached,
                    "{source:?} must not write the cache"
                );
            }
        });
    }

    #[test]
    fn a_restarted_series_reloads_the_full_history_before_replacing_the_cache() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let stale: Vec<Kline> = (0..5_000i64).map(|i| candle(i * 60_000, 1.0)).collect();
        let fresh_tail: Vec<Kline> = (100_000..100_500i64)
            .map(|i| candle(i * 60_000, 20_000.0 + i as f64))
            .collect();
        let full_fresh: Vec<Kline> = (95_500..100_500i64)
            .map(|i| candle(i * 60_000, 20_000.0 + i as f64))
            .collect();
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            temp.cache.storage().store_bars(&key, &stale);
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            assert_eq!(
                chart.test_submits.last(),
                Some(&(
                    "BTCUSDT".to_owned(),
                    market::history::SCRIPT_DEPTH as u32,
                    true
                )),
                "the stale cache is shown whole"
            );
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.candles, stale);
            assert!(chart.partial);
            assert!(
                chart.refresh_due(),
                "the cached history is refreshed at once"
            );

            chart.answer_next_fetch_with(fresh_tail.clone());
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            assert_eq!(
                chart.test_submits.last(),
                Some(&("BTCUSDT".to_owned(), CANDLE_LIMIT, false)),
                "the automatic refresh asks for the newest tail"
            );
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.candles, fresh_tail, "the gapped series restarted");
            assert!(
                chart.refresh_due(),
                "a restarted cached series reloads its full depth straight away"
            );
            let after_tail = temp.cache.storage().load(&key, 5_000);
            assert!(
                after_tail.is_empty(),
                "the old series is invalidated instead of mixing its 4500 old bars with the fresh 500"
            );
            assert!(
                temp.cache.storage().updated_at_ms(&key).is_none(),
                "the restarted series is gone from the cache until the full reload writes it"
            );

            chart.answer_next_fetch_with(full_fresh.clone());
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            assert_eq!(
                chart.test_submits.last(),
                Some(&(
                    "BTCUSDT".to_owned(),
                    market::history::SCRIPT_DEPTH as u32,
                    true
                )),
                "the restart asks for the full 5000-bar history"
            );
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(
                chart.candles, full_fresh,
                "the chart holds the full history"
            );
            crate::service::work_queue::wait_until("cache replaced after full reload", || {
                temp.cache.storage().load(&key, 5_000) == full_fresh
            });
            assert_eq!(
                temp.cache.storage().load(&key, 5_000),
                full_fresh,
                "the cache holds the full fresh history, not 500 or 1500 bars"
            );
            assert!(
                !chart.refresh_due(),
                "the full answer ends the reload with no extra request"
            );
            assert_eq!(
                chart.test_submits.len(),
                3,
                "cache hit, tail refresh and one full reload: no looping"
            );
        });
    }

    #[test]
    fn a_gap_refresh_whose_full_reload_fails_or_never_runs_leaves_no_mixed_cache() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let stale: Vec<Kline> = (0..5_000i64).map(|i| candle(i * 60_000, 1.0)).collect();
        let fresh_tail: Vec<Kline> = (100_000..100_500i64)
            .map(|i| candle(i * 60_000, 20_000.0 + i as f64))
            .collect();
        let full_after: Vec<Kline> = (95_500..100_500i64)
            .map(|i| candle(i * 60_000, 30_000.0 + i as f64))
            .collect();
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            temp.cache.storage().store_bars(&key, &stale);
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.candles, stale);

            chart.answer_next_fetch_with(fresh_tail.clone());
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.candles, fresh_tail, "the gapped series restarted");
            assert!(chart.full_reload, "the restart asks for a full reload");
            assert!(
                temp.cache.storage().load(&key, 5_000).is_empty(),
                "no 4500 stale + 500 fresh series is left behind"
            );
            assert!(temp.cache.storage().updated_at_ms(&key).is_none());

            // The full reload fails before replacing anything: the cache stays without the series,
            // not with a mix.
            chart.answer_next_fetch_with_error(ProviderError::refused(DataSource::Binance, "busy"));
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            assert_eq!(
                chart.test_submits.last(),
                Some(&(
                    "BTCUSDT".to_owned(),
                    market::history::SCRIPT_DEPTH as u32,
                    true
                )),
                "the failed attempt was the full-depth reload"
            );
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert!(chart.error.is_some());
            assert!(temp.cache.storage().load(&key, 5_000).is_empty());
            assert!(temp.cache.storage().updated_at_ms(&key).is_none());
        });

        // The app stops before any full reload completes; the next launch gets a cache miss and
        // fetches the full fresh series cleanly.
        with_cache(temp.cache.clone(), || {
            assert!(temp.cache.storage().load(&key, 5_000).is_empty());
            let mut chart = Chart::blank(2, "BTCUSDT", DataSource::Binance);
            chart.answer_next_fetch_with(full_after.clone());
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            assert_eq!(
                chart.test_submits.last(),
                Some(&(
                    "BTCUSDT".to_owned(),
                    market::history::SCRIPT_DEPTH as u32,
                    true
                )),
                "with no cached series the next launch fetches the full history"
            );
            wait_for_fetch(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.candles, full_after);
            assert_eq!(
                temp.cache.storage().load(&key, 5_000),
                full_after,
                "the next launch writes a full contiguous fresh series"
            );
        });
    }

    // MARK: Older candle cache in the request job

    fn minute_bars(first: i64, count: usize, close: f64) -> Vec<Kline> {
        (0..count as i64)
            .map(|index| candle((first + index) * 60_000, close))
            .collect()
    }

    fn wait_for_older(chart: &mut Chart, timeframe: Timeframe) {
        crate::service::work_queue::wait_until("chart older page completes", || {
            chart.receive_older(timeframe);
            chart.older_inbox.is_none()
        });
    }

    /// Replaces the older-page network fallback with `pages`, returning the `end` cursors asked.
    fn older_network(
        chart: &mut Chart,
        pages: impl IntoIterator<Item = Result<Vec<Kline>, ProviderError>>,
    ) -> Arc<Mutex<Vec<i64>>> {
        let queue = Arc::new(Mutex::new(VecDeque::from_iter(pages)));
        let ends = Arc::new(Mutex::new(Vec::new()));
        let hook_queue = queue.clone();
        let hook_ends = ends.clone();
        chart.test_older_fetch = Some(Arc::new(move |end, _timeframe| {
            hook_ends.lock().unwrap().push(end);
            hook_queue.lock().unwrap().pop_front().unwrap_or_else(|| {
                Err(ProviderError::refused(
                    DataSource::Binance,
                    "unexpected older request",
                ))
            })
        }));
        ends
    }

    struct OlderReadGate {
        state: Mutex<(bool, bool)>,
        cond: Condvar,
    }

    impl OlderReadGate {
        fn new() -> Arc<Self> {
            Arc::new(Self {
                state: Mutex::new((false, false)),
                cond: Condvar::new(),
            })
        }

        fn block_in_job(&self) {
            let mut state = self.state.lock().unwrap();
            state.0 = true;
            self.cond.notify_all();
            while !state.1 {
                state = self.cond.wait(state).unwrap();
            }
        }

        fn wait_entered(&self) {
            let mut state = self.state.lock().unwrap();
            while !state.0 {
                state = self.cond.wait(state).unwrap();
            }
        }

        fn release(&self) {
            let mut state = self.state.lock().unwrap();
            state.1 = true;
            self.cond.notify_all();
        }
    }

    #[derive(Clone, Copy, Debug)]
    enum OlderStaleAction {
        ResetHistory,
        CancelRequests,
        SwitchTimeframe,
        Hide,
    }

    fn stale_older_case(cached: bool, action: OlderStaleAction) {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        let end = 1_000 * step;
        let cached_page = minute_bars(0, 1_000, 2.0);
        let network_page = minute_bars(0, 1_000, 7.0);
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            if cached {
                temp.cache
                    .storage()
                    .store_older(&key, end, 1_000, &cached_page);
            }
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.candles = minute_bars(1_000, 10, 1.0);
            let ends = older_network(&mut chart, [Ok(network_page)]);
            let gate = OlderReadGate::new();
            let job_gate = gate.clone();
            chart.test_older_after_read = Some(Arc::new(move || job_gate.block_in_job()));
            chart.request_older(Timeframe::MINUTE_1, None, &ctx);
            assert!(chart.older_inbox.is_some());
            gate.wait_entered();
            // Keep the receiver so the test can observe the worker dropping its sender.
            let receiver = chart.older_inbox.take().expect("older request").receiver;
            match action {
                OlderStaleAction::ResetHistory => chart.reset_history(),
                OlderStaleAction::CancelRequests => chart.cancel_requests(),
                OlderStaleAction::SwitchTimeframe => chart.forget_candles(),
                OlderStaleAction::Hide => {
                    chart.hidden = true;
                    chart.cancel_requests();
                }
            }
            gate.release();
            let mut sent = None;
            crate::service::work_queue::wait_until(
                "stale older worker finished",
                || match receiver.try_recv() {
                    Ok(result) => {
                        sent = Some(result);
                        true
                    }
                    Err(mpsc::TryRecvError::Disconnected) => true,
                    Err(mpsc::TryRecvError::Empty) => false,
                },
            );
            assert!(
                sent.is_none(),
                "{action:?}, cached={cached}: a stale older result must not be sent"
            );
            assert_eq!(
                temp.cache.storage().load_older(&key, end, 1_000),
                cached.then(|| cached_page.clone()),
                "{action:?}, cached={cached}: the cache must not change"
            );
            let expected = if matches!(action, OlderStaleAction::SwitchTimeframe) {
                Vec::new()
            } else {
                minute_bars(1_000, 10, 1.0)
            };
            assert_eq!(
                chart.candles, expected,
                "{action:?}, cached={cached}: no stale prepend"
            );
            if cached {
                assert_eq!(chart.test_older_network_calls.load(Ordering::Relaxed), 0);
                assert!(ends.lock().unwrap().is_empty());
            } else {
                assert_eq!(chart.test_older_network_calls.load(Ordering::Relaxed), 1);
                assert_eq!(*ends.lock().unwrap(), vec![end]);
            }
        });
    }

    #[test]
    fn an_older_cache_hit_prepends_without_network_and_keeps_freshness() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        let end = 1_000 * step;
        let cached_older = minute_bars(0, 1_000, 2.0);
        let network = minute_bars(0, 1_000, 9.0);
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            temp.cache
                .storage()
                .store_older(&key, end, 1_000, &cached_older);
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.candles = minute_bars(1_000, 10, 1.0);
            chart.data_as_of_ms = Some(111);
            chart.provided_ms = Some(222);
            chart.partial = false;
            let ends = older_network(&mut chart, [Ok(network)]);
            chart.request_older(Timeframe::MINUTE_1, None, &ctx);
            assert!(chart.older_inbox.is_some());
            wait_for_older(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.candles.len(), 1_010);
            assert_eq!(chart.candles[0].open_time, 0);
            assert_eq!(chart.candles[0].close, 2.0, "the cached older page is used");
            assert_eq!(chart.candles[1_009].open_time, 1_009 * step);
            assert_eq!(chart.test_older_network_calls.load(Ordering::Relaxed), 0);
            assert!(ends.lock().unwrap().is_empty());
            assert!(chart.older_inbox.is_none());
            assert!(!chart.older.is_loading());
            assert!(!chart.older.is_exhausted());
            assert_eq!(chart.data_as_of_ms, Some(111));
            assert_eq!(chart.provided_ms, Some(222));
            assert!(!chart.partial);
            assert!(temp.cache.storage().load(&key, 5_000).is_empty());
        });
    }

    #[test]
    fn an_older_network_miss_stores_outside_the_newest_window_and_the_next_chart_hits() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        let end = 1_000 * step;
        let page = minute_bars(0, 1_000, 3.0);
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.candles = minute_bars(1_000, 10, 1.0);
            let ends = older_network(&mut chart, [Ok(page.clone())]);
            chart.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut chart, Timeframe::MINUTE_1);
            assert_eq!(chart.test_older_network_calls.load(Ordering::Relaxed), 1);
            assert_eq!(*ends.lock().unwrap(), vec![end]);
            assert_eq!(chart.candles.len(), 1_010);
            assert_eq!(chart.candles[0].close, 3.0);
            assert_eq!(
                temp.cache.storage().load_older(&key, end, 1_000),
                Some(page.clone())
            );
            assert!(
                temp.cache.storage().load(&key, 5_000).is_empty(),
                "an older page never enters the 5,000-bar window"
            );

            let mut next = Chart::blank(2, "BTCUSDT", DataSource::Binance);
            next.candles = minute_bars(1_000, 10, 1.0);
            let next_ends = older_network(
                &mut next,
                [Err(ProviderError::refused(DataSource::Binance, "busy"))],
            );
            next.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut next, Timeframe::MINUTE_1);
            assert_eq!(next.test_older_network_calls.load(Ordering::Relaxed), 0);
            assert!(next_ends.lock().unwrap().is_empty());
            let mut expected = page.clone();
            expected.extend(minute_bars(1_000, 10, 1.0));
            assert_eq!(next.candles, expected);
            assert!(temp.cache.storage().load(&key, 5_000).is_empty());
        });
    }

    #[test]
    fn an_older_page_hits_inside_a_merged_span_and_misses_beyond_coverage() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            let lower = minute_bars(0, 1_000, 2.0);
            let upper = minute_bars(1_000, 1_000, 3.0);
            temp.cache
                .storage()
                .store_older(&key, 2_000 * step, 1_000, &upper);
            temp.cache
                .storage()
                .store_older(&key, 1_000 * step, 1_000, &lower);

            // A shifted end inside the merged [0, 2000] span is a cache hit.
            let mut inside = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            inside.candles = minute_bars(1_200, 10, 1.0);
            let inside_ends = older_network(
                &mut inside,
                [Err(ProviderError::refused(DataSource::Binance, "busy"))],
            );
            inside.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut inside, Timeframe::MINUTE_1);
            assert_eq!(inside.test_older_network_calls.load(Ordering::Relaxed), 0);
            assert!(inside_ends.lock().unwrap().is_empty());
            assert_eq!(inside.candles.len(), 1_010);
            assert_eq!(inside.candles[0].open_time, 200 * step);
            assert_eq!(inside.candles[1_009].open_time, 1_209 * step);

            // An end past the stored span's end is a miss and fetches one network page.
            let mut beyond = Chart::blank(2, "BTCUSDT", DataSource::Binance);
            beyond.candles = minute_bars(2_100, 10, 1.0);
            let network_page = minute_bars(1_100, 1_000, 4.0);
            let beyond_ends = older_network(&mut beyond, [Ok(network_page.clone())]);
            beyond.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut beyond, Timeframe::MINUTE_1);
            assert_eq!(beyond.test_older_network_calls.load(Ordering::Relaxed), 1);
            assert_eq!(*beyond_ends.lock().unwrap(), vec![2_100 * step]);
            assert_eq!(beyond.candles.len(), 1_010);
            assert_eq!(beyond.candles[0].open_time, 1_100 * step);
            assert_eq!(
                temp.cache.storage().load_older(&key, 2_100 * step, 1_000),
                Some(network_page)
            );
        });
    }

    #[test]
    fn an_older_page_needs_a_span_from_zero_for_short_history_and_no_holes() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            let lower = minute_bars(0, 400, 2.0);
            let upper = minute_bars(800, 700, 3.0);
            // The short lower page proves [0, 400); the full upper page proves [800, 1500),
            // leaving a hole between them.
            temp.cache
                .storage()
                .store_older(&key, 400 * step, 1_000, &lower);
            temp.cache
                .storage()
                .store_older(&key, 1_500 * step, 700, &upper);

            // A short page proven from time 0 is a hit.
            let mut from_zero = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            from_zero.candles = minute_bars(300, 10, 1.0);
            let zero_ends = older_network(
                &mut from_zero,
                [Err(ProviderError::refused(DataSource::Binance, "busy"))],
            );
            from_zero.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut from_zero, Timeframe::MINUTE_1);
            assert_eq!(
                from_zero.test_older_network_calls.load(Ordering::Relaxed),
                0
            );
            assert!(zero_ends.lock().unwrap().is_empty());
            assert_eq!(from_zero.candles.len(), 310);
            assert_eq!(from_zero.candles[0].open_time, 0);

            // The same spans do not cover an end after a hole: the network is asked.
            let mut holey = Chart::blank(2, "BTCUSDT", DataSource::Binance);
            holey.candles = minute_bars(1_500, 10, 1.0);
            let network_page = minute_bars(500, 1_000, 5.0);
            let holey_ends = older_network(&mut holey, [Ok(network_page)]);
            holey.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut holey, Timeframe::MINUTE_1);
            assert_eq!(holey.test_older_network_calls.load(Ordering::Relaxed), 1);
            assert_eq!(*holey_ends.lock().unwrap(), vec![1_500 * step]);
            assert_eq!(holey.candles.len(), 1_010);
            assert_eq!(holey.candles[0].close, 5.0);
        });
    }

    #[test]
    fn an_empty_older_network_answer_is_remembered_as_the_start_of_history() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        let end = 1_000 * step;
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            let mut empty = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            empty.candles = minute_bars(1_000, 10, 1.0);
            let empty_ends = older_network(&mut empty, [Ok(Vec::new())]);
            empty.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut empty, Timeframe::MINUTE_1);
            assert_eq!(empty.test_older_network_calls.load(Ordering::Relaxed), 1);
            assert_eq!(*empty_ends.lock().unwrap(), vec![end]);
            assert_eq!(empty.candles.len(), 10);
            assert!(empty.older.is_exhausted());
            assert_eq!(
                temp.cache.storage().load_older(&key, end, 1_000),
                Some(Vec::new()),
                "the venue's empty answer proves the start of history"
            );
            assert!(temp.cache.storage().load(&key, 5_000).is_empty());

            // Another chart asking for the same page is answered from the cache as an exhausted
            // history, with no network request.
            let mut next = Chart::blank(2, "BTCUSDT", DataSource::Binance);
            next.candles = minute_bars(1_000, 10, 1.0);
            let next_ends = older_network(&mut next, [Ok(minute_bars(0, 1_000, 3.0))]);
            next.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut next, Timeframe::MINUTE_1);
            assert_eq!(next.test_older_network_calls.load(Ordering::Relaxed), 0);
            assert!(next_ends.lock().unwrap().is_empty());
            assert_eq!(next.candles.len(), 10);
            assert!(next.older.is_exhausted());
        });
    }

    #[test]
    fn a_fetch_cancelled_between_generation_check_and_cache_write_writes_nothing() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("CANCELFETCH");
        let bars = minute_bars(0, 10, 7.0);
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            let mut chart = Chart::blank(1, "CANCELFETCH", DataSource::Binance);
            chart.answer_next_fetch_with(bars.clone());
            // The hook blocks after the worker's first generation check and before it takes the
            // commit gate: cancellation from the UI thread then races the cache write.
            let gate = OlderReadGate::new();
            let job_gate = gate.clone();
            chart.test_fetch_after_answer = Some(Arc::new(move || job_gate.block_in_job()));
            chart.fetch(Timeframe::MINUTE_1, &ctx);
            let receiver = chart.inbox.take().expect("fetch receiver");
            gate.wait_entered();
            chart.cancel_requests();
            gate.release();
            crate::service::work_queue::wait_until("cancelled fetch worker finished", || {
                match receiver.try_recv() {
                    Err(mpsc::TryRecvError::Disconnected) => true,
                    Ok(_) => panic!("a cancelled fetch must not be sent"),
                    Err(mpsc::TryRecvError::Empty) => false,
                }
            });
            crate::store::chart_candle_cache::wait_for_background();
            assert!(
                temp.cache.storage().load(&key, 5_000).is_empty(),
                "a cancelled fetch must not write the cache"
            );
            assert!(chart.candles.is_empty(), "a cancelled fetch is not drawn");
        });
    }

    #[test]
    fn a_short_older_page_at_real_timestamps_covers_only_oldest_to_end() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        let end = 5_000 * step;
        let short_page = minute_bars(4_500, 100, 3.0);
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            let mut first = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            first.candles = minute_bars(5_000, 10, 1.0);
            let ends = older_network(&mut first, [Ok(short_page.clone())]);
            first.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut first, Timeframe::MINUTE_1);
            assert_eq!(*ends.lock().unwrap(), vec![end]);
            assert_eq!(first.candles.len(), 110);
            assert_eq!(first.candles[0].open_time, 4_500 * step);
            // The page proves only [oldest, end), so it answers a page of its own size but not
            // a full provider page without proof of where history starts.
            assert_eq!(
                temp.cache.storage().load_older(&key, end, 100),
                Some(short_page.clone())
            );
            assert!(temp.cache.storage().load_older(&key, end, 1_000).is_none());

            // An empty answer below the page proves the start of history; after it the short
            // real-timestamp page is served from the cache as a full request.
            temp.cache
                .storage()
                .store_older(&key, 4_500 * step, 1_000, &[]);
            assert_eq!(
                temp.cache.storage().load_older(&key, end, 1_000),
                Some(short_page.clone())
            );
            let mut second = Chart::blank(2, "BTCUSDT", DataSource::Binance);
            second.candles = minute_bars(5_000, 10, 1.0);
            let second_ends = older_network(
                &mut second,
                [Err(ProviderError::refused(DataSource::Binance, "busy"))],
            );
            second.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut second, Timeframe::MINUTE_1);
            assert_eq!(second.test_older_network_calls.load(Ordering::Relaxed), 0);
            assert!(second_ends.lock().unwrap().is_empty());
            assert_eq!(second.candles.len(), 110);
            assert_eq!(second.candles[0].open_time, 4_500 * step);
            assert_eq!(second.candles[0].close, 3.0);
        });
    }

    #[test]
    fn a_rolling_sources_short_and_empty_pages_never_prove_the_start_of_history() {
        use crate::store::chart_candle_cache::{SeriesKey, TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let step = Timeframe::MINUTE_1.nominal_ms();
        let key = SeriesKey::new(
            DataSource::Robinhood,
            "AAPL",
            SessionMode::Regular,
            Timeframe::MINUTE_1,
        );
        let end = 5_000 * step;
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            // A short non-empty page proves only [oldest, end), even for a rolling history.
            let short_page = minute_bars(4_500, 100, 3.0);
            let mut short = Chart::blank(1, "AAPL", DataSource::Robinhood);
            short.candles = minute_bars(5_000, 10, 1.0);
            let ends = older_network(&mut short, [Ok(short_page.clone())]);
            short.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut short, Timeframe::MINUTE_1);
            assert_eq!(*ends.lock().unwrap(), vec![end]);
            assert_eq!(
                temp.cache.storage().load_older(&key, end, 100),
                Some(short_page)
            );
            assert!(temp.cache.storage().load_older(&key, end, 1_000).is_none());

            // An empty page of a rolling history is the edge of what the venue keeps, not the
            // start of the market: it is not cached as a start-of-history hit.
            let mut empty = Chart::blank(2, "AAPL", DataSource::Robinhood);
            empty.candles = minute_bars(5_000, 10, 1.0);
            let empty_ends = older_network(&mut empty, [Ok(Vec::new())]);
            empty.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut empty, Timeframe::MINUTE_1);
            assert_eq!(empty.test_older_network_calls.load(Ordering::Relaxed), 1);
            assert_eq!(*empty_ends.lock().unwrap(), vec![end]);
            assert!(empty.older.is_exhausted());
            assert!(temp.cache.storage().load_older(&key, end, 1_000).is_none());
        });
    }

    #[test]
    fn a_stale_generation_drops_an_older_cache_hit() {
        for action in [
            OlderStaleAction::ResetHistory,
            OlderStaleAction::CancelRequests,
            OlderStaleAction::SwitchTimeframe,
            OlderStaleAction::Hide,
        ] {
            stale_older_case(true, action);
        }
    }

    #[test]
    fn a_stale_generation_drops_an_older_network_result_without_storing() {
        for action in [
            OlderStaleAction::ResetHistory,
            OlderStaleAction::CancelRequests,
            OlderStaleAction::SwitchTimeframe,
            OlderStaleAction::Hide,
        ] {
            stale_older_case(false, action);
        }
    }

    #[test]
    fn partial_and_full_reload_block_older_cache_requests() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        let end = 1_000 * step;
        let cached = minute_bars(0, 1_000, 2.0);
        let network = minute_bars(0, 1_000, 9.0);
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            temp.cache.storage().store_older(&key, end, 1_000, &cached);
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.candles = minute_bars(1_000, 10, 1.0);
            let ends = older_network(&mut chart, [Ok(network.clone())]);
            for (partial, full_reload) in [(true, false), (false, true)] {
                chart.partial = partial;
                chart.full_reload = full_reload;
                chart.request_older(Timeframe::MINUTE_1, None, &ctx);
                assert!(chart.older_inbox.is_none());
                assert_eq!(chart.test_older_network_calls.load(Ordering::Relaxed), 0);
                assert!(ends.lock().unwrap().is_empty());
                assert!(chart.older.untouched());
                assert_eq!(chart.candles.len(), 10);
                assert_eq!(
                    temp.cache.storage().load_older(&key, end, 1_000),
                    Some(cached.clone())
                );
            }
        });
    }

    #[test]
    fn disabled_and_ineligible_older_pairs_do_not_read_or_write_the_cache() {
        use crate::store::chart_candle_cache::{
            AllowedSeries, SeriesKey, TempCache, apply_enabled_on, wait_for_background, with_cache,
        };
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let step = Timeframe::MINUTE_1.nominal_ms();
        let end = 1_000 * step;
        let btc = cache_key("BTCUSDT");
        let eth = cache_key("ETHUSDT");
        let cached = minute_bars(0, 10, 2.0);
        let network = minute_bars(0, 10, 9.0);
        with_cache(temp.cache.clone(), || {
            // Off: even a preseeded older page is neither read nor written.
            let allowed = AllowedSeries::new(
                [btc.asset_key(), eth.asset_key()],
                [Timeframe::MINUTE_1.label().to_owned()],
            );
            apply_enabled_on(&temp.cache, false, allowed);
            wait_for_background();
            temp.cache.storage().store_older(&btc, end, 1_000, &cached);
            let mut off = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            off.candles = minute_bars(1_000, 10, 1.0);
            let _ = older_network(&mut off, [Ok(network.clone())]);
            off.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut off, Timeframe::MINUTE_1);
            assert_eq!(off.test_older_network_calls.load(Ordering::Relaxed), 1);
            assert_eq!(off.candles[0].close, 9.0, "the cached page was not read");
            assert_eq!(
                temp.cache.storage().load_older(&btc, end, 1_000),
                Some(cached.clone()),
                "the network page was not written while the cache is off"
            );

            // On but not a favorite: same.
            let allowed_eth =
                AllowedSeries::new([eth.asset_key()], [Timeframe::MINUTE_1.label().to_owned()]);
            apply_enabled_on(&temp.cache, true, allowed_eth);
            wait_for_background();
            temp.cache.storage().store_older(&btc, end, 1_000, &cached);
            let mut non_favorite = Chart::blank(2, "BTCUSDT", DataSource::Binance);
            non_favorite.candles = minute_bars(1_000, 10, 1.0);
            let _ = older_network(&mut non_favorite, [Ok(network.clone())]);
            non_favorite.request_older(Timeframe::MINUTE_1, None, &ctx);
            wait_for_older(&mut non_favorite, Timeframe::MINUTE_1);
            assert_eq!(
                non_favorite
                    .test_older_network_calls
                    .load(Ordering::Relaxed),
                1
            );
            assert_eq!(non_favorite.candles[0].close, 9.0);
            assert_eq!(
                temp.cache.storage().load_older(&btc, end, 1_000),
                Some(cached.clone())
            );

            // Formula, Custom, MetaTrader and a rewritten formula are never eligible.
            let excluded = [
                (DataSource::Formula, "BTCUSDT/ETHUSDT"),
                (DataSource::Formula, "BTCUSDT/CUSTOM:VX_CPI"),
                (DataSource::Custom, "MYDATA"),
                (DataSource::MetaTrader, "EURUSD"),
            ];
            let allowed_excluded = AllowedSeries::new(
                excluded.iter().map(|(source, symbol)| {
                    SeriesKey::new(*source, symbol, SessionMode::Regular, Timeframe::MINUTE_1)
                        .asset_key()
                }),
                [Timeframe::MINUTE_1.label().to_owned()],
            );
            apply_enabled_on(&temp.cache, true, allowed_excluded);
            wait_for_background();
            for (index, (source, symbol)) in excluded.iter().enumerate() {
                let key =
                    SeriesKey::new(*source, symbol, SessionMode::Regular, Timeframe::MINUTE_1);
                let max_page = market::history::page(*source);
                temp.cache
                    .storage()
                    .store_older(&key, end, max_page, &cached);
                let mut chart = Chart::blank(10 + index as u64, *symbol, *source);
                chart.candles = minute_bars(1_000, 10, 1.0);
                chart.chart.set_near_oldest_for_test(true);
                let _ = older_network(&mut chart, [Ok(network.clone())]);
                chart.request_older(Timeframe::MINUTE_1, None, &ctx);
                if chart.older_inbox.is_some() {
                    wait_for_older(&mut chart, Timeframe::MINUTE_1);
                }
                assert_ne!(
                    chart.candles[0].close, 2.0,
                    "{source:?} {symbol} must not read an older cached page"
                );
                assert_eq!(
                    temp.cache.storage().load_older(&key, end, max_page),
                    Some(cached.clone()),
                    "{source:?} {symbol} must not write the older cache"
                );
            }
        });
    }

    #[test]
    fn cached_older_pages_feed_the_script_batch_and_apply_once() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = cache_key("BTCUSDT");
        let step = Timeframe::MINUTE_1.nominal_ms();
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            let mut end = 5_000 * step;
            for page_index in 0..5_i64 {
                let first = 5_000 - (page_index + 1) * 1_000;
                let bars = minute_bars(first, 1_000, 2.0);
                temp.cache.storage().store_older(&key, end, 1_000, &bars);
                end = first * step;
            }
            let mut chart = Chart::blank(1, "BTCUSDT", DataSource::Binance);
            chart.candles = minute_bars(5_000, 500, 1.0);
            chart.chart.add_pine_instance(None, "S", "indicator(\"S\")");
            let ends = older_network(
                &mut chart,
                [Err(ProviderError::refused(DataSource::Binance, "busy"))],
            );
            for request in 1..=5 {
                chart.request_older(Timeframe::MINUTE_1, None, &ctx);
                assert!(chart.older_inbox.is_some(), "request {request} started");
                wait_for_older(&mut chart, Timeframe::MINUTE_1);
                if request < 5 {
                    assert_eq!(chart.candles.len(), 500, "pages stay buffered");
                    assert!(chart.older_batch.is_some());
                    assert_eq!(
                        chart.older_batch.as_ref().map(|batch| batch.pages),
                        Some(request)
                    );
                    assert!(request <= OLDER_BATCH_PAGES);
                }
            }
            assert!(chart.older_batch.is_none(), "the batch applied once");
            assert_eq!(chart.candles.len(), 5_500);
            assert_eq!(chart.candles[0].open_time, 0);
            assert_eq!(chart.test_older_network_calls.load(Ordering::Relaxed), 0);
            assert!(ends.lock().unwrap().is_empty());
            assert!(temp.cache.storage().load(&key, 5_000).is_empty());
        });
    }

    // MARK: Scripts wait for the history window

    /// Draws one headless frame of `chart`'s card on `ctx`, as the workspace grid does.
    fn draw_card(chart: &mut Chart, ctx: &egui::Context, timeframe: Timeframe) {
        chart.chart.set_timeframe(timeframe);
        let Chart {
            chart: card,
            symbol,
            candles,
            error,
            scale_mode,
            source,
            indicators,
            ..
        } = chart;
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(760.0, 520.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            let mut drawing =
                crate::ui::DrawingFrame::new(&[], crate::model::Tool::Cursor, None, 1)
                    .with_view(timeframe, false);
            let mut replay = crate::ui::ReplayChartFrame {
                selecting: false,
                active: false,
                picked_ms: None,
                picked_range: None,
            };
            let _ = card.body(
                ui,
                symbol,
                candles,
                None,
                error.as_ref(),
                *scale_mode,
                *source,
                indicators,
                None,
                1,
                &mut drawing,
                &mut replay,
            );
        });
        output.textures_delta.clear();
    }

    /// Draws one headless frame of the whole workspace grid, as the tab does after its market
    /// update and its toolbar actions (unhide, preset, script visibility) in the same frame.
    fn draw_grid(workspace: &mut crate::workspace::ChartWorkspace, ctx: &egui::Context) {
        let mut paper = crate::host::paper::PaperHost::load(workspace.store.clone());
        let input = egui::RawInput {
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::Vec2::new(1200.0, 800.0),
            )),
            ..Default::default()
        };
        let mut output = ctx.run_ui(input, |ui| {
            egui::CentralPanel::default()
                .frame(egui::Frame::new())
                .show(ui, |ui| {
                    let window = ui.max_rect();
                    workspace.render_grid(ui, &mut paper, window);
                });
        });
        output.textures_delta.clear();
    }

    fn wait_for_script(chart: &mut Chart, ctx: &egui::Context, timeframe: Timeframe, id: u64) {
        crate::service::work_queue::wait_until("script did not finish", || {
            draw_card(chart, ctx, timeframe);
            chart.chart.pine_status(id).is_some()
        });
    }

    fn deliver_fetched(
        chart: &mut Chart,
        timeframe: Timeframe,
        candles: Vec<Kline>,
        opening: Option<Opening>,
        limit: u32,
    ) {
        let (sender, receiver) = mpsc::channel();
        sender
            .send(Ok(Fetched {
                candles,
                bars: Vec::new(),
                series: Vec::new(),
                limit,
                opening,
                borrowed: false,
                provided_ms: crate::clock::now_ms(),
            }))
            .expect("send");
        chart.inbox = Some(receiver);
        chart.loading = true;
        chart.receive_fetch(timeframe);
    }

    fn queue_older_page(
        chart: &mut Chart,
        timeframe: Timeframe,
        page: Result<Vec<Kline>, ProviderError>,
        batching: bool,
    ) {
        let (sender, receiver) = mpsc::channel();
        sender.send(page).expect("send");
        chart.older_inbox = Some(OlderRequest {
            receiver,
            source: chart.source,
            symbol: chart.symbol.clone(),
            session: chart.shown_session,
            timeframe,
            generation: chart.older_generation.load(Ordering::Acquire),
            batching,
            feed: 0,
        });
    }

    fn hourly_bars(start: i64, count: usize, close: f64) -> Vec<Kline> {
        (0..count as i64)
            .map(|index| candle((start + index) * Timeframe::HOUR_1.nominal_ms(), close))
            .collect()
    }

    #[test]
    fn scripts_wait_for_history_only_while_a_backfill_can_still_arrive() {
        let tf = Timeframe::HOUR_1;
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.candles = hourly_bars(0, 2_000, 1.0);
        assert!(
            !chart.scripts_wait_for_history(tf),
            "a chart with no visible script never waits"
        );
        let id =
            chart
                .chart
                .add_pine_instance(None, "S", "//@version=6\nindicator(\"S\")\nplot(close)");
        assert!(
            chart.scripts_wait_for_history(tf),
            "a short chart with an untouched backfill waits for it"
        );
        chart.older.started();
        assert!(
            chart.scripts_wait_for_history(tf),
            "an older page in flight counts as waiting"
        );
        let now = Instant::now();
        chart.set_test_now(Some(now));
        chart.older.failed(now);
        assert!(
            !chart.scripts_wait_for_history(tf),
            "a failed backfill starts the scripts on the bars it has"
        );
        chart.refresh_scripts_waiting(tf);
        let retry = now + market::history::RETRY_AFTER + Duration::from_secs(1);
        chart.set_test_now(Some(retry));
        chart.older.started();
        assert!(
            !chart.scripts_wait_for_history(tf),
            "a retry after a fallback does not hold the running scripts again"
        );
        chart.set_test_now(None);
        chart.reset_history();
        assert!(
            chart.scripts_wait_for_history(tf),
            "a fresh series waits for its history again"
        );
        chart.older.started();
        chart.older.arrived(0);
        assert!(
            !chart.scripts_wait_for_history(tf),
            "exhausted history starts the scripts on what it has"
        );
        chart.reset_history();
        chart.older.started();
        chart.older.arrived(1_000);
        assert!(
            !chart.scripts_wait_for_history(tf),
            "loaded history with no request under way does not wait"
        );
        chart.older_batch = Some(OlderBatch::default());
        assert!(
            chart.scripts_wait_for_history(tf),
            "a buffered batch counts as a backfill under way"
        );
        chart.reset_history();

        chart.candles = hourly_bars(0, market::history::SCRIPT_DEPTH, 1.0);
        assert!(
            !chart.scripts_wait_for_history(tf),
            "the full script window is ready"
        );
        chart.candles = hourly_bars(0, 2_000, 1.0);
        chart.partial = true;
        assert!(
            !chart.scripts_wait_for_history(tf),
            "cached or short first-look bars are ready at once"
        );
        chart.data_timeframe = Some(tf);
        assert!(
            chart.scripts_wait_for_history(tf),
            "a newest-first terminal look waits for the rest of its window"
        );
        chart.error = Some(ProviderError::refused(DataSource::Vci, "busy"));
        assert!(!chart.scripts_wait_for_history(tf));
        chart.error = None;
        chart.data_timeframe = None;
        chart.partial = false;
        chart.full_reload = true;
        assert!(
            chart.scripts_wait_for_history(tf),
            "a restarted cached series waits for its full reload"
        );
        chart.error = Some(ProviderError::refused(DataSource::Vci, "busy"));
        assert!(
            !chart.scripts_wait_for_history(tf),
            "a failed full reload starts the scripts on the fresh tail"
        );
        chart.error = None;
        chart.full_reload = false;

        chart.source = DataSource::DexScreener;
        chart.symbol = "pair".into();
        assert!(
            !chart.scripts_wait_for_history(Timeframe::DAY_1),
            "a source that does not page back starts on what it has"
        );
        chart.source = DataSource::Vci;
        chart.symbol = "FPT".into();
        chart.chart.set_pine_visible(id, false);
        assert!(
            !chart.scripts_wait_for_history(tf),
            "hidden scripts never hold the history wait"
        );
        chart.chart.set_pine_visible(id, true);
        chart.hidden = true;
        assert!(
            !chart.scripts_wait_for_history(tf),
            "a hidden chart asks for nothing"
        );
        chart.hidden = false;
    }

    #[test]
    fn a_cold_script_waits_for_the_older_backfill_and_runs_once_on_the_full_window() {
        let tf = Timeframe::HOUR_1;
        let ctx = egui::Context::default();
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(
            None,
            "Pane",
            "//@version=6\nindicator(\"Pane\")\nplot(close)",
        );
        chart.go_offline();
        deliver_fetched(
            &mut chart,
            tf,
            hourly_bars(10_000, 2_000, 1.0),
            None,
            market::history::INITIAL_CANDLES,
        );
        let mut workspace = empty_workspace(1);
        workspace.shared_timeframe = tf;
        workspace.charts.push(chart);

        workspace.update_market_data(&ctx);
        assert_eq!(workspace.charts[0].candles.len(), 2_000);
        assert!(
            workspace.charts[0].chart.scripts_waiting(),
            "the script waits for the older backfill"
        );
        {
            let chart = &mut workspace.charts[0];
            assert_eq!(chart.chart.pine_generation_for_tests(id), None);
            assert_eq!(chart.chart.pine_worker_counts_for_tests(id), None);
            draw_card(chart, &ctx, tf);
            assert!(
                chart.chart.pine_status(id).is_none(),
                "no script ran on the incomplete 2000 bars"
            );
            assert_eq!(
                chart.chart.pane_count(),
                0,
                "no pane before the script runs"
            );
        }

        let mut oldest = workspace.charts[0].candles[0].open_time;
        let step = tf.nominal_ms();
        for page in 1..=3i64 {
            let bars: Vec<Kline> = (0..1_000i64)
                .map(|index| candle(oldest - (1_000 - index) * step, 0.5 + index as f64 * 0.001))
                .collect();
            oldest -= 1_000 * step;
            queue_older_page(&mut workspace.charts[0], tf, Ok(bars), true);
            workspace.update_market_data(&ctx);
            if page < 3 {
                assert_eq!(
                    workspace.charts[0].candles.len(),
                    2_000,
                    "page {page} waits in the batch"
                );
                assert!(
                    workspace.charts[0].chart.scripts_waiting(),
                    "still waiting after {page} older pages"
                );
                let chart = &mut workspace.charts[0];
                draw_card(chart, &ctx, tf);
                assert!(chart.chart.pine_status(id).is_none());
            }
        }
        assert_eq!(
            workspace.charts[0].candles.len(),
            5_000,
            "the backfill reaches the script window"
        );
        assert!(!workspace.charts[0].chart.scripts_waiting());
        let chart = &mut workspace.charts[0];
        wait_for_script(chart, &ctx, tf, id);
        assert_eq!(
            chart.chart.pine_generation_for_tests(id),
            Some(1),
            "one request for the full window"
        );
        assert_eq!(
            chart.chart.pine_worker_counts_for_tests(id),
            Some((1, 1)),
            "one full calculation over 5000 bars, none over 2000"
        );
        assert_eq!(
            chart
                .chart
                .pine_status(id)
                .map(|status| status.output.bar_count),
            Some(5_000)
        );
        assert_eq!(chart.chart.pane_count(), 1, "the pane appears once ready");
    }

    #[test]
    fn unhiding_a_chart_with_a_preset_does_not_run_scripts_on_an_incomplete_history() {
        let tf = Timeframe::HOUR_1;
        let ctx = egui::Context::default();
        let mut target = Chart::blank(1, "FPT", DataSource::Vci);
        target.chart.set_timeframe(tf);
        let id = target.chart.add_pine_instance(
            None,
            "Pane",
            "//@version=6\nindicator(\"Pane\")\nplot(close)",
        );
        target.go_offline();
        deliver_fetched(
            &mut target,
            tf,
            hourly_bars(10_000, 2_000, 1.0),
            None,
            market::history::INITIAL_CANDLES,
        );
        let mut other = Chart::blank(2, "FPT2", DataSource::Vci);
        other.chart.set_timeframe(tf);
        other.go_offline();
        deliver_fetched(
            &mut other,
            tf,
            hourly_bars(10_000, 500, 2.0),
            None,
            market::history::INITIAL_CANDLES,
        );
        other.older.satisfied();
        let mut workspace = empty_workspace(1);
        workspace.shared_timeframe = tf;
        workspace.charts.push(target);
        workspace.charts.push(other);
        workspace.place_in_grid(1);
        workspace.place_in_grid(2);
        workspace.update_market_data(&ctx);
        assert!(workspace.charts[0].chart.scripts_waiting());

        workspace.hide_chart(1);
        assert!(workspace.charts[0].hidden);
        assert!(
            workspace.charts[0].chart.scripts_waiting(),
            "hiding does not forget that the chart waits for its history"
        );
        // The preset brings the hidden chart back in the same frame the grid is drawn.
        workspace.apply_preset(degenview_chart_core::grid::PRESETS[1], &ctx);
        assert!(!workspace.charts[0].hidden);
        assert!(workspace.charts[0].chart.scripts_waiting());
        for _ in 0..2 {
            draw_grid(&mut workspace, &ctx);
            let chart = &workspace.charts[0];
            assert_eq!(chart.chart.pine_generation_for_tests(id), None);
            assert_eq!(chart.chart.pine_worker_counts_for_tests(id), None);
            assert!(
                chart.chart.pine_status(id).is_none(),
                "no output on the incomplete 2000 bars"
            );
            assert_eq!(chart.chart.pane_count(), 0);
        }

        workspace.update_market_data(&ctx);
        let mut oldest = workspace.charts[0].candles[0].open_time;
        let step = tf.nominal_ms();
        for page in 1..=3i64 {
            let bars: Vec<Kline> = (0..1_000i64)
                .map(|index| candle(oldest - (1_000 - index) * step, 0.5 + index as f64 * 0.001))
                .collect();
            oldest -= 1_000 * step;
            queue_older_page(&mut workspace.charts[0], tf, Ok(bars), true);
            workspace.update_market_data(&ctx);
            if page < 3 {
                assert_eq!(workspace.charts[0].candles.len(), 2_000);
                assert!(workspace.charts[0].chart.scripts_waiting());
                draw_grid(&mut workspace, &ctx);
                let chart = &workspace.charts[0];
                assert!(chart.chart.pine_status(id).is_none());
                assert_eq!(chart.chart.pane_count(), 0);
            }
        }
        assert_eq!(workspace.charts[0].candles.len(), 5_000);
        assert!(!workspace.charts[0].chart.scripts_waiting());
        let chart = &mut workspace.charts[0];
        crate::service::work_queue::wait_until("the script runs once on 5000 bars", || {
            draw_card(chart, &ctx, tf);
            chart.chart.pine_status(id).is_some()
        });
        assert_eq!(
            chart.chart.pine_generation_for_tests(id),
            Some(1),
            "one request on the full window"
        );
        assert_eq!(
            chart.chart.pine_worker_counts_for_tests(id),
            Some((1, 1)),
            "one calculation on 5000 bars, none on 2000"
        );
        assert_eq!(
            chart
                .chart
                .pine_status(id)
                .map(|status| status.output.bar_count),
            Some(5_000)
        );
        assert_eq!(chart.chart.pane_count(), 1);
    }

    #[test]
    fn revealing_a_script_in_the_same_frame_waits_for_history_before_the_grid_draws() {
        let tf = Timeframe::HOUR_1;
        let ctx = egui::Context::default();
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(
            None,
            "Pane",
            "//@version=6\nindicator(\"Pane\")\nplot(close)",
        );
        chart.chart.set_pine_visible(id, false);
        chart.go_offline();
        deliver_fetched(
            &mut chart,
            tf,
            hourly_bars(10_000, 2_000, 1.0),
            None,
            market::history::INITIAL_CANDLES,
        );
        let mut workspace = empty_workspace(1);
        workspace.shared_timeframe = tf;
        workspace.charts.push(chart);
        workspace.place_in_grid(1);
        workspace.update_market_data(&ctx);
        assert!(!workspace.charts[0].chart.scripts_waiting());

        // The visibility change happens after the update, before the grid draws this frame.
        workspace.charts[0].chart.set_pine_visible(id, true);
        draw_grid(&mut workspace, &ctx);
        let chart = &workspace.charts[0];
        assert!(
            chart.chart.scripts_waiting(),
            "the grid updates the wait before pine_outputs"
        );
        assert_eq!(chart.chart.pine_generation_for_tests(id), None);
        assert_eq!(chart.chart.pine_worker_counts_for_tests(id), None);
        assert!(chart.chart.pine_status(id).is_none());
        assert_eq!(chart.chart.pane_count(), 0);
    }

    #[test]
    fn a_failed_older_backfill_still_starts_the_scripts_on_the_bars_it_has() {
        let tf = Timeframe::HOUR_1;
        let ctx = egui::Context::default();
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(
            None,
            "Plain",
            "//@version=6\nindicator(\"Plain\", overlay = true)\nplot(close)",
        );
        chart.go_offline();
        deliver_fetched(
            &mut chart,
            tf,
            hourly_bars(10_000, 2_000, 1.0),
            None,
            market::history::INITIAL_CANDLES,
        );
        let mut workspace = empty_workspace(1);
        workspace.shared_timeframe = tf;
        workspace.charts.push(chart);

        workspace.update_market_data(&ctx);
        assert!(workspace.charts[0].chart.scripts_waiting());
        let step = tf.nominal_ms();
        let oldest = workspace.charts[0].candles[0].open_time;
        let bars: Vec<Kline> = (0..1_000i64)
            .map(|index| candle(oldest - (1_000 - index) * step, 0.5))
            .collect();
        queue_older_page(&mut workspace.charts[0], tf, Ok(bars), true);
        workspace.update_market_data(&ctx);
        assert_eq!(workspace.charts[0].candles.len(), 2_000);
        assert!(workspace.charts[0].chart.scripts_waiting());

        queue_older_page(
            &mut workspace.charts[0],
            tf,
            Err(ProviderError::refused(DataSource::Vci, "offline")),
            true,
        );
        workspace.update_market_data(&ctx);
        assert_eq!(
            workspace.charts[0].candles.len(),
            3_000,
            "the buffered page was applied before the failure"
        );
        assert!(
            !workspace.charts[0].chart.scripts_waiting(),
            "a failed backfill does not leave the scripts waiting forever"
        );
        let chart = &mut workspace.charts[0];
        wait_for_script(chart, &ctx, tf, id);
        assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
        assert_eq!(
            chart
                .chart
                .pine_status(id)
                .map(|status| status.output.bar_count),
            Some(3_000),
            "the script runs once on the bars available after the error"
        );
    }

    #[test]
    fn an_older_retry_keeps_the_fallback_output_and_recomputes_only_on_new_bars() {
        let tf = Timeframe::HOUR_1;
        let ctx = egui::Context::default();
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(
            None,
            "Pane",
            "//@version=6\nindicator(\"Pane\")\nplot(close)",
        );
        chart.go_offline();
        deliver_fetched(
            &mut chart,
            tf,
            hourly_bars(10_000, 2_000, 1.0),
            None,
            market::history::INITIAL_CANDLES,
        );
        let mut workspace = empty_workspace(1);
        workspace.shared_timeframe = tf;
        workspace.charts.push(chart);
        workspace.update_market_data(&ctx);
        assert!(workspace.charts[0].chart.scripts_waiting());

        let step = tf.nominal_ms();
        let oldest = workspace.charts[0].candles[0].open_time;
        let buffered: Vec<Kline> = (0..1_000i64)
            .map(|index| candle(oldest - (1_000 - index) * step, 0.5))
            .collect();
        queue_older_page(&mut workspace.charts[0], tf, Ok(buffered), true);
        workspace.update_market_data(&ctx);
        queue_older_page(
            &mut workspace.charts[0],
            tf,
            Err(ProviderError::refused(DataSource::Vci, "offline")),
            true,
        );
        workspace.update_market_data(&ctx);
        assert_eq!(workspace.charts[0].candles.len(), 3_000);
        assert!(!workspace.charts[0].chart.scripts_waiting());
        {
            let chart = &mut workspace.charts[0];
            wait_for_script(chart, &ctx, tf, id);
            assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
            assert_eq!(
                chart
                    .chart
                    .pine_status(id)
                    .map(|status| status.output.bar_count),
                Some(3_000),
                "the fallback output runs on the bars available after the failure"
            );
            assert_eq!(chart.chart.pane_count(), 1);
        }

        // The retry is due: its request starts, but the fallback output stays up and is neither
        // stopped nor rebuilt while the page is in flight.
        workspace.charts[0].set_test_now(Some(
            Instant::now() + market::history::RETRY_AFTER + Duration::from_secs(1),
        ));
        workspace.update_market_data(&ctx);
        assert!(workspace.charts[0].older.is_loading());
        assert!(workspace.charts[0].older_batch.is_some());
        assert!(!workspace.charts[0].chart.scripts_waiting());
        {
            let chart = &mut workspace.charts[0];
            draw_card(chart, &ctx, tf);
            draw_card(chart, &ctx, tf);
            assert_eq!(chart.chart.pine_generation_for_tests(id), Some(1));
            assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
            assert_eq!(
                chart
                    .chart
                    .pine_status(id)
                    .map(|status| status.output.bar_count),
                Some(3_000),
                "the fallback output is visible during the retry"
            );
            assert_eq!(chart.chart.pane_count(), 1);
        }

        // The retry fails again: no stop, no new calculation on the same bars.
        queue_older_page(
            &mut workspace.charts[0],
            tf,
            Err(ProviderError::refused(DataSource::Vci, "offline")),
            true,
        );
        workspace.update_market_data(&ctx);
        assert_eq!(workspace.charts[0].candles.len(), 3_000);
        assert!(!workspace.charts[0].chart.scripts_waiting());
        {
            let chart = &mut workspace.charts[0];
            draw_card(chart, &ctx, tf);
            draw_card(chart, &ctx, tf);
            assert_eq!(chart.chart.pine_generation_for_tests(id), Some(1));
            assert_eq!(
                chart.chart.pine_worker_counts_for_tests(id),
                Some((1, 1)),
                "a repeated failure does not trigger another rebuild"
            );
            assert_eq!(
                chart
                    .chart
                    .pine_status(id)
                    .map(|status| status.output.bar_count),
                Some(3_000)
            );
            assert_eq!(chart.chart.pane_count(), 1);
        }

        // The next retry succeeds with older history: one replay on the new 5000-bar series.
        workspace.charts[0].set_test_now(Some(
            Instant::now() + market::history::RETRY_AFTER + Duration::from_secs(1),
        ));
        workspace.update_market_data(&ctx);
        assert!(workspace.charts[0].older.is_loading());
        let oldest = workspace.charts[0].candles[0].open_time;
        let page_one: Vec<Kline> = (0..1_000i64)
            .map(|index| candle(oldest - (1_000 - index) * step, 0.4))
            .collect();
        queue_older_page(&mut workspace.charts[0], tf, Ok(page_one), true);
        workspace.update_market_data(&ctx);
        assert_eq!(
            workspace.charts[0].candles.len(),
            3_000,
            "the first successful retry page is buffered"
        );
        {
            let chart = &mut workspace.charts[0];
            draw_card(chart, &ctx, tf);
            assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
            assert_eq!(chart.chart.pane_count(), 1);
        }
        let oldest = workspace.charts[0].candles[0].open_time;
        let page_two: Vec<Kline> = (0..1_000i64)
            .map(|index| candle(oldest - (2_000 - index) * step, 0.3))
            .collect();
        queue_older_page(&mut workspace.charts[0], tf, Ok(page_two), true);
        workspace.update_market_data(&ctx);
        assert_eq!(workspace.charts[0].candles.len(), 5_000);
        assert!(!workspace.charts[0].chart.scripts_waiting());
        let chart = &mut workspace.charts[0];
        crate::service::work_queue::wait_until("the script replays on the older history", || {
            draw_card(chart, &ctx, tf);
            chart
                .chart
                .pine_status(id)
                .is_some_and(|status| status.output.bar_count == 5_000)
        });
        assert_eq!(chart.chart.pine_generation_for_tests(id), Some(2));
        assert_eq!(
            chart.chart.pine_worker_counts_for_tests(id),
            Some((2, 2)),
            "one replay on the new bars, not one per failed retry"
        );
        assert_eq!(chart.chart.pane_count(), 1);
    }

    #[test]
    fn a_short_exhausted_history_starts_the_scripts_once_on_its_bars() {
        let tf = Timeframe::HOUR_1;
        let ctx = egui::Context::default();
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(
            None,
            "Plain",
            "//@version=6\nindicator(\"Plain\", overlay = true)\nplot(close)",
        );
        chart.candles = hourly_bars(10_000, 1_500, 1.0);
        chart.older.started();
        chart.older.arrived(0);
        chart.note_arrival(tf, crate::clock::now_ms());
        assert!(!chart.scripts_wait_for_history(tf));
        wait_for_script(&mut chart, &ctx, tf, id);
        assert_eq!(chart.chart.pine_generation_for_tests(id), Some(1));
        assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
        assert_eq!(
            chart
                .chart
                .pine_status(id)
                .map(|status| status.output.bar_count),
            Some(1_500)
        );
    }

    #[test]
    fn a_cached_full_window_starts_scripts_once_and_the_refresh_tail_catches_up_incrementally() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let tf = Timeframe::MINUTE_1;
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = crate::store::chart_candle_cache::SeriesKey::new(
            DataSource::Vci,
            "FPT",
            SessionMode::Regular,
            tf,
        );
        let cached: Vec<Kline> = (0..5_000i64)
            .map(|index| candle(index * 60_000, 1.0))
            .collect();
        let fresh_tail: Vec<Kline> = (4_501..5_001i64)
            .map(|index| candle(index * 60_000, if index == 5_000 { 2.0 } else { 1.0 }))
            .collect();
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            temp.cache.storage().store_bars(&key, &cached);
            let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
            chart.chart.set_timeframe(tf);
            let id = chart.chart.add_pine_instance(
                None,
                "Plain",
                "//@version=6\nindicator(\"Plain\", overlay = true)\nplot(close)",
            );
            chart.fetch(tf, &ctx);
            wait_for_fetch(&mut chart, tf);
            assert_eq!(chart.candles, cached);
            assert!(chart.partial, "the cached bars are a first look");
            assert!(
                !chart.scripts_wait_for_history(tf),
                "a cached full window is ready without waiting for the network"
            );
            let mut workspace = empty_workspace(1);
            workspace.shared_timeframe = tf;
            workspace.charts.push(chart);
            workspace.charts[0].answer_next_fetch_with(fresh_tail.clone());
            workspace.update_market_data(&ctx);
            assert!(
                workspace.charts[0].inbox.is_some(),
                "the tail refresh is out"
            );
            assert!(!workspace.charts[0].chart.scripts_waiting());
            {
                let chart = &mut workspace.charts[0];
                wait_for_script(chart, &ctx, tf, id);
                assert_eq!(
                    chart.chart.pine_generation_for_tests(id),
                    Some(1),
                    "the cached 5000 bars start the script once, before the refresh answers"
                );
                assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
                assert_eq!(
                    chart
                        .chart
                        .pine_status(id)
                        .map(|status| status.output.bar_count),
                    Some(5_000)
                );
            }

            wait_for_fetch(&mut workspace.charts[0], tf);
            assert_eq!(workspace.charts[0].candles.len(), 5_001);
            assert!(!workspace.charts[0].partial);
            workspace.update_market_data(&ctx);
            assert!(
                workspace.charts[0].older_inbox.is_none()
                    && workspace.charts[0].older_batch.is_none()
                    && !workspace.charts[0].older.is_loading(),
                "a cached 5000-bar window requested no automatic older page"
            );
            assert!(!workspace.charts[0].chart.scripts_waiting());
            {
                let chart = &mut workspace.charts[0];
                crate::service::work_queue::wait_until("the refresh tail never caught up", || {
                    draw_card(chart, &ctx, tf);
                    chart
                        .chart
                        .pine_worker_counts_for_tests(id)
                        .is_some_and(|(updates, _)| updates >= 2)
                        && chart
                            .chart
                            .pine_status(id)
                            .is_some_and(|status| status.output.bar_count == 5_001)
                });
                assert_eq!(
                    chart.chart.pine_generation_for_tests(id),
                    Some(2),
                    "one incremental request for the contiguous refresh"
                );
                assert_eq!(
                    chart.chart.pine_worker_counts_for_tests(id),
                    Some((2, 1)),
                    "the contiguous tail catch-up did not replay the 5000 bars"
                );
            }

            // Another bar arrives in a later refresh: still one incremental tail update.
            let next_tail: Vec<Kline> = (4_502..5_002i64)
                .map(|index| {
                    candle(
                        index * 60_000,
                        match index {
                            5_000 => 2.0,
                            5_001 => 3.0,
                            _ => 1.0,
                        },
                    )
                })
                .collect();
            workspace.charts[0].answer_next_fetch_with(next_tail);
            workspace.charts[0].fetch(tf, &ctx);
            wait_for_fetch(&mut workspace.charts[0], tf);
            assert_eq!(workspace.charts[0].candles.len(), 5_002);
            assert!(!workspace.charts[0].partial);
            workspace.update_market_data(&ctx);
            assert!(
                workspace.charts[0].older_inbox.is_none()
                    && workspace.charts[0].older_batch.is_none()
                    && !workspace.charts[0].older.is_loading(),
                "the next refresh still asked for no older page"
            );
            let chart = &mut workspace.charts[0];
            crate::service::work_queue::wait_until("the new bar never reached the script", || {
                draw_card(chart, &ctx, tf);
                chart
                    .chart
                    .pine_worker_counts_for_tests(id)
                    .is_some_and(|(updates, _)| updates >= 3)
                    && chart
                        .chart
                        .pine_status(id)
                        .is_some_and(|status| status.output.bar_count == 5_002)
            });
            assert_eq!(chart.chart.pine_generation_for_tests(id), Some(3));
            assert_eq!(
                chart.chart.pine_worker_counts_for_tests(id),
                Some((3, 1)),
                "the new bar was an incremental update, never a replay"
            );
        });
    }

    #[test]
    fn a_cached_short_window_still_backfills_and_keeps_its_fallback_scripts() {
        use crate::store::chart_candle_cache::{TempCache, with_cache};
        let tf = Timeframe::MINUTE_1;
        let ctx = egui::Context::default();
        let temp = TempCache::new();
        let key = crate::store::chart_candle_cache::SeriesKey::new(
            DataSource::Vci,
            "FPT",
            SessionMode::Regular,
            tf,
        );
        let cached: Vec<Kline> = (0..3_000i64)
            .map(|index| candle(index * 60_000, 1.0))
            .collect();
        let fresh_tail: Vec<Kline> = (2_501..3_001i64)
            .map(|index| candle(index * 60_000, 1.0))
            .collect();
        with_cache(temp.cache.clone(), || {
            allow_only(&temp.cache, std::slice::from_ref(&key));
            temp.cache.storage().store_bars(&key, &cached);
            let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
            chart.chart.set_timeframe(tf);
            let id = chart.chart.add_pine_instance(
                None,
                "Pane",
                "//@version=6\nindicator(\"Pane\")\nplot(close)",
            );
            chart.fetch(tf, &ctx);
            wait_for_fetch(&mut chart, tf);
            assert_eq!(chart.candles, cached);
            assert!(chart.partial);
            let mut workspace = empty_workspace(1);
            workspace.shared_timeframe = tf;
            workspace.charts.push(chart);
            workspace.charts[0].answer_next_fetch_with(fresh_tail);
            workspace.update_market_data(&ctx);
            assert!(!workspace.charts[0].chart.scripts_waiting());
            {
                let chart = &mut workspace.charts[0];
                wait_for_script(chart, &ctx, tf, id);
                assert_eq!(
                    chart
                        .chart
                        .pine_status(id)
                        .map(|status| status.output.bar_count),
                    Some(3_000),
                    "the cached short window runs on the bars it has"
                );
            }
            wait_for_fetch(&mut workspace.charts[0], tf);
            assert_eq!(workspace.charts[0].candles.len(), 3_001);
            assert!(!workspace.charts[0].partial);

            workspace.charts[0].go_offline();
            workspace.update_market_data(&ctx);
            assert!(
                workspace.charts[0].older_batch.is_some(),
                "a cached window below 5000 still asks for older history"
            );
            assert_eq!(workspace.charts[0].test_older_ends.len(), 1);
            assert!(
                !workspace.charts[0].chart.scripts_waiting(),
                "the fallback scripts stay visible while the backfill runs"
            );
            let chart = &mut workspace.charts[0];
            draw_card(chart, &ctx, tf);
            assert_eq!(chart.chart.pane_count(), 1);
        });
    }

    #[test]
    fn forgetting_candles_drops_the_old_timeframes_script_runs_and_panes() {
        let tf = Timeframe::HOUR_1;
        let ctx = egui::Context::default();
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(
            None,
            "Pane",
            "//@version=6\nindicator(\"Pane\")\nplot(close)",
        );
        chart.candles = hourly_bars(0, 5_000, 1.0);
        chart.note_arrival(tf, crate::clock::now_ms());
        wait_for_script(&mut chart, &ctx, tf, id);
        assert_eq!(chart.chart.pane_count(), 1);
        chart.forget_candles();
        assert!(!chart.chart.scripts_waiting());
        assert!(chart.chart.pine_status(id).is_none());
        assert_eq!(chart.chart.pine_generation_for_tests(id), None);
        assert_eq!(chart.chart.pane_count(), 0);
    }
    #[test]
    fn restarted_rewritten_or_emptied_history_drops_the_timeframes_cached_script_output() {
        let tf = Timeframe::HOUR_1;
        let ctx = egui::Context::default();
        let script = "//@version=6\nindicator(\"Pane\")\nplot(close)";

        // A refresh whose tail leaves a gap restarts the history: the old cached output may not
        // stand over the new bars, and while the history waits the old pane does not appear.
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(None, "Pane", script);
        chart.candles = hourly_bars(10_000, market::history::SCRIPT_DEPTH, 1.0);
        chart.older.satisfied();
        wait_for_script(&mut chart, &ctx, tf, id);
        assert_eq!(chart.chart.pine_generation_for_tests(id), Some(1));
        assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
        let series = chart
            .chart
            .pine_series_for_tests("FPT", DataSource::Vci, tf, &chart.candles);
        assert!(chart.chart.script_cache_has_entry_for_tests(&series, id));

        let restarted = hourly_bars(30_000, 10, 2.0);
        deliver_fetched(
            &mut chart,
            tf,
            restarted.clone(),
            None,
            market::history::INITIAL_CANDLES,
        );
        assert_eq!(chart.candles, restarted, "the gapped series restarted");
        assert_eq!(chart.chart.script_cache_series_count_for_tests(), 0);
        assert!(!chart.chart.script_cache_has_entry_for_tests(&series, id));
        assert!(chart.chart.pine_status(id).is_none());
        chart.refresh_scripts_waiting(tf);
        assert!(chart.chart.scripts_waiting());
        draw_card(&mut chart, &ctx, tf);
        assert!(
            chart.chart.pine_status(id).is_none(),
            "the old output must not show on the restarted history"
        );
        assert_eq!(chart.chart.pane_count(), 0);
        assert_eq!(chart.chart.pine_generation_for_tests(id), None);

        // A rewritten history (same open times, new values) drops the cache too.
        let mut chart = Chart::blank(2, "FPT2", DataSource::Vci);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(None, "Pane", script);
        chart.candles = hourly_bars(10_000, market::history::SCRIPT_DEPTH, 1.0);
        chart.older.satisfied();
        wait_for_script(&mut chart, &ctx, tf, id);
        let series = chart
            .chart
            .pine_series_for_tests("FPT2", DataSource::Vci, tf, &chart.candles);
        assert!(chart.chart.script_cache_has_entry_for_tests(&series, id));
        chart.data_version.restated = 1;
        let rewritten = hourly_bars(10_000, market::history::SCRIPT_DEPTH, 3.0);
        deliver_fetched(
            &mut chart,
            tf,
            rewritten.clone(),
            None,
            market::history::SCRIPT_DEPTH as u32,
        );
        assert_eq!(chart.candles, rewritten);
        assert!(!chart.chart.script_cache_has_entry_for_tests(&series, id));
        assert_eq!(chart.chart.script_cache_series_count_for_tests(), 0);
        assert!(chart.chart.pine_status(id).is_none());
        assert_eq!(chart.chart.pane_count(), 0);
        draw_card(&mut chart, &ctx, tf);
        wait_for_script(&mut chart, &ctx, tf, id);
        assert_eq!(
            chart
                .chart
                .pine_status(id)
                .map(|status| status.output.bar_count),
            Some(market::history::SCRIPT_DEPTH),
            "the rewritten history computes fresh output"
        );

        // A series of the user's own that was emptied drops its cached output as well.
        use degenview_data_core::{DataKind, SymbolCode, SymbolDefinition};
        let code = SymbolCode::parse("CHART_CACHE_DROP").unwrap();
        crate::service::custom::add_for_test(SymbolDefinition::new(
            code,
            "test",
            DataKind::Candles,
        ));
        let mut chart = Chart::blank(3, "CHART_CACHE_DROP", DataSource::Custom);
        chart.chart.set_timeframe(tf);
        let id = chart.chart.add_pine_instance(None, "Pane", script);
        chart.candles = hourly_bars(10_000, market::history::SCRIPT_DEPTH, 1.0);
        chart.older.satisfied();
        wait_for_script(&mut chart, &ctx, tf, id);
        let series = chart.chart.pine_series_for_tests(
            "CHART_CACHE_DROP",
            DataSource::Custom,
            tf,
            &chart.candles,
        );
        assert!(chart.chart.script_cache_has_entry_for_tests(&series, id));
        let (sender, receiver) = mpsc::channel();
        sender
            .send(Err(ProviderError::new(
                DataSource::Custom,
                ErrorKind::NoData,
            )))
            .unwrap();
        chart.inbox = Some(receiver);
        chart.receive_fetch(tf);
        assert!(chart.candles.is_empty());
        assert_eq!(chart.chart.script_cache_series_count_for_tests(), 0);
        assert!(!chart.chart.script_cache_has_entry_for_tests(&series, id));
        assert!(chart.chart.pine_status(id).is_none());
        assert_eq!(chart.chart.pane_count(), 0);
    }

    #[test]
    fn returning_to_a_timeframe_in_a_chart_uses_the_cached_script_output_without_a_worker() {
        let ctx = egui::Context::default();
        let tf4 = Timeframe::HOUR_4;
        let tf1 = Timeframe::HOUR_1;
        let mut chart = Chart::blank(1, "FPT", DataSource::Vci);
        chart.chart.set_timeframe(tf4);
        let id = chart.chart.add_pine_instance(
            None,
            "Pane",
            "//@version=6\nindicator(\"Pane\")\nplot(close)",
        );
        chart.candles = hourly_bars(10_000, 5_000, 1.0);
        chart.older.satisfied();
        wait_for_script(&mut chart, &ctx, tf4, id);
        assert_eq!(chart.chart.pine_generation_for_tests(id), Some(1));
        assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
        let bars4 = chart.candles.clone();

        // A timeframe switch clears candles and runs but keeps the 4h cached output.
        chart.chart.set_market(DataSource::Vci, "FPT", tf1);
        chart.chart.set_timeframe(tf1);
        chart.forget_candles();
        chart.candles = hourly_bars(20_000, 5_000, 2.0);
        chart.older.satisfied();
        wait_for_script(&mut chart, &ctx, tf1, id);
        assert_eq!(chart.chart.pine_generation_for_tests(id), Some(1));
        assert_eq!(chart.chart.pine_worker_counts_for_tests(id), Some((1, 1)));
        assert_eq!(chart.chart.pane_count(), 1);

        // Back on 4h with the same bars: the cached output appears on the first frame and no
        // worker starts.
        chart.chart.set_market(DataSource::Vci, "FPT", tf4);
        chart.chart.set_timeframe(tf4);
        chart.forget_candles();
        chart.candles = bars4;
        chart.older.satisfied();
        for frame in 0..4 {
            draw_card(&mut chart, &ctx, tf4);
            assert_eq!(
                chart.chart.pine_generation_for_tests(id),
                None,
                "frame {frame}: no worker may start"
            );
            assert_eq!(chart.chart.pine_worker_counts_for_tests(id), None);
            assert_eq!(chart.chart.pane_count(), 1);
            assert_eq!(
                chart
                    .chart
                    .pine_status(id)
                    .map(|status| status.output.bar_count),
                Some(5_000)
            );
        }
    }
}
