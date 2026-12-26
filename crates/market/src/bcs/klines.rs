//! BCS's candles: `GET /api/v1/candles-chart` takes `classCode`, `ticker`, `startDate`, `endDate`
//! and `timeFrame` (`M1` … `MN`) and answers at most 1,440 bars.
//!
//! The endpoint answers a *window*, not a count, and its limit is a number of bars, so a request is
//! measured in slots: `[end - 1440 × timeFrame, end)`. A live token confirms the documented limit
//! (1,441 bars is a 400), so a window holds at most 1,440 slots. A market is shut at night and at
//! weekends, though, and about two fifths of a week's slots hold no bar (a share trades its main and
//! evening sessions on five days of seven). A `Latest` request therefore reads the window it was
//! asked for first and, when that comes back short, walks further back in whole windows until it
//! has the bars it was asked for or has looked back four days (a long weekend and a holiday).
//! Without that walk, a one-minute chart opened on a Monday morning would ask for the hours before
//! the open and draw nothing. A `Between` request is bounded by its own range: its windows stop at
//! the start it names.
//!
//! A bar is stamped at its opening, and closes a millisecond before the next bucket opens, as every
//! candle of the app does ([`degenview_market_core::market::bucket`]). Intraday stamps are UTC as
//! they are; a day, a week and a month are stamped at 00:00 Moscow (a live `D` is
//! `2026-12-10T21:00:00Z`, its Monday `W` is `2026-12-06T21:00:00Z`, its `MN` is
//! `2026-11-30T21:00:00Z`), and are moved to 00:00 UTC of that Moscow calendar date, because the app
//! cuts every bucket on the UTC grid ([`stamp`]), and the window they are asked in moves the same
//! three hours back on both ends, since the server cuts a bar on the stamp it writes and not on the
//! opening the app draws. A bar whose `time` is still off the grid (an auction or a session oddity)
//! keeps its own length instead. Bars arrive newest first — the answer
//! to a two-hour window begins at 07:53 and ends at 05:53 — so they are sorted and de-duplicated by
//! their opening, and the ones that open outside the window asked for are dropped.
//!
//! A bar's `volume` is the turnover in roubles, not a count of shares (BCS's own chart shows it so,
//! and the socket's candles carry the same figure); the app draws it as the market's volume and
//! never as a trade count.
//!
//! The candles of a `Latest` request are also written to the disk cache for twenty seconds: a
//! redraw, a second chart of the same market, or a relaunch inside that time is drawn without a
//! request. A forced request ([`Refresh::Forced`]) reads past it, so a bar that just closed is
//! asked for now. A `Between` request is never cached: it is a page of history older than the
//! newest, asked for once and rarely again.

use super::Bcs;
use super::wire::{self, Api};
use crate::candles::{normalize, plan};
use crate::error::{ErrorKind, ProviderError};
use crate::venue::candles::{Cancel, CandleRequest, CandleSource, Refresh, Span, check_cancel};
use crate::venue::ticker::number;
use degenview_market_core::calendar::parse_iso8601;
use degenview_market_core::market::bucket::{FoldPlan, bucket_start_ms, next_bucket_start_ms};
use degenview_market_core::{DataSource, Kline, TimeUnit, Timeframe};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::time::Duration;

/// The most bars one request holds, as the endpoint enforces it (measured with a live token).
const REQUEST_REACH: usize = wire::BARS_PER_REQUEST;

/// The most requests one fetch makes: the five thousand bars a request reaches, a request's worth
/// at a time, and the gaps of a shut market walked over between them.
const PAGE_WINDOWS: usize = 8;

/// Moscow is UTC+3 all year, no daylight saving since 2014: a day, a week and a month are stamped
/// 00:00 MSK, three hours before the 00:00 UTC the app opens the same bucket at.
const MSK_OFFSET_MS: i64 = 3 * 3_600_000;
/// How much wider than the three-hour shift a day's, a week's and a month's window is asked for, so
/// that a bar exactly on the boundary is nobody's to drop.
const GRACE_MS: i64 = 1_000;

/// How many slots a fetch may read to find the bars it was asked for: three times the bars asked
/// for (a market holds about two fifths of a week's slots), and never less than four days' worth of
/// an intraday length — a weekend and a holiday, which keeps a Monday morning's chart on Friday's
/// bars.
const LOOKBACK: usize = 3;
const DAY_MS: i64 = 86_400_000;
const MIN_LOOKBACK_MS: i64 = 4 * DAY_MS;

/// Where a finished `Latest` series is kept on the disk, and for how long: twenty seconds, as long
/// as the venue holds its own series in memory ([`super::INFO`]), which is what keeps the newest
/// bar honest. The forming bar comes over the socket, so only a redraw of closed history waits for
/// it: fifty series at twenty seconds are 2.5 requests a second, inside the app's three hundred
/// millisecond gap, where ten seconds of freshness would ask for five.
const CANDLES_NAMESPACE: &str = "bcs_candles_v1";
const CANDLES_TTL: Duration = Duration::from_secs(20);

