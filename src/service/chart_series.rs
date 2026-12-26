//! The live, unconstructed candles a chart already keeps current. Consumers share its published
//! snapshot while it is serviced and can take over acquisition when its workspace stops ticking.

use crate::service::LiveCandles;
use crate::service::custom::changes;
use degenview_market::error::{ErrorKind, ProviderError};
use degenview_market::venue::candles::{Cancel, CandleRequest, check_cancel};
use degenview_market_core::lock::lock;
use degenview_market_core::market::history;
use degenview_market_core::{Kline, Timeframe, VenueSymbol};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, LazyLock, Mutex, Weak};
use std::time::{Duration, Instant};

// A chart's workspace requests a frame every 250 ms. A tab that is no longer serviced retains
// its view, but it no longer owns acquisition for alert readers.
const CHART_LEASE: Duration = Duration::from_secs(2);
const SHARED_FETCH: Duration = Duration::from_secs(2);

type Key = (VenueSymbol, Timeframe);
type FetchResult = Result<LiveCandles, ProviderError>;
type Publication = Mutex<Published>;

struct Published {
    at: Instant,
    chart: ChartSnapshot,
    /// The chart's data revision `chart.snapshot.bars` was copied at; `None` while no readers
    /// hold it.
    bars_revision: Option<u64>,
}

/// The newest candles a chart asks for when it first loads `market`'s `timeframe`:
/// [`degenview_market_core::market::history::INITIAL_CANDLES`] for a native, unpaced timeframe
/// of a fast source, else [`degenview_market_core::market::history::REFRESH_CANDLES`].
pub(crate) fn initial_count_of(market: &VenueSymbol, timeframe: Timeframe) -> u32 {
    let source = market.source();
    let paced = source
        .request_sources(market.as_str())
        .into_iter()
        .any(crate::service::is_paced);
    let native = market.plan(timeframe).is_some_and(|plan| plan.is_native());
    history::initial_count_for(source, native, paced)
}

/// [`initial_count_of`] for a market known only by its source and symbol text.
#[cfg(test)]
pub(crate) fn initial_count(
    source: degenview_market_core::DataSource,
    symbol: &str,
    timeframe: Timeframe,
) -> u32 {
    initial_count_of(&VenueSymbol::new(source, symbol), timeframe)
}

#[derive(Clone, Default)]
pub(crate) struct ChartSnapshot {
    pub snapshot: Snapshot,
    pub warmed: bool,
}

#[derive(Clone, Default)]
pub(crate) struct Snapshot {
    pub bars: Arc<Vec<Kline>>,
    pub restated: u64,
    pub error: Option<ProviderError>,
    pub freshness: Freshness,
}

/// How far the bars are known to follow the source. An error says an answer failed; this says
/// what the bars held are still worth: up to when they are current, and whether any may be missing.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub(crate) struct Freshness {
    /// The wall-clock time (ms) the bars are known to be current as of: when the last answer that
    /// reached them was asked for, or the last live candle arrived. `None`: not known, the clock
    /// is trusted.
    pub as_of_ms: Option<i64>,
    /// A live stream broke since the last full answer: candles may be missing or incomplete until
    /// a fetch repairs them.
    pub gap: bool,
}

struct Fetched {
    limit: u32,
    version: changes::Version,
    at: Instant,
    result: FetchResult,
}

#[derive(Default)]
struct Shared {
    readers: AtomicUsize,
    charts: Mutex<Vec<Weak<Publication>>>,
    // Only the workers use this lock. The network request runs under it to share in-flight work.
    fetch: Mutex<Option<Fetched>>,
    page: Mutex<Option<FetchedPage>>,
}

struct FetchedPage {
    end: i64,
    version: changes::Version,
    at: Instant,
    result: Result<Vec<Kline>, ProviderError>,
}

type Registry = HashMap<Key, Weak<Shared>>;
static REGISTRY: LazyLock<Mutex<Registry>> = LazyLock::new(Mutex::default);

fn find(market: &VenueSymbol, timeframe: Timeframe) -> Arc<Shared> {
    let mut registry = lock(&REGISTRY);
    let key = (market.clone(), timeframe);
    if let Some(shared) = registry.get(&key).and_then(Weak::upgrade) {
        return shared;
    }
    registry.retain(|_, entry| entry.strong_count() > 0);
    let shared = Arc::new(Shared::default());
    registry.insert(key, Arc::downgrade(&shared));
    shared
}

