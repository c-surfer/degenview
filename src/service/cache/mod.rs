//! Candles held in memory by `(source, symbol, session, timeframe)`, in front of the slow providers.
//!
//! A refresh is not a download: a held series is brought up to date by asking for its last few
//! candles only (`TAIL_LIMIT`), which turns Coinbase's weekly fold (a dozen paged requests) and
//! GeckoTerminal's rate-limited pool lookups into one call. Concurrent requests for the same series
//! share one network call (single flight), so two charts of one pool, or a chart and a Pine
//! `request.security`, do not spend the limiter twice.

pub mod control;
pub mod disk;
pub mod lookup;

use crate::service::for_source;
use degenview_market::error::{ErrorKind, ProviderError};
use degenview_market::venue::candles::{Cancel, Refresh, TAIL_LIMIT, check_cancel};
use degenview_market::venue::info::Caching;
use degenview_market_core::{DataSource, Kline, Listing, Timeframe, VenueSymbol};
use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime};

/// Series kept at once; the least recently fetched goes first.
const MAX_ENTRIES: usize = 64;
/// A series older than this is fetched whole again rather than patched.
const MAX_PATCH_AGE: Duration = Duration::from_secs(600);

/// How one source's candles are cached.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct Policy {
    /// Candles younger than this are served without a request.
    pub fresh: Duration,
}

/// The series worth holding, and for how long they are served as they are: what the venue says of
/// its own series (`Caching`). The line charts are small and not held.
pub fn policy(listing: impl Into<Listing>, timeframe: Timeframe) -> Option<Policy> {
    let listing = listing.into();
    let fresh = match for_source(listing.source).info().caching {
        Caching::Never => return None,
        Caching::Always(fresh) => fresh,
        Caching::WhenFolded => listing
            .plan(timeframe)
            .is_some_and(|plan| !plan.is_native())
            .then_some(Duration::ZERO)?,
    };
    Some(Policy { fresh })
}

struct Entry {
    /// When the request for it was sent, on the wall clock: the provider knew nothing later, and a
    /// monotonic clock stands still while the computer sleeps.
    asked: SystemTime,
    /// The `limit` the series was fetched for: a request for more cannot be answered from it.
    requested: u32,
    /// The [`feed revision`](degenview_market_core::DataSource::feed_revision) it was fetched at.
    feed: u64,
    candles: Vec<Kline>,
}

#[derive(Default)]
struct Held {
    entries: HashMap<String, Entry>,
    flights: HashMap<String, Arc<Mutex<()>>>,
}

fn held() -> &'static Mutex<Held> {
    static HELD: OnceLock<Mutex<Held>> = OnceLock::new();
    HELD.get_or_init(Mutex::default)
}

fn key(symbol: &VenueSymbol, timeframe: Timeframe) -> String {
    let source = symbol.source();
    let id = source.id_key(symbol.as_str());
    format!("{source:?}:{id}:{:?}:{timeframe}", symbol.session())
}

/// The newest `limit` candles of `candles`.
fn newest(candles: &[Kline], limit: u32) -> Vec<Kline> {
    let start = candles.len().saturating_sub(limit as usize);
    candles[start..].to_vec()
}

/// `candles` brought up to date with `tail`, a fetch of its end. `None` when the tail does not
/// reach back to the series (the gap between them is unknown), so it must be fetched whole.
///
/// Across the overlap the tail's copy of a candle wins, and a candle the series holds that the tail
/// lacks stays: a tail with a gap in it does not erase what is already known.
fn patched(candles: &[Kline], tail: &[Kline]) -> Option<Vec<Kline>> {
    let (last, first) = (candles.last()?, tail.first()?);
    // The tail must start inside the series and not end before it does.
    if first.open_time > last.open_time || tail.last()?.open_time < last.open_time {
        return None;
    }
    let keep = candles.partition_point(|candle| candle.open_time < first.open_time);
    let mut merged = candles[..keep].to_vec();
    let mut overlap = candles[keep..].iter().peekable();
    for candle in tail {
        while let Some(held) = overlap.next_if(|held| held.open_time < candle.open_time) {
            merged.push(held.clone());
        }
        overlap.next_if(|held| held.open_time == candle.open_time);
        merged.push(candle.clone());
    }
    Some(merged)
}

