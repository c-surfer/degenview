//! MOEX candles through ISS.
//!
//! ISS always answers 500 rows a page (`limit` does not exist) and reads two cursors: `till`, the
//! newest row it may answer (inclusive on `begin`), and `start`, how many rows before `till` to
//! skip. The two are independent — the rows `start` skips do not depend on an earlier answer — so
//! the pages of one request are asked side by side from a single `till`, six at a time and at
//! least 180 ms apart: the chart's 5,000 base candles in about five seconds instead of twenty.
//! This matters most for the lengths ISS does not serve itself (15m, 5m, 30m): they are folded
//! from 1m, which is ten pages. A page refused with a rate limit costs a one-second pause and is
//! asked once more, and the rest of that request's pages are spaced 400 ms apart from then on.
//!
//! `till` itself is the last whole second before the moment the answer may reach, three hours
//! further back for a day, a week and a month, which ISS stamps at 00:00 MSK (see [`till_epoch`]).
//! ISS reads `start` from the newest row down, so a page holds the rows `[start, start + 500)` of
//! that backwards walk; a bar that repeats on the seam of two pages is kept once. `from` only
//! bounds the same window from below and does not move it, and `end` is not read at all: it holds
//! the last trade of the forming bar, and for some contracts it points before `begin`.
//!
//! `begin` is naive Moscow time. Intraday stamps are the true instant after three hours; a day, a
//! week and a month are stamped 00:00 MSK of their date, a Monday and the 1st, and are moved to
//! 00:00 UTC of that MSK calendar date, because the app cuts every bucket on the UTC grid. A
//! candle closes a millisecond before its next bucket opens.
//!
//! ISS writes an index's `volume` as 0 and its turnover in `value`: the volume of an index bar is
//! left as ISS writes it, and an index shows no volume panel anyway (`DataSource::provides_volume`
//! is false for a `IndexVolume::Never` index such as MOEX's).
//!
//! A page asks for the six columns it reads (`candles.columns`): `begin`, `open`, `close`, `high`,
//! `low` and `volume`. ISS answers eight by default, and the other two are never read — `value`,
//! the turnover an index's volume hides in, and `end`, which drifts on the forming bar. The answer
//! is read by name, so the projection changes no parsing.
//!
//! The candles of a `Latest` request are also written to the disk cache for five minutes
//! ([`CANDLES_TTL`]): the same chart after a relaunch, or a second window of the same series, is
//! drawn without a request. A `Between` request is never cached: it is a page of history older
//! than the newest, asked for once and rarely again.

use super::Moex;
use super::catalog::{Board, Kind};
use super::wire::{ISS, MARKET_STATUSES, MSK_OFFSET_MS, msk_text, parse_msk, table};
use crate::candles::plan;
use crate::error::ProviderError;
use crate::paging::{HistoryStart, Paging};
use crate::url::encode_component;
use crate::venue::candles::{Cancel, CandleRequest, CandleSource, Refresh, Span, check_cancel};
use degenview_market_core::lock::lock;
use degenview_market_core::market::bucket::{bucket_start_ms, next_bucket_start_ms};
use degenview_market_core::{DataSource, Kline, TimeUnit, Timeframe};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Reverse;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

/// 500 rows a request, and 5,000 base candles a request's paging: ten pages, and enough for a chart
/// of 500 candles of any length. The pages go six at a time, their starts at least `PAGE_INTERVAL`
/// apart (about 5.5 requests a second): the gate holds the rate, the workers only fill the flight.
const PAGING: Paging = Paging {
    page: 500,
    max_candles: 5_000,
    // Nothing is spaced here: [`PARALLEL`] pages are in flight at once and [`Gate`] spaces their
    // starts.
    pause: Duration::ZERO,
    history_start: HistoryStart::ShortPage,
};

/// The most pages asked of ISS at once: enough to keep six answers' worth of a ten-page request in
/// flight, with the gate's spacing below deciding the rate.
const PARALLEL: usize = 6;

/// The gap between the starts of one request's page asks: about 5.5 a second.
#[cfg(not(test))]
const PAGE_INTERVAL: Duration = Duration::from_millis(180);
/// Tests do not sleep: a fake answers a page at once, and the gate's spacing is its own test.
#[cfg(test)]
const PAGE_INTERVAL: Duration = Duration::ZERO;