/// The disk key of a `Latest` request: the ticker, the length and the count. A chart asking for
/// more candles than the cached answer holds is a different key, so a short series never answers a
/// longer request.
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

impl CandleSource for Bcs {
    fn request_reach(&self) -> Option<usize> {
        Some(REQUEST_REACH)
    }

    fn fetch_candles(&self, request: &CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError> {
        let cancel = request.cancel;
        check_cancel(cancel, DataSource::Bcs)?;
        // A length BCS cannot fold to is refused here, before a token is read or a request made.
        let plan = plan(DataSource::Bcs, request.timeframe)?;
        // A finished "newest" series is read from the disk first: the same count of the same length
        // of the same ticker, answered inside twenty seconds, is the same answer. A forced request
        // reads past it: a chart asking at a bar's close wants the bar now, not in twenty seconds.
        let key = match request.span {
            Span::Latest(count) => {
                Some(cache_key(request.symbol.as_str(), request.timeframe, count))
            }
            Span::Between { .. } => None,
        };
        if request.refresh == Refresh::Cached
            && let Some(hit) = key.as_ref().and_then(|key| {
                self.cache
                    .get::<Vec<StoredCandle>>(CANDLES_NAMESPACE, key, CANDLES_TTL)
                    .filter(|hit| hit.fresh)
            })
        {
            return Ok(hit.value.into_iter().map(Kline::from).collect());
        }
        // The base candles to ask for as the fold plan counts them, at most what a fetch reaches.
        // [`wire::MAX_BARS`] counts *base* bars, so a length BCS has no bar of gets fewer candles
        // of its own: a 3m chart of 5,000 asks 5,000 minute bars and draws about 1,667.
        let requested = plan.base_count(request.span.count()).min(wire::MAX_BARS);
        if requested == 0 {
            return Ok(Vec::new());
        }
        let end_ms = match request.span {
            // The close of the bar forming now, on the base length's grid: the window holds whole
            // slots, so a request for 1,440 bars is one request and not 1,439 bars and a second.
            Span::Latest(_) => next_bucket_start_ms(plan.base(), self.clock.now_ms()),
            Span::Between { end_ms, .. } => end_ms,
        };
        let floor = match request.span {
            Span::Latest(_) => None,
            Span::Between { start_ms, .. } => Some(start_ms),
        };
        let rows = self.bars(
            request.symbol.as_str(),
            plan,
            requested,
            end_ms,
            floor,
            cancel,
        )?;
        check_cancel(cancel, DataSource::Bcs)?;
        let candles = match request.span {
            Span::Latest(count) => plan.shape(rows, requested, count),
            Span::Between { start_ms, max, .. } => plan.shape_since(rows, requested, start_ms, max),
        };
        check_cancel(cancel, DataSource::Bcs)?;
        // A chart with no bar to draw says so; a page of history that holds none is a page of
        // history, and the app decides what a series that ends there means. A failed request never
        // reaches here.
        if candles.is_empty() && matches!(request.span, Span::Latest(_)) {
            return Err(ProviderError::new(DataSource::Bcs, ErrorKind::NoData));
        }
        // A `Latest` series is kept for the next launch or window. An empty one is not.
        if let Some(key) = key.as_ref()
            && !candles.is_empty()
        {
            let stored: Vec<StoredCandle> = candles.iter().map(StoredCandle::from).collect();
            self.cache.put(CANDLES_NAMESPACE, key, &stored);
        }
        Ok(candles)
    }
}

impl Bcs {
    /// The base candles `requested` at most, the newest opening before `end_ms`, oldest first:
    /// windows of slots read back from `end_ms`, no further back than `floor` when the request
    /// names one, nor further than [`lookback_ms`] otherwise.
    #[allow(clippy::too_many_arguments)]
    fn bars(
        &self,
        ticker: &str,
        plan: FoldPlan,
        requested: usize,
        end_ms: i64,
        floor: Option<i64>,
        cancel: Option<Cancel<'_>>,
    ) -> Result<Vec<Kline>, ProviderError> {
        check_cancel(cancel, DataSource::Bcs)?;
        let base = plan.base();
        let frame_name = wire::time_frame(base)
            .ok_or_else(|| ProviderError::unsupported(DataSource::Bcs, base))?;
        let token = self.token()?;
        check_cancel(cancel, DataSource::Bcs)?;
        let api = Api::new(self.http.clone());
        let class_code = self.class_code(ticker);
        let frame = base.nominal_ms().max(1);
        let lowest = floor.unwrap_or_else(|| end_ms.saturating_sub(lookback_ms(base, requested)));
        let mut end = end_ms;
        let mut rows: Vec<Kline> = Vec::new();
        let mut windows = 0;
        // A day, a week and a month are cut on their own grid and asked for in Moscow time; an
        // intraday window is exact UTC.
        let daily = matches!(
            base.unit(),
            TimeUnit::Day | TimeUnit::Week | TimeUnit::Month
        );
        while rows.len() < requested && end > lowest && windows < PAGE_WINDOWS {
            check_cancel(cancel, DataSource::Bcs)?;
            // The first window is exactly what was asked for; once a night or a weekend leaves it
            // short, the next ones read a whole request, so a shut market costs a handful of
            // requests and not a walk of one-minute windows.
            let slots = (if windows == 0 {
                requested - rows.len()
            } else {
                REQUEST_REACH
            })
            .min(REQUEST_REACH) as i64;
            let start = end.saturating_sub(slots.saturating_mul(frame));
            // A month is 30 days nominally and a 31-day month runs past it, so a day, a week and
            // a month begin where their bucket does; an intraday window stays exact, so that it
            // never holds a bar more than the request limit.
            let start = if daily {
                bucket_start_ms(base, start)
            } else {
                start
            }
            .max(lowest);
            if start >= end {
                break;
            }
            // A day, a week and a month are cut by the server on the bar's own Moscow stamp
            // (`2026-12-10T21:00:00Z` for the 11th), which is three hours before the 00:00 UTC
            // the app opens it at: the window asked for moves those three hours back on both
            // ends, and a second wider each way, so that a bar on the boundary is never the
            // server's to drop. What comes back is kept by its UTC opening, [`parse_candles`].
            let (asked_start, asked_end) = if daily {
                (
                    start - MSK_OFFSET_MS - GRACE_MS,
                    end - MSK_OFFSET_MS + GRACE_MS,
                )
            } else {
                (start, end)
            };
            let body = api.candles(
                &token,
                &class_code,
                ticker,
                asked_start,
                asked_end,
                frame_name,
            )?;
            check_cancel(cancel, DataSource::Bcs)?;
            let mut batch = parse_candles(&body, base)?;
            batch.retain(|candle| candle.open_time >= start && candle.open_time < end);
            windows += 1;
            end = start;
            rows.extend(batch);
        }
        check_cancel(cancel, DataSource::Bcs)?;
        // Newest first or in any order: one row per opening, oldest first, and the newest asked for.
        let mut candles = normalize(rows);
        let excess = candles.len().saturating_sub(requested);
        candles.drain(..excess);
        check_cancel(cancel, DataSource::Bcs)?;
        Ok(candles)
    }
}

/// How far before `end_ms` a `Latest` request may look for its bars: three times the slots the bars
/// take, and never less than four days — a weekend and a holiday. A day, a week and a month are
/// shut then too: a one-day chart opened on a Sunday or a Monday finds Friday's bar, not `NoData`.
fn lookback_ms(base: Timeframe, requested: usize) -> i64 {
    (requested as i64)
        .saturating_mul(base.nominal_ms().max(1))
        .saturating_mul(LOOKBACK as i64)
        .max(MIN_LOOKBACK_MS)
        .min(PAGE_WINDOWS as i64 * REQUEST_REACH as i64 * base.nominal_ms().max(1))
}

/// The `bars` of a `/candles-chart` answer, of length `base`, oldest first. A bar is stamped at its
/// opening (moved onto this app's grid by [`stamp`]) and closes a millisecond before the next bucket
/// opens; a stamp still off the grid keeps the bar's own length.
fn parse_candles(body: &str, base: Timeframe) -> Result<Vec<Kline>, ProviderError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| ProviderError::malformed(DataSource::Bcs, error))?;
    let bars = value
        .get("bars")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::malformed(DataSource::Bcs, "no bars in the answer"))?;
    let frame = base.nominal_ms().max(1);
    let mut candles = Vec::with_capacity(bars.len());
    for bar in bars {
        let time = bar
            .get("time")
            .and_then(Value::as_str)
            .ok_or_else(|| ProviderError::malformed(DataSource::Bcs, "a candle without a time"))?;
        let instant = parse_iso8601(time).ok_or_else(|| {
            ProviderError::malformed(DataSource::Bcs, format!("invalid candle time {time:?}"))
        })?;
        let open_time = stamp(base, instant);
        let field = |name: &str| {
            number(bar.get(name)).ok_or_else(|| {
                ProviderError::malformed(DataSource::Bcs, format!("invalid candle {name}"))
            })
        };
        let close_time = if bucket_start_ms(base, open_time) == open_time {
            next_bucket_start_ms(base, open_time) - 1
        } else {
            open_time + frame - 1
        };
        candles.push(Kline {
            open_time,
            close_time,
            open: field("open")?,
            high: field("high")?,
            low: field("low")?,
            close: field("close")?,
            // BCS's turnover in roubles; a bar it knows without one is a bar without trades.
            volume: number(bar.get("volume")).unwrap_or(0.0),
        });
    }
    Ok(candles)
}

/// Where a bar stamped `instant` opens on this app's grid. A day, a week and a month are stamped at
/// 00:00 MSK and open at 00:00 UTC of that MSK calendar date; an intraday bar is the instant it
/// says.
fn stamp(base: Timeframe, instant: i64) -> i64 {
    match base.unit() {
        TimeUnit::Day | TimeUnit::Week | TimeUnit::Month => {
            bucket_start_ms(base, instant + MSK_OFFSET_MS)
        }
        _ => instant,
    }
}