/// Candles for `symbol`/`timeframe` through `fetch`, which asks the provider for a `limit`.
///
/// Fresh candles are served as they are; older ones are patched with `fetch(TAIL_LIMIT)`; anything
/// else, or a tail that failed for any reason but a rate limit, is fetched whole. A [`Refresh::Forced`]
/// refresh skips the first: an entry too young to poll is still asked about, and patched as any
/// older one is, because the caller wants what is true now (a bar just closed). Calls for one
/// series wait for each other, and the later ones find what the first brought.
#[allow(dead_code)]
pub fn fetch(
    symbol: &VenueSymbol,
    timeframe: Timeframe,
    limit: u32,
    policy: Policy,
    refresh: Refresh,
    fetch: impl Fn(u32) -> Result<Vec<Kline>, ProviderError>,
) -> Result<Vec<Kline>, ProviderError> {
    fetch_until(symbol, timeframe, limit, policy, refresh, None, fetch)
}

/// [`Self::fetch`], abandoned as soon as `cancel` says so. A cancelled answer is never kept in
/// the held series, whether the cancellation arrives before the fetch, during it, or between the
/// final check and the store.
#[allow(clippy::too_many_arguments)]
pub fn fetch_until<'a>(
    symbol: &VenueSymbol,
    timeframe: Timeframe,
    limit: u32,
    policy: Policy,
    refresh: Refresh,
    cancel: Option<Cancel<'a>>,
    fetch: impl Fn(u32) -> Result<Vec<Kline>, ProviderError>,
) -> Result<Vec<Kline>, ProviderError> {
    fetch_with_hook(
        symbol, timeframe, limit, policy, refresh, cancel, fetch, None,
    )
}

#[allow(clippy::too_many_arguments)]
fn fetch_with_hook<'a>(
    symbol: &VenueSymbol,
    timeframe: Timeframe,
    limit: u32,
    policy: Policy,
    refresh: Refresh,
    cancel: Option<Cancel<'a>>,
    fetch: impl Fn(u32) -> Result<Vec<Kline>, ProviderError>,
    before_store: Option<&dyn Fn()>,
) -> Result<Vec<Kline>, ProviderError> {
    let source = symbol.source();
    let feed = || source.feed_revision(symbol.as_str());
    fetch_on_feed_checked(
        source,
        key(symbol, timeframe),
        feed,
        limit,
        policy,
        refresh,
        cancel,
        fetch,
        before_store,
    )
}