/// The gap between starts once ISS said it was asked too often: about 2.5 a second.
#[cfg(not(test))]
const SLOW_INTERVAL: Duration = Duration::from_millis(400);
#[cfg(test)]
const SLOW_INTERVAL: Duration = Duration::ZERO;

/// How long a page refused with a rate limit waits before it is asked once more.
#[cfg(not(test))]
const RATE_LIMIT_PAUSE: Duration = Duration::from_secs(1);
#[cfg(test)]
const RATE_LIMIT_PAUSE: Duration = Duration::ZERO;

/// Where a finished `Latest` series is kept on the disk, and for how long: five minutes, the same
/// as the series held in memory (`mod::INFO`'s `Caching::Always`). A relaunch, or a second window
/// of the same series, is drawn without a request inside that time; a series older than it is
/// asked again, which is what keeps the newest bar of a fifteen-minute-late share honest.
const CANDLES_NAMESPACE: &str = "moex_candles_v1";
const CANDLES_TTL: Duration = Duration::from_secs(300);

/// The disk key of a `Latest` request: the SECID, the length and the count. A chart asking for
/// more candles than the cached answer holds is a different key, so a short series never answers
/// a longer request.
fn cache_key(symbol: &str, timeframe: Timeframe, count: usize) -> String {
    format!("{symbol}/{timeframe}/latest-{count}")
}

/// A candle as the disk cache writes it: [`Kline`] carries no serde of its own, and the cache
/// keeps JSON.
#[derive(Deserialize, Serialize)]
struct StoredCandle {
    open_time: i64,
    close_time: i64,
    open: f64,
    high: f64,
    low: f64,
    close: f64,
    volume: f64,
}

impl From<&Kline> for StoredCandle {
    fn from(candle: &Kline) -> Self {
        Self {
            open_time: candle.open_time,
            close_time: candle.close_time,
            open: candle.open,
            high: candle.high,
            low: candle.low,
            close: candle.close,
            volume: candle.volume,
        }
    }
}

impl From<StoredCandle> for Kline {
    fn from(candle: StoredCandle) -> Self {
        Self {
            open_time: candle.open_time,
            close_time: candle.close_time,
            open: candle.open,
            high: candle.high,
            low: candle.low,
            close: candle.close,
            volume: candle.volume,
        }
    }
}

/// ISS's `interval` for one of the six lengths MOEX serves itself.
fn interval(base: Timeframe) -> Option<&'static str> {
    if !DataSource::Moex.natives().contains(&base) {
        return None;
    }
    match (base.unit(), base.count()) {
        (TimeUnit::Minute, 1) => Some("1"),
        (TimeUnit::Minute, 10) => Some("10"),
        (TimeUnit::Hour, 1) => Some("60"),
        (TimeUnit::Day, 1) => Some("24"),
        (TimeUnit::Week, 1) => Some("7"),
        (TimeUnit::Month, 1) => Some("31"),
        _ => None,
    }
}

/// The `till` cursor a request ending at `before` (exclusive), as epoch milliseconds.
///
/// ISS's `till` is inclusive on `begin` and has a second's resolution, so it is the last whole
/// second before `before`: a moment between two seconds keeps the second it falls in (a bar that
/// opens exactly on it is not lost), while a request ending exactly on a bar's second does not take
/// that bar.
///
/// A day, a week and a month are stamped 00:00 MSK, which is three hours before the 00:00 UTC the
/// app opens the same bar at, so their cursor moves those three hours back as well: otherwise the
/// inclusive `till` still holds the bar the request ends at.
pub(super) fn till_epoch(before: i64, base: Timeframe) -> i64 {
    let last_second = before.saturating_sub(1).div_euclid(1_000) * 1_000;
    match base.unit() {
        TimeUnit::Day | TimeUnit::Week | TimeUnit::Month => last_second - MSK_OFFSET_MS,
        _ => last_second,
    }
}

impl CandleSource for Moex {
    fn request_reach(&self) -> Option<usize> {
        Some(PAGING.max_candles)
    }