pub(crate) struct ChartPublisher {
    key: Key,
    shared: Arc<Shared>,
    publication: Arc<Publication>,
}

impl ChartPublisher {
    /// A blank publication claims the dataset as soon as the chart schedules its first load.
    pub(crate) fn new(market: VenueSymbol, timeframe: Timeframe, now: Instant) -> Self {
        let shared = find(&market, timeframe);
        let publication = Arc::new(Mutex::new(Published {
            at: now,
            chart: ChartSnapshot::default(),
            bars_revision: None,
        }));
        let mut charts = lock(&shared.charts);
        charts.retain(|chart| chart.strong_count() > 0);
        charts.push(Arc::downgrade(&publication));
        drop(charts);
        Self {
            key: (market, timeframe),
            shared,
            publication,
        }
    }

    pub(crate) fn matches(&self, market: &VenueSymbol, timeframe: Timeframe) -> bool {
        self.key.0 == *market && self.key.1 == timeframe
    }

    pub(crate) fn has_readers(&self) -> bool {
        self.shared.readers.load(Ordering::Acquire) > 0
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn publish(
        &self,
        now: Instant,
        bars: &[Kline],
        restated: u64,
        error: Option<&ProviderError>,
        freshness: Freshness,
        warmed: bool,
    ) {
        self.write_snapshot(now, bars, None, restated, error, freshness, warmed);
    }

    /// [`Self::publish`] for a chart that numbers its candles: the snapshot is copied only when
    /// the revision differs from the one it holds, never compared bar by bar every frame.
    #[allow(clippy::too_many_arguments)]
    pub(crate) fn publish_revision(
        &self,
        now: Instant,
        bars: &[Kline],
        revision: u64,
        restated: u64,
        error: Option<&ProviderError>,
        freshness: Freshness,
        warmed: bool,
    ) {
        self.write_snapshot(
            now,
            bars,
            Some(revision),
            restated,
            error,
            freshness,
            warmed,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn write_snapshot(
        &self,
        now: Instant,
        bars: &[Kline],
        revision: Option<u64>,
        restated: u64,
        error: Option<&ProviderError>,
        freshness: Freshness,
        warmed: bool,
    ) {
        crate::perf::timing("publish.ns", || {
            crate::perf::count("publish_calls", 1);
            let mut publication = lock(&self.publication);
            publication.at = now;
            publication.chart.warmed = warmed;
            if !self.has_readers() {
                publication.chart.snapshot.bars = Arc::default();
                publication.bars_revision = None;
            } else {
                let previous_revision = publication.bars_revision;
                let changed = match revision {
                    Some(revision) => previous_revision != Some(revision),
                    None => {
                        crate::perf::count("publish_cmp_bars", bars.len() as u64);
                        publication.chart.snapshot.bars.as_slice() != bars
                    }
                };
                if changed {
                    crate::perf::count("publish_copy_calls", 1);
                    crate::perf::count("publish_copy_bars", bars.len() as u64);
                    publication.chart.snapshot.bars = Arc::new(bars.to_vec());
                    publication.bars_revision = revision;
                } else if revision.is_some() {
                    crate::perf::count("publish_same_revision", 1);
                }
            }
            let snapshot = &mut publication.chart.snapshot;
            snapshot.restated = restated;
            snapshot.error = error.cloned();
            snapshot.freshness = freshness;
        });
    }
}

pub(crate) struct Reader {
    shared: Arc<Shared>,
}

impl Reader {
    pub(crate) fn new(market: &VenueSymbol, timeframe: Timeframe) -> Self {
        let shared = find(market, timeframe);
        shared.readers.fetch_add(1, Ordering::AcqRel);
        Self { shared }
    }

    /// Among charts of the same dataset, prefer an available answer, then the longest history.
    pub(crate) fn chart(&mut self, now: Instant) -> Option<ChartSnapshot> {
        lock(&self.shared.charts)
            .iter()
            .filter_map(Weak::upgrade)
            .filter_map(|publication| {
                let publication = lock(&publication);
                (now.saturating_duration_since(publication.at) < CHART_LEASE)
                    .then(|| publication.chart.clone())
            })
            .max_by_key(|chart| {
                let snapshot = &chart.snapshot;
                (
                    !snapshot.bars.is_empty(),
                    snapshot.error.is_none(),
                    snapshot.bars.last().map(|bar| bar.open_time),
                    snapshot.bars.len(),
                )
            })
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.shared.readers.fetch_sub(1, Ordering::AcqRel);
    }
}

/// The latest chart/alert fetch, shared if another worker asked for the same depth and data
/// revision. The short window covers ownership handoff as well as requests dispatched together.
#[cfg_attr(not(test), allow(dead_code))]
pub(super) fn fetch(
    market: &VenueSymbol,
    timeframe: Timeframe,
    limit: u32,
    make: impl FnOnce() -> FetchResult,
) -> FetchResult {
    fetch_until(market, timeframe, limit, None, make)
}

/// [`Self::fetch`], abandoned as soon as `cancel` says so. Checked before and after the shared
/// lock and around `make`; a cancelled answer (or an interrupted error) is never stored in the
/// shared entry, so another chart or alert is never handed an abandoned fetch.
pub(super) fn fetch_until<'a>(
    market: &'a VenueSymbol,
    timeframe: Timeframe,
    limit: u32,
    cancel: Option<Cancel<'a>>,
    make: impl FnOnce() -> FetchResult,
) -> FetchResult {
    let source = market.source();
    check_cancel(cancel, source)?;
    let shared = find(market, timeframe);
    check_cancel(cancel, source)?;
    let mut fetched = lock(&shared.fetch);
    check_cancel(cancel, source)?;
    let version = changes::version_of(market.source(), market.as_str());
    if let Some(answer) = &*fetched
        && answer.limit == limit
        && answer.version == version
        && answer.at.elapsed() < SHARED_FETCH
    {
        check_cancel(cancel, source)?;
        return answer.result.clone();
    }
    check_cancel(cancel, source)?;
    let result = make();
    check_cancel(cancel, source)?;
    if matches!(&result, Err(error) if error.kind == ErrorKind::Interrupted) {
        return result;
    }
    *fetched = Some(Fetched {
        limit,
        version,
        at: Instant::now(),
        result: result.clone(),
    });
    // The lock was held across the store, so no other worker saw the entry; if cancellation
    // arrived while writing, drop it again rather than hand an abandoned answer to anyone.
    if let Err(error) = check_cancel(cancel, source) {
        *fetched = None;
        return Err(error);
    }
    result
}

/// A page shared by charts and alerts that already have the same earliest candle.
pub(crate) fn page(
    market: &VenueSymbol,
    timeframe: Timeframe,
    end: i64,
) -> Result<Vec<Kline>, ProviderError> {
    page_until(market, timeframe, end, None)
}

/// [`Self::page`], abandoned as soon as `cancel` says so. As [`Self::fetch_until`], a cancelled
/// or interrupted page is never stored in the shared entry.
pub(crate) fn page_until<'a>(
    market: &'a VenueSymbol,
    timeframe: Timeframe,
    end: i64,
    cancel: Option<Cancel<'a>>,
) -> Result<Vec<Kline>, ProviderError> {
    page_shared(market, timeframe, end, cancel, |request| {
        super::fetch_candles(request)
    })
}

fn page_shared<'a>(
    market: &'a VenueSymbol,
    timeframe: Timeframe,
    end: i64,
    cancel: Option<Cancel<'a>>,
    fetch: impl FnOnce(&CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError>,
) -> Result<Vec<Kline>, ProviderError> {
    let source = market.source();
    check_cancel(cancel, source)?;
    let shared = find(market, timeframe);
    check_cancel(cancel, source)?;
    let mut fetched = lock(&shared.page);
    check_cancel(cancel, source)?;
    let version = changes::version_of(source, market.as_str());
    if let Some(answer) = &*fetched
        && answer.end == end
        && answer.version == version
        && answer.at.elapsed() < SHARED_FETCH
    {
        check_cancel(cancel, source)?;
        return answer.result.clone();
    }
    check_cancel(cancel, source)?;
    let result = fetch(
        &CandleRequest::between(market, timeframe, 0, end, history::page(source))
            .with_cancel(cancel),
    );
    check_cancel(cancel, source)?;
    if matches!(&result, Err(error) if error.kind == ErrorKind::Interrupted) {
        return result;
    }
    *fetched = Some(FetchedPage {
        end,
        version,
        at: Instant::now(),
        result: result.clone(),
    });
    // As in `fetch_until`: a cancellation that arrived during the write removes the entry before
    // the lock is released.
    if let Err(error) = check_cancel(cancel, source) {
        *fetched = None;
        return Err(error);
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;
    use degenview_market_core::DataSource;
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

    fn candle(open_time: i64, close: f64) -> Kline {
        Kline {
            open_time,
            close_time: open_time + 59_999,
            open: close,
            high: close,
            low: close,
            close,
            volume: 0.0,
        }
    }

    fn market(text: &str) -> VenueSymbol {
        VenueSymbol::new(DataSource::Coinbase, text)
    }

    #[test]
    fn a_cancelled_fetch_makes_nothing_and_shares_nothing() {
        let market = market("CANCEL-FETCH-PRE");
        let cancelled = AtomicBool::new(true);
        let check = || cancelled.load(Ordering::Acquire);
        let cancel = Cancel::new(&check);
        let made = AtomicUsize::new(0);
        let error = fetch_until(&market, Timeframe::MINUTE_1, 10, Some(cancel), || {
            made.fetch_add(1, Ordering::Relaxed);
            Ok(LiveCandles::from(vec![candle(0, 1.0)]))
        })
        .unwrap_err();
        assert_eq!(error, ProviderError::interrupted(DataSource::Coinbase));
        assert_eq!(made.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn a_fetch_cancelled_while_making_is_interrupted_and_not_shared() {
        let market = market("CANCEL-FETCH-MID");
        let cancelled = AtomicBool::new(false);
        let check = || cancelled.load(Ordering::Acquire);
        let cancel = Cancel::new(&check);
        let made = AtomicUsize::new(0);
        let first = fetch_until(&market, Timeframe::MINUTE_1, 10, Some(cancel), || {
            made.fetch_add(1, Ordering::Relaxed);
            cancelled.store(true, Ordering::Release);
            Ok(LiveCandles::from(vec![candle(60_000, 2.0)]))
        });
        assert_eq!(
            first.unwrap_err(),
            ProviderError::interrupted(DataSource::Coinbase)
        );
        assert_eq!(made.load(Ordering::Relaxed), 1);
        // The abandoned answer was not kept: a fresh call runs its own make and returns it.
        let second = fetch(&market, Timeframe::MINUTE_1, 10, || {
            made.fetch_add(1, Ordering::Relaxed);
            Ok(LiveCandles::from(vec![candle(120_000, 3.0)]))
        })
        .expect("fresh answer");
        assert_eq!(made.load(Ordering::Relaxed), 2);
        assert_eq!(second.candles, vec![candle(120_000, 3.0)]);
    }

    #[test]
    fn an_interrupted_fetch_result_is_not_shared() {
        let market = market("CANCEL-FETCH-ERR");
        let made = AtomicUsize::new(0);
        let first = fetch_until(&market, Timeframe::MINUTE_1, 10, None, || {
            made.fetch_add(1, Ordering::Relaxed);
            Err(ProviderError::interrupted(DataSource::Coinbase))
        });
        assert_eq!(
            first.unwrap_err(),
            ProviderError::interrupted(DataSource::Coinbase)
        );
        let second = fetch_until(&market, Timeframe::MINUTE_1, 10, None, || {
            made.fetch_add(1, Ordering::Relaxed);
            Ok(LiveCandles::from(vec![candle(120_000, 4.0)]))
        })
        .expect("fresh answer");
        assert_eq!(made.load(Ordering::Relaxed), 2);
        assert_eq!(second.candles, vec![candle(120_000, 4.0)]);
    }

    #[test]
    fn a_cancelled_or_interrupted_page_is_not_shared() {
        let market = market("CANCEL-PAGE-MID");
        let end = 600_000;
        let cancelled = AtomicBool::new(false);
        let check = || cancelled.load(Ordering::Acquire);
        let cancel = Cancel::new(&check);
        let made = AtomicUsize::new(0);
        let first = page_shared(&market, Timeframe::MINUTE_1, end, Some(cancel), |request| {
            assert!(request.cancel.is_some());
            assert!(!request.is_cancelled());
            made.fetch_add(1, Ordering::Relaxed);
            cancelled.store(true, Ordering::Release);
            Ok(vec![candle(60_000, 2.0)])
        });
        assert_eq!(
            first.unwrap_err(),
            ProviderError::interrupted(DataSource::Coinbase)
        );
        assert_eq!(made.load(Ordering::Relaxed), 1);

        // Cancelled before start: no fetch and no answer.
        let always = AtomicBool::new(true);
        let always_check = || always.load(Ordering::Acquire);
        let always_cancel = Cancel::new(&always_check);
        let second = page_shared(
            &market,
            Timeframe::MINUTE_1,
            end,
            Some(always_cancel),
            |_| {
                made.fetch_add(1, Ordering::Relaxed);
                Ok(vec![])
            },
        );
        assert_eq!(
            second.unwrap_err(),
            ProviderError::interrupted(DataSource::Coinbase)
        );
        assert_eq!(made.load(Ordering::Relaxed), 1);

        // The next call after the abandoned ones makes and shares its own page.
        let third = page_shared(&market, Timeframe::MINUTE_1, end, None, |request| {
            assert!(request.cancel.is_none());
            made.fetch_add(1, Ordering::Relaxed);
            Ok(vec![candle(60_000, 4.0)])
        })
        .expect("fresh page");
        assert_eq!(made.load(Ordering::Relaxed), 2);
        assert_eq!(third, vec![candle(60_000, 4.0)]);
    }

    #[test]
    fn a_fetch_cancelled_after_the_last_check_removes_the_shared_entry() {
        let market = market("CANCEL-FETCH-STORE");
        let calls = AtomicUsize::new(0);
        let check = || calls.fetch_add(1, Ordering::AcqRel) >= 5;
        let cancel = Cancel::new(&check);
        let made = AtomicUsize::new(0);
        let first = fetch_until(&market, Timeframe::MINUTE_1, 10, Some(cancel), || {
            made.fetch_add(1, Ordering::Relaxed);
            Ok(LiveCandles::from(vec![candle(60_000, 2.0)]))
        });
        assert_eq!(
            first.unwrap_err(),
            ProviderError::interrupted(DataSource::Coinbase)
        );
        assert_eq!(made.load(Ordering::Relaxed), 1);
        // The cancelled answer was not left in the shared slot: a fresh call makes its own.
        let second = fetch(&market, Timeframe::MINUTE_1, 10, || {
            made.fetch_add(1, Ordering::Relaxed);
            Ok(LiveCandles::from(vec![candle(120_000, 3.0)]))
        })
        .expect("fresh answer");
        assert_eq!(made.load(Ordering::Relaxed), 2);
        assert_eq!(second.candles, vec![candle(120_000, 3.0)]);
    }

    #[test]
    fn a_page_cancelled_after_the_last_check_removes_the_shared_entry() {
        let market = market("CANCEL-PAGE-STORE");
        let end = 600_000;
        let calls = AtomicUsize::new(0);
        let check = || calls.fetch_add(1, Ordering::AcqRel) >= 5;
        let cancel = Cancel::new(&check);
        let made = AtomicUsize::new(0);
        let first = page_shared(&market, Timeframe::MINUTE_1, end, Some(cancel), |_| {
            made.fetch_add(1, Ordering::Relaxed);
            Ok(vec![candle(60_000, 2.0)])
        });
        assert_eq!(
            first.unwrap_err(),
            ProviderError::interrupted(DataSource::Coinbase)
        );
        assert_eq!(made.load(Ordering::Relaxed), 1);
        let second = page_shared(&market, Timeframe::MINUTE_1, end, None, |_| {
            made.fetch_add(1, Ordering::Relaxed);
            Ok(vec![candle(60_000, 4.0)])
        })
        .expect("fresh page");
        assert_eq!(made.load(Ordering::Relaxed), 2);
        assert_eq!(second, vec![candle(60_000, 4.0)]);
    }
}