/// [`fetch`] with the series' feed revision asked for before and after `fetch`: which feed serves
/// it can be found out, or change, while a request is out. What such a request brought may be
/// either feed's, so it is given to the caller and not held; and a series of another revision
/// than the present one is neither served nor patched.
#[cfg(test)]
fn fetch_on_feed(
    source: DataSource,
    key: String,
    feed: impl Fn() -> u64,
    limit: u32,
    policy: Policy,
    fetch: impl Fn(u32) -> Result<Vec<Kline>, ProviderError>,
) -> Result<Vec<Kline>, ProviderError> {
    fetch_on_feed_checked(
        source,
        key,
        feed,
        limit,
        policy,
        Refresh::Cached,
        None,
        fetch,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
fn fetch_on_feed_checked<'a>(
    source: DataSource,
    key: String,
    feed: impl Fn() -> u64,
    limit: u32,
    policy: Policy,
    refresh: Refresh,
    cancel: Option<Cancel<'a>>,
    fetch: impl Fn(u32) -> Result<Vec<Kline>, ProviderError>,
    before_store: Option<&dyn Fn()>,
) -> Result<Vec<Kline>, ProviderError> {
    check_cancel(cancel, source)?;
    let asked_on = feed();
    let flight = {
        let mut held = held()
            .lock()
            .map_err(|_| ProviderError::interrupted(source))?;
        // Series nobody waits on are forgotten, so the table follows the entries.
        if held.flights.len() > MAX_ENTRIES * 4 {
            held.flights
                .retain(|_, flight| Arc::strong_count(flight) > 1);
        }
        held.flights.entry(key.clone()).or_default().clone()
    };
    let _turn = flight
        .lock()
        .map_err(|_| ProviderError::interrupted(source))?;
    check_cancel(cancel, source)?;

    let current = {
        let held = held()
            .lock()
            .map_err(|_| ProviderError::interrupted(source))?;
        held.entries
            .get(&key)
            .filter(|entry| entry.requested >= limit && entry.feed == asked_on)
            .map(|entry| (since(entry.asked), entry.requested, entry.candles.clone()))
    };
    if let Some((age, requested, candles)) = current {
        // A forced refresh is a question about now, not about what was held a moment ago: the
        // entry's age says nothing, and it is patched like any older one.
        if refresh == Refresh::Cached && age < policy.fresh {
            check_cancel(cancel, source)?;
            return Ok(newest(&candles, limit));
        }
        if age < MAX_PATCH_AGE {
            check_cancel(cancel, source)?;
            let asked = SystemTime::now();
            let tail = fetch(TAIL_LIMIT);
            check_cancel(cancel, source)?;
            match tail {
                Ok(tail) => {
                    let merged = patched(&candles, &tail).filter(|_| feed() == asked_on);
                    if let Some(merged) = merged {
                        return store_checked(
                            &key,
                            asked,
                            requested,
                            asked_on,
                            merged,
                            limit,
                            cancel,
                            source,
                            before_store,
                        );
                    }
                }
                // Asking again whole would only spend the limit that was just refused. An
                // abandoned request stays interrupted too: it must not fall back to a whole fetch.
                Err(error)
                    if error.is_rate_limited() || matches!(error.kind, ErrorKind::Interrupted) =>
                {
                    return Err(error);
                }
                // A window that holds no bar (a weekend) or a failed short request says nothing
                // about the series: the whole fetch decides.
                Err(_) => {}
            }
        }
    }
    check_cancel(cancel, source)?;
    let asked = SystemTime::now();
    let candles = fetch(limit)?;
    check_cancel(cancel, source)?;
    if feed() != asked_on {
        return Ok(newest(&candles, limit));
    }
    store_checked(
        &key,
        asked,
        limit,
        asked_on,
        candles,
        limit,
        cancel,
        source,
        before_store,
    )
}

/// Keeps the held series only while the request is still wanted; a cancellation that arrived
/// before or during the write rolls the entry back so no later caller is handed it.
#[allow(clippy::too_many_arguments)]
fn store_checked<'a>(
    key: &str,
    asked: SystemTime,
    requested: u32,
    feed: u64,
    candles: Vec<Kline>,
    limit: u32,
    cancel: Option<Cancel<'a>>,
    source: DataSource,
    before_store: Option<&dyn Fn()>,
) -> Result<Vec<Kline>, ProviderError> {
    check_cancel(cancel, source)?;
    if let Some(hook) = before_store {
        hook();
    }
    check_cancel(cancel, source)?;
    let shown = store(key, asked, requested, feed, candles, limit);
    if let Err(error) = check_cancel(cancel, source) {
        if let Ok(mut held) = held().lock() {
            held.entries.remove(key);
        }
        return Err(error);
    }
    Ok(shown)
}

/// How long ago the provider was asked for the series held: what a request served from it is as old as.
pub fn age(symbol: &VenueSymbol, timeframe: Timeframe) -> Option<Duration> {
    let feed = symbol.source().feed_revision(symbol.as_str());
    let held = held().lock().ok()?;
    let entry = held.entries.get(&key(symbol, timeframe))?;
    // An answer the feed moved under was not held: what is held is not its age.
    (entry.feed == feed).then(|| since(entry.asked))
}

/// The time since `asked`; a clock set back since then leaves nothing to trust.
fn since(asked: SystemTime) -> Duration {
    asked.elapsed().unwrap_or(Duration::MAX)
}