    fn fetch_candles(&self, request: &CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError> {
        let CandleRequest {
            symbol,
            timeframe,
            span,
            refresh,
            cancel,
        } = *request;
        check_cancel(cancel, DataSource::Moex)?;
        // A chart of a SECID the lists do not know fails here, before a request that would only
        // come back empty. The market is looked up once for the whole answer, not once per page.
        let market = self.board_of(symbol.as_str())?;
        // A finished "newest" series is read from the disk first: the same count of the same
        // length of the same SECID, answered inside five minutes, is the same answer. A range is
        // no cached series: it is a page of older history, asked for once and rarely again. A
        // forced request reads past the disk: a chart asking at a bar's close wants the bar now.
        let key = match span {
            Span::Latest(count) => Some(cache_key(symbol.as_str(), timeframe, count)),
            Span::Between { .. } => None,
        };
        if refresh == Refresh::Cached
            && let Some(hit) = key.as_ref().and_then(|key| {
                self.cache
                    .get::<Vec<StoredCandle>>(CANDLES_NAMESPACE, key, CANDLES_TTL)
                    .filter(|hit| hit.fresh)
            })
        {
            return Ok(hit.value.into_iter().map(Kline::from).collect());
        }
        let plan = plan(DataSource::Moex, timeframe)?;
        let base = plan.base();
        let interval =
            interval(base).ok_or_else(|| ProviderError::unsupported(DataSource::Moex, base))?;
        // The base candles to ask for, as the fold plan counts them: what the target needs plus
        // the fragment its first bucket cuts off, at most what the paging reaches.
        let requested = PAGING.requested(plan, span.count());
        let end_ms = match span {
            // A request from the newest reaches up to now: one millisecond past it, so the cursor's
            // exclusive end keeps the second now falls in.
            Span::Latest(_) => self.clock.now_ms().saturating_add(1),
            Span::Between { end_ms, .. } => end_ms,
        };
        let page_count = pages(requested, base, span);
        if page_count == 0 {
            return Ok(Vec::new());
        }
        let till = encode_component(&msk_text(till_epoch(end_ms, base)));
        let pages = Pages {
            moex: self,
            market,
            id: symbol.as_str(),
            base,
            interval,
            till: &till,
        };
        let mut rows = pages.all(requested, page_count, cancel)?;
        check_cancel(cancel, DataSource::Moex)?;
        // A range keeps only what opens inside it. A request from the newest has `till` as its
        // upper bound already and keeps every row the pages answered.
        if let Span::Between {
            start_ms, end_ms, ..
        } = span
        {
            rows.retain(|candle| candle.open_time >= start_ms && candle.open_time < end_ms);
        }
        // A page seam can repeat a bar when a new one forms while the pages are in flight; the
        // chart wants one row per opening.
        rows.sort_by_key(|candle| candle.open_time);
        rows.dedup_by_key(|candle| candle.open_time);
        let candles = match span {
            Span::Latest(count) => plan.shape(rows, requested, count),
            Span::Between { start_ms, max, .. } => plan.shape_since(rows, requested, start_ms, max),
        };
        // A `Latest` series is kept for the next launch or window. An empty one is not, and a
        // failed request never reaches here: the next chart asks again rather than being told
        // that a market has no candles.
        check_cancel(cancel, DataSource::Moex)?;
        if let Some(key) = key.as_ref()
            && !candles.is_empty()
        {
            let stored: Vec<StoredCandle> = candles.iter().map(StoredCandle::from).collect();
            self.cache.put(CANDLES_NAMESPACE, key, &stored);
        }
        Ok(candles)
    }
}

/// Where a request's pages come from: the board of `market`, its SECID, the base length ISS is
/// asked for and the `till` every page walks back from. The same `till` for all of them is what
/// makes the `start` offsets independent, and so the pages askable at once.
struct Pages<'a> {
    moex: &'a Moex,
    market: Kind,
    id: &'a str,
    base: Timeframe,
    interval: &'a str,
    till: &'a str,
}

/// One request's turnstile: however many workers hold a page each, their starts are at least
/// `interval` apart, and the gap widens once ISS refuses one of them. Held by the callers of
/// [`Gate::pass`], never while a request is in flight.
pub(super) struct Gate {
    state: Mutex<GateState>,
    /// The gap a rate limit widens [`GateState::interval`] to.
    slow: Duration,
}

struct GateState {
    /// The earliest a page may start.
    next: Instant,
    interval: Duration,
}

impl Gate {
    pub(super) fn new(interval: Duration, slow: Duration) -> Self {
        Self {
            state: Mutex::new(GateState {
                next: Instant::now(),
                interval,
            }),
            slow,
        }
    }

    /// Takes the next start, sleeping until it is due.
    pub(super) fn pass(&self) {
        let wait = {
            let mut state = lock(&self.state);
            let now = Instant::now();
            let start = state.next.max(now);
            state.next = start + state.interval;
            start.saturating_duration_since(now)
        };
        // The lock is let go first: the next page takes its turn while this one waits.
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }

    /// From here on this request's pages start `slow` apart: ISS said it was asked too often.
    pub(super) fn slow(&self) {
        lock(&self.state).interval = self.slow;
    }
}

impl Pages<'_> {
    /// The base candles of one request, its 500-row pages read six at a time: each worker takes
    /// the next page index and asks for the rows `[index * 500, …)` of ISS's walk back.
    fn all(
        &self,
        requested: usize,
        pages: usize,
        cancel: Option<Cancel<'_>>,
    ) -> Result<Vec<Kline>, ProviderError> {
        check_cancel(cancel, DataSource::Moex)?;
        let gate = Gate::new(PAGE_INTERVAL, SLOW_INTERVAL);
        if pages == 1 {
            // The one page holds the whole request: its address stays what it always was, without
            // a `start` of zero.
            return self.fetch_page(&gate, None, requested, cancel);
        }
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        let workers = PARALLEL.min(pages);
        let gathered = std::thread::scope(|scope| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    let (next, failed) = (&next, &failed);
                    let gate = &gate;
                    scope.spawn(move || {
                        let mut done = Vec::with_capacity(pages.div_ceil(workers));
                        loop {
                            // One page's failure fails the answer: the others stop asking rather
                            // than spend requests on it. An abandoned request asks no further page.
                            if failed.load(Ordering::Relaxed)
                                || check_cancel(cancel, DataSource::Moex).is_err()
                            {
                                break;
                            }
                            let index = next.fetch_add(1, Ordering::Relaxed);
                            if index >= pages {
                                break;
                            }
                            let start = index * PAGING.page;
                            let limit = requested.saturating_sub(start).min(PAGING.page);
                            let page = self.fetch_page(gate, Some(start), limit, cancel);
                            if page.is_err() {
                                failed.store(true, Ordering::Relaxed);
                            }
                            done.push((index, page));
                        }
                        done
                    })
                })
                .collect();
            handles
                .into_iter()
                .map(|handle| handle.join())
                .collect::<Vec<_>>()
        });
        let mut done = Vec::new();
        for worker in gathered {
            match worker {
                Ok(page) => done.extend(page),
                // A panicking worker leaves the rest to finish and the answer failed.
                Err(_) => return Err(ProviderError::interrupted(DataSource::Moex)),
            }
        }
        check_cancel(cancel, DataSource::Moex)?;
        // The pages are answered in whatever order the workers took them: laid back out by index,
        // the first failed page is the error, whatever the others did.
        done.sort_by_key(|(index, _)| *index);
        let mut rows = Vec::new();
        for (_, page) in done {
            rows.extend(page?);
        }
        check_cancel(cancel, DataSource::Moex)?;
        Ok(rows)
    }

    /// One page, its start taken through the request's gate. A page ISS refused with a rate limit
    /// is asked once more: the other workers keep going meanwhile, and the rest of this request's
    /// pages are paced slower from here on. A second refusal fails the answer.
    fn fetch_page(
        &self,
        gate: &Gate,
        start: Option<usize>,
        limit: usize,
        cancel: Option<Cancel<'_>>,
    ) -> Result<Vec<Kline>, ProviderError> {
        check_cancel(cancel, DataSource::Moex)?;
        gate.pass();
        check_cancel(cancel, DataSource::Moex)?;
        let page = self.page(start, limit);
        check_cancel(cancel, DataSource::Moex)?;
        if page
            .as_ref()
            .err()
            .is_some_and(ProviderError::is_rate_limited)
        {
            gate.slow();
            check_cancel(cancel, DataSource::Moex)?;
            std::thread::sleep(RATE_LIMIT_PAUSE);
            check_cancel(cancel, DataSource::Moex)?;
            gate.pass();
            check_cancel(cancel, DataSource::Moex)?;
            let retried = self.page(start, limit);
            check_cancel(cancel, DataSource::Moex)?;
            return retried;
        }
        page
    }

    /// One page of base candles: the rows `[start, start + 500)` of ISS's walk back from `till`,
    /// the newest `limit` of them, oldest first.
    fn page(&self, start: Option<usize>, limit: usize) -> Result<Vec<Kline>, ProviderError> {
        let start = start.map_or_else(String::new, |start| format!("&start={start}"));
        // The six columns this venue reads. ISS answers eight by default, and `value` and `end`
        // are never read (`end` drifts on the forming bar), so they are not carried over the wire.
        let url = format!(
            "{ISS}/{}/securities/{}/candles.json?iss.meta=off&iss.only=candles&candles.columns=begin,open,close,high,low,volume&interval={}&iss.reverse=true&till={}{start}",
            Board::of(self.market).path(),
            encode_component(self.id),
            self.interval,
            self.till,
        );
        parse_candles(
            &self.moex.get(&url, MARKET_STATUSES)?,
            self.base,
            limit,
            None,
        )
    }
}