/// Keeps `candles` and returns the newest `limit` of them.
fn store(
    key: &str,
    asked: SystemTime,
    requested: u32,
    feed: u64,
    mut candles: Vec<Kline>,
    limit: u32,
) -> Vec<Kline> {
    // A series stays as long as it was asked for, however many buckets arrived since.
    if candles.len() > requested as usize {
        candles.drain(..candles.len() - requested as usize);
    }
    let shown = newest(&candles, limit);
    if let Ok(mut held) = held().lock() {
        if held.entries.len() >= MAX_ENTRIES
            && !held.entries.contains_key(key)
            && let Some(oldest) = held
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.asked)
                .map(|(key, _)| key.clone())
        {
            held.entries.remove(&oldest);
        }
        held.entries.insert(
            key.to_owned(),
            Entry {
                asked,
                requested,
                feed,
                candles,
            },
        );
    }
    shown
}

/// Forgets every series of `source`: what was held of it is wrong.
pub fn forget_source(source: degenview_market_core::DataSource) {
    let prefix = format!("{source:?}:");
    forget_where(|key| key.starts_with(&prefix));
}

/// Forgets every series (the user cleared the cache).
pub fn clear() {
    forget_where(|_| true);
}

fn forget_where(forget: impl Fn(&str) -> bool) {
    if let Ok(mut held) = held().lock() {
        held.entries.retain(|key, _| !forget(key));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use degenview_market::ports::http;
    use std::sync::atomic::{AtomicUsize, Ordering};

    fn candle(open_time: i64, close: f64) -> Kline {
        Kline {
            open_time,
            close_time: open_time + 9,
            open: close,
            high: close,
            low: close,
            close,
            volume: 1.0,
        }
    }

    fn series(times: std::ops::Range<i64>) -> Vec<Kline> {
        times.map(|time| candle(time * 10, time as f64)).collect()
    }

    const STALE: Policy = Policy {
        fresh: Duration::ZERO,
    };
    const LONG: Policy = Policy {
        fresh: Duration::from_secs(3_600),
    };

    #[test]
    fn a_tail_that_reaches_the_series_replaces_its_end() {
        let held = series(0..10);
        let mut tail = series(8..12);
        tail[0].close = 99.0;
        let merged = patched(&held, &tail).expect("overlaps");
        let times: Vec<i64> = merged.iter().map(|c| c.open_time / 10).collect();
        assert_eq!(times, (0..12).collect::<Vec<_>>());
        assert_eq!(merged[8].close, 99.0, "the tail's copy of a candle wins");
        // A candle the tail skips stays: [2, 4] over [2, 3, 4] keeps 3.
        let gapped = [series(2..3), series(4..5)].concat();
        let merged = patched(&series(2..5), &gapped).expect("overlaps");
        let times: Vec<i64> = merged.iter().map(|c| c.open_time / 10).collect();
        assert_eq!(times, [2, 3, 4]);
        // One candle past the end still joins.
        assert!(patched(&held, &series(10..12)).is_none());
        assert!(patched(&held, &series(9..12)).is_some());
        assert!(
            patched(&held, &series(2..5)).is_none(),
            "a tail older than the series"
        );
        assert!(patched(&[], &tail).is_none());
        assert!(patched(&held, &[]).is_none());
    }

    #[test]
    fn candles_of_another_feed_are_neither_patched_nor_held() {
        let feed = std::cell::Cell::new(1);
        let asked = Mutex::new(Vec::new());
        // `during`: the feed revision the request ends on.
        let ask = |during: u64| {
            let key = "feed-change-test".to_owned();
            fetch_on_feed(
                DataSource::Alpaca,
                key,
                || feed.get(),
                10,
                STALE,
                |count| {
                    asked.lock().unwrap().push(count);
                    feed.set(during);
                    Ok(series(0..10))
                },
            )
            .unwrap()
        };
        ask(1);
        ask(1);
        // The feed changes between requests: the whole series is asked for again.
        feed.set(2);
        ask(2);
        // It changes while the tail is fetched: nothing is patched, and nothing is held of what
        // that round brought.
        ask(3);
        ask(3);
        assert_eq!(
            *asked.lock().unwrap(),
            [10, TAIL_LIMIT, 10, TAIL_LIMIT, 10, 10]
        );
    }

    #[test]
    fn fresh_candles_are_not_fetched_again_and_stale_ones_are_patched() {
        let calls = AtomicUsize::new(0);
        let asked = Mutex::new(Vec::new());
        let provider = |limit: u32| {
            calls.fetch_add(1, Ordering::SeqCst);
            asked.lock().unwrap().push(limit);
            Ok(if limit == TAIL_LIMIT {
                series(8..12)
            } else {
                series(0..10)
            })
        };
        let symbol = VenueSymbol::new(DataSource::Coinbase, "patch-test");
        let first = fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            LONG,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        assert_eq!(first.len(), 10);
        // Served from memory.
        fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            LONG,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 1);
        // No longer fresh: only the tail is asked for, and the series keeps its length.
        let patched = fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        assert_eq!(*asked.lock().unwrap(), [10, TAIL_LIMIT]);
        assert_eq!(patched.len(), 10);
        assert_eq!(patched.last().unwrap().open_time, 110);
        // More than was held needs a whole fetch.
        fetch(
            &symbol,
            Timeframe::HOUR_1,
            50,
            LONG,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        assert_eq!(*asked.lock().unwrap(), [10, TAIL_LIMIT, 50]);
    }

    #[test]
    fn a_forced_refresh_asks_the_venue_though_the_candles_held_are_fresh() {
        let asked = Mutex::new(Vec::new());
        let provider = |limit: u32| {
            asked.lock().unwrap().push(limit);
            Ok(if limit == TAIL_LIMIT {
                series(8..12)
            } else {
                series(0..10)
            })
        };
        let symbol = VenueSymbol::new(DataSource::Bcs, "forced-test");
        fetch(
            &symbol,
            Timeframe::MINUTE_1,
            10,
            LONG,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        // Fresh: an ordinary poll is answered from memory and asks nothing.
        fetch(
            &symbol,
            Timeframe::MINUTE_1,
            10,
            LONG,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        assert_eq!(*asked.lock().unwrap(), [10], "inside the freshness window");
        // The bar that just closed is asked about all the same, and only its tail goes out.
        let confirmed = fetch(
            &symbol,
            Timeframe::MINUTE_1,
            10,
            LONG,
            Refresh::Forced,
            provider,
        )
        .unwrap();
        assert_eq!(*asked.lock().unwrap(), [10, TAIL_LIMIT]);
        assert_eq!(confirmed.len(), 10, "the series keeps its length");
        assert_eq!(
            confirmed.last().unwrap().open_time,
            110,
            "the venue's newest bar"
        );
        // What it brought took the place of what was held: the next poll asks nothing again.
        fetch(
            &symbol,
            Timeframe::MINUTE_1,
            10,
            LONG,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        assert_eq!(asked.lock().unwrap().len(), 2);
    }

    #[test]
    fn a_series_is_as_old_as_the_request_for_it() {
        const SLOW: Duration = Duration::from_millis(30);
        let symbol = VenueSymbol::new(DataSource::Coinbase, "slow-test");
        fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            LONG,
            Refresh::Cached,
            |_| {
                std::thread::sleep(SLOW);
                Ok(series(0..10))
            },
        )
        .unwrap();
        assert!(age(&symbol, Timeframe::HOUR_1).unwrap() >= SLOW);
    }

    #[test]
    fn a_tail_that_leaves_a_gap_is_followed_by_a_whole_fetch() {
        let asked = Mutex::new(Vec::new());
        let provider = |limit: u32| {
            asked.lock().unwrap().push(limit);
            Ok(if limit == TAIL_LIMIT {
                series(50..54)
            } else {
                series(0..10)
            })
        };
        fetch(
            &VenueSymbol::new(DataSource::Alpaca, "gap-test"),
            Timeframe::DAY_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        fetch(
            &VenueSymbol::new(DataSource::Alpaca, "gap-test"),
            Timeframe::DAY_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        assert_eq!(*asked.lock().unwrap(), [10, TAIL_LIMIT, 10]);
    }

    #[test]
    fn a_failed_tail_falls_back_to_a_whole_fetch() {
        let asked = Mutex::new(Vec::new());
        let provider = |limit: u32| {
            asked.lock().unwrap().push(limit);
            if limit == TAIL_LIMIT {
                Err(ProviderError::refused(
                    degenview_market_core::DataSource::Alpaca,
                    "No data in that window",
                ))
            } else {
                Ok(series(0..10))
            }
        };
        fetch(
            &VenueSymbol::new(DataSource::Alpaca, "tail-error-test"),
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        let refreshed = fetch(
            &VenueSymbol::new(DataSource::Alpaca, "tail-error-test"),
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        );
        assert_eq!(refreshed.unwrap().len(), 10);
        assert_eq!(*asked.lock().unwrap(), [10, TAIL_LIMIT, 10]);
    }

    #[test]
    fn a_rate_limited_tail_is_an_error_without_a_whole_fetch() {
        let asked = Mutex::new(Vec::new());
        let provider = |limit: u32| {
            asked.lock().unwrap().push(limit);
            if limit == TAIL_LIMIT {
                Err(ProviderError::http(
                    DataSource::Coinbase,
                    http::Error::Status(429),
                ))
            } else {
                Ok(series(0..10))
            }
        };
        fetch(
            &VenueSymbol::new(DataSource::Coinbase, "tail-limit-test"),
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        let refreshed = fetch(
            &VenueSymbol::new(DataSource::Coinbase, "tail-limit-test"),
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        );
        assert!(refreshed.unwrap_err().is_rate_limited());
        assert_eq!(*asked.lock().unwrap(), [10, TAIL_LIMIT]);
    }

    #[test]
    fn an_interrupted_tail_is_an_error_without_a_whole_fetch() {
        let asked = Mutex::new(Vec::new());
        let provider = |limit: u32| {
            asked.lock().unwrap().push(limit);
            if limit == TAIL_LIMIT {
                Err(ProviderError::interrupted(DataSource::Coinbase))
            } else {
                Ok(series(0..10))
            }
        };
        let symbol = VenueSymbol::new(DataSource::Coinbase, "tail-cancel-test");
        fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        let refreshed = fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            provider,
        );
        assert_eq!(
            refreshed.unwrap_err(),
            ProviderError::interrupted(DataSource::Coinbase)
        );
        assert_eq!(*asked.lock().unwrap(), [10, TAIL_LIMIT]);
        // What was held stays as it was, and the interrupted answer was not stored.
        let fresh = Policy {
            fresh: Duration::from_secs(60),
        };
        let held = fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            fresh,
            Refresh::Cached,
            |_| panic!("the held series answers"),
        )
        .expect("held series");
        assert_eq!(held, series(0..10));
    }

    #[test]
    fn an_interrupted_full_fetch_is_not_stored() {
        let asked = Mutex::new(Vec::new());
        let symbol = VenueSymbol::new(DataSource::Coinbase, "full-cancel-test");
        let error = fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            |limit| {
                asked.lock().unwrap().push(limit);
                Err(ProviderError::interrupted(DataSource::Coinbase))
            },
        )
        .unwrap_err();
        assert!(matches!(error.kind, ErrorKind::Interrupted));
        let held = fetch(
            &symbol,
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            |limit| {
                asked.lock().unwrap().push(limit);
                Ok(series(0..10))
            },
        )
        .expect("retried whole");
        assert_eq!(held, series(0..10));
        assert_eq!(*asked.lock().unwrap(), [10, 10]);
    }

    #[test]
    fn a_failed_refresh_is_an_error_not_a_stale_answer() {
        let ok = |_: u32| Ok(series(0..10));
        fetch(
            &VenueSymbol::new(DataSource::Coinbase, "error-test"),
            Timeframe::HOUR_1,
            10,
            STALE,
            Refresh::Cached,
            ok,
        )
        .unwrap();
        let broken = |_: u32| {
            Err(ProviderError::http(
                DataSource::Coinbase,
                http::Error::Network("down".to_owned()),
            ))
        };
        assert!(
            fetch(
                &VenueSymbol::new(DataSource::Coinbase, "error-test"),
                Timeframe::HOUR_1,
                10,
                STALE,
                Refresh::Cached,
                broken
            )
            .is_err()
        );
    }

    #[test]
    fn concurrent_requests_for_one_series_make_one_call() {
        let calls = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let calls = calls.clone();
                std::thread::spawn(move || {
                    fetch(
                        &VenueSymbol::new(DataSource::DexScreener, "flight-test"),
                        Timeframe::HOUR_1,
                        10,
                        LONG,
                        Refresh::Cached,
                        |_| {
                            calls.fetch_add(1, Ordering::SeqCst);
                            std::thread::sleep(Duration::from_millis(60));
                            Ok(series(0..10))
                        },
                    )
                    .unwrap()
                    .len()
                })
            })
            .collect();
        for handle in handles {
            assert_eq!(handle.join().unwrap(), 10);
        }
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn clearing_forgets_every_series() {
        let calls = AtomicUsize::new(0);
        let provider = |_: u32| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(series(0..10))
        };
        fetch(
            &VenueSymbol::new(DataSource::CoinGecko, "clear-test"),
            Timeframe::DAY_1,
            10,
            LONG,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        // Not `clear()`: the other tests share the table and run alongside this one.
        forget_where(|key| key.contains("clear-test"));
        fetch(
            &VenueSymbol::new(DataSource::CoinGecko, "clear-test"),
            Timeframe::DAY_1,
            10,
            LONG,
            Refresh::Cached,
            provider,
        )
        .unwrap();
        assert_eq!(calls.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn only_the_slow_providers_are_cached() {
        assert!(policy(DataSource::Binance, Timeframe::HOUR_1).is_none());
        assert!(policy(DataSource::Polymarket, Timeframe::HOUR_1).is_none());
        assert!(policy(DataSource::DexScreener, Timeframe::HOUR_1).is_some());
    }

    #[test]
    fn each_source_is_held_for_the_time_it_always_was() {
        let fresh = |source: DataSource| {
            policy(source, Timeframe::HOUR_1).map(|policy| policy.fresh.as_secs())
        };
        let expected = [
            (DataSource::Binance, None),
            (DataSource::Coinbase, Some(0)),
            (DataSource::Okx, Some(0)),
            (DataSource::Kraken, None),
            (DataSource::Bybit, None),
            (DataSource::Bitget, None),
            (DataSource::KuCoin, None),
            (DataSource::BingX, None),
            (DataSource::Gate, None),
            (DataSource::Mexc, None),
            (DataSource::Bitvavo, None),
            (DataSource::Bitstamp, None),
            (DataSource::Bitpanda, Some(0)),
            (DataSource::Robinhood, Some(0)),
            (DataSource::Hyperliquid, Some(0)),
            (DataSource::CoinGecko, Some(120)),
            (DataSource::DexScreener, Some(30)),
            (DataSource::Alpaca, Some(0)),
            (DataSource::Yahoo, Some(0)),
            (DataSource::Ibkr, Some(0)),
            (DataSource::Moex, Some(300)),
            (DataSource::Bcs, Some(20)),
            (DataSource::Oanda, None),
            (DataSource::Tiingo, Some(1)),
            (DataSource::TwelveData, Some(30)),
            (DataSource::DxFeed, Some(0)),
            (DataSource::Biquote, None),
            (DataSource::MetaTrader, Some(0)),
            (DataSource::Deriv, Some(0)),
            (DataSource::Vci, Some(0)),
            (DataSource::CryptoCap, None),
            (DataSource::Polymarket, None),
            (DataSource::Kalshi, None),
            (DataSource::CoinMarketCap, None),
            (DataSource::Formula, Some(0)),
            (DataSource::Custom, None),
        ];
        assert_eq!(expected.map(|(source, _)| source), DataSource::ALL);
        for (source, held) in expected {
            assert_eq!(fresh(source), held, "{source:?}");
        }
    }

    #[test]
    fn binance_is_cached_only_where_a_series_is_folded_from_finer_candles() {
        for native in ["1m", "1h", "4h", "1d", "1w", "1M"] {
            let timeframe = Timeframe::parse(native).unwrap();
            assert!(policy(DataSource::Binance, timeframe).is_none(), "{native}");
        }
        for folded in ["22m", "3h", "3d", "2w", "3M", "1Y"] {
            let timeframe = Timeframe::parse(folded).unwrap();
            assert!(policy(DataSource::Binance, timeframe).is_some(), "{folded}");
        }
    }

    #[test]
    fn a_series_is_held_per_timeframe() {
        let key_of = |timeframe| {
            key(
                &VenueSymbol::new(DataSource::Coinbase, "BTC-USD"),
                timeframe,
            )
        };
        assert_eq!(key_of(Timeframe::DAY_1), key_of(Timeframe::DAY_1));
        assert_ne!(key_of(Timeframe::DAY_1), key_of(Timeframe::HOUR_1));
        // Lengths of one duration are two series: a calendar day is not 24 hours.
        assert_ne!(
            key_of(Timeframe::DAY_1),
            key_of(Timeframe::parse("24h").unwrap())
        );
        assert_ne!(
            key_of(Timeframe::parse("22m").unwrap()),
            key_of(Timeframe::parse("2m").unwrap())
        );
    }

    #[test]
    fn a_result_cancelled_between_check_and_store_is_not_kept() {
        let symbol = VenueSymbol::new(DataSource::Coinbase, "cancel-store-test");
        let timeframe = Timeframe::HOUR_1;
        let cancelled = std::sync::atomic::AtomicBool::new(false);
        let check = || cancelled.load(Ordering::Acquire);
        let cancel = Cancel::new(&check);
        let made = AtomicUsize::new(0);
        let before_store = || cancelled.store(true, Ordering::Release);
        let error = fetch_with_hook(
            &symbol,
            timeframe,
            10,
            STALE,
            Refresh::Forced,
            Some(cancel),
            |_| {
                made.fetch_add(1, Ordering::SeqCst);
                Ok(series(0..10))
            },
            Some(&before_store),
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Interrupted);
        assert_eq!(made.load(Ordering::SeqCst), 1);
        assert!(
            age(&symbol, timeframe).is_none(),
            "the cancelled answer is not held"
        );

        // The next caller fetches its own answer instead of receiving the cancelled one.
        let fresh = fetch(&symbol, timeframe, 10, STALE, Refresh::Forced, |_| {
            made.fetch_add(1, Ordering::SeqCst);
            Ok(series(20..30))
        })
        .expect("fresh answer");
        assert_eq!(made.load(Ordering::SeqCst), 2);
        assert_eq!(fresh, series(20..30));
        assert!(age(&symbol, timeframe).is_some());
    }

    #[test]
    fn a_result_cancelled_as_it_is_stored_is_rolled_back() {
        let symbol = VenueSymbol::new(DataSource::Coinbase, "cancel-rollback-test");
        let timeframe = Timeframe::HOUR_1;
        let checks = AtomicUsize::new(0);
        let check = || checks.fetch_add(1, Ordering::AcqRel) >= 6;
        let cancel = Cancel::new(&check);
        let made = AtomicUsize::new(0);
        let error = fetch_until(
            &symbol,
            timeframe,
            10,
            STALE,
            Refresh::Forced,
            Some(cancel),
            |_| {
                made.fetch_add(1, Ordering::SeqCst);
                Ok(series(0..10))
            },
        )
        .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Interrupted);
        assert_eq!(made.load(Ordering::SeqCst), 1);
        assert!(
            age(&symbol, timeframe).is_none(),
            "a cancellation during the store removes the entry again"
        );
        let fresh = fetch(&symbol, timeframe, 10, STALE, Refresh::Forced, |_| {
            made.fetch_add(1, Ordering::SeqCst);
            Ok(series(20..30))
        })
        .expect("fresh answer");
        assert_eq!(made.load(Ordering::SeqCst), 2);
        assert_eq!(fresh, series(20..30));
    }
}