/// How many 500-row pages a request reads: `requested` rows back from its `till`, and for a span
/// no more than the window can hold — the pager used to stop at the window's start, and a
/// one-minute range has no reason to ask ten pages.
fn pages(requested: usize, base: Timeframe, span: Span) -> usize {
    let by_count = requested.div_ceil(PAGING.page);
    match span {
        Span::Latest(_) => by_count,
        Span::Between {
            start_ms, end_ms, ..
        } => {
            let window = (end_ms - start_ms).max(0) as u64;
            let step = base.nominal_ms().max(1) as u64;
            // One slot of slack: a bucket cut at either end, and a month's 31 days against the
            // nominal 30.
            let within = window.div_ceil(step) as usize + 1;
            by_count.min(within.div_ceil(PAGING.page))
        }
    }
}

/// The candles of `base` in an answer, the newest `limit` of those opening before `before`, oldest
/// first. The answer comes newest first; the stamps are moved onto the grid, a bar ISS stamped off
/// it (an auction or a session oddity) is left out, and only then is the page cut to `limit` — a
/// bar dropped here must not make a full page look like the end of the history.
pub(super) fn parse_candles(
    body: &str,
    base: Timeframe,
    limit: usize,
    before: Option<i64>,
) -> Result<Vec<Kline>, ProviderError> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let rows = table(body, "candles")?;
    let mut candles = Vec::new();
    for row in rows.rows() {
        let begin = rows.text(row, "begin").ok_or_else(|| {
            ProviderError::malformed(DataSource::Moex, "a candle without a begin")
        })?;
        let msk = parse_msk(begin).ok_or_else(|| {
            ProviderError::malformed(DataSource::Moex, format!("invalid candle time {begin:?}"))
        })?;
        let candle = parse_row(&rows, row, base, msk)?;
        // The grid is this app's, not ISS's: a bar that does not open where a bucket of this
        // length opens is no candle of it.
        if bucket_start_ms(base, candle.open_time) != candle.open_time {
            continue;
        }
        // The page ends before `before` by the bar's own open, which for a day, a week and a month
        // is the UTC midnight of the MSK date and not the MSK instant ISS stamps it with.
        if before.is_some_and(|before| candle.open_time >= before) {
            continue;
        }
        candles.push(candle);
    }
    // Newest first, as ISS wrote them, is what the limit keeps; the chart wants the oldest first.
    candles.sort_by_key(|candle| Reverse(candle.open_time));
    candles.truncate(limit);
    candles.reverse();
    Ok(candles)
}

fn parse_row(
    rows: &super::wire::Rows,
    row: &Value,
    base: Timeframe,
    msk: i64,
) -> Result<Kline, ProviderError> {
    let open_time = stamp(base, msk);
    let number = |column: &str| {
        rows.number(row, column).ok_or_else(|| {
            ProviderError::malformed(DataSource::Moex, format!("invalid candle {column}"))
        })
    };
    Ok(Kline {
        open_time,
        close_time: next_bucket_start_ms(base, open_time) - 1,
        open: number("open")?,
        close: number("close")?,
        high: number("high")?,
        low: number("low")?,
        // ISS writes the volume as a float, an index's is zero, and a bar it knows without a
        // volume is a bar without trades.
        volume: rows.number(row, "volume").unwrap_or(0.0),
    })
}

/// Where a candle stamped `msk` (the true instant of its `begin`) opens on this app's grid. A day,
/// a week and a month are stamped at 00:00 MSK and open at 00:00 UTC of that MSK date.
fn stamp(base: Timeframe, msk: i64) -> i64 {
    match base.unit() {
        TimeUnit::Day | TimeUnit::Week | TimeUnit::Month => {
            bucket_start_ms(base, msk + MSK_OFFSET_MS)
        }
        _ => msk,
    }
}
