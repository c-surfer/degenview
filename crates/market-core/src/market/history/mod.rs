//! Older candles for a chart that is scrolled back toward the start of what it holds.
//!
//! A refresh brings the newest candles and adds them to what is held; scrolling back asks the
//! provider for the page before the oldest one held. The rules here are pure: when to ask, how long
//! to wait after a failure, and how pages and refreshes merge without a candle twice or out of
//! order. The workspace owns the request.

use crate::{DataSource, Kline, Timeframe};
use std::time::{Duration, Instant};

/// Candles asked for at once.
pub const PAGE: usize = 1_000;
/// The most candles any source is asked for at once ([`page`]).
pub const LARGEST_PAGE: usize = 5_000;
/// The most candles a chart keeps.
pub const MAX_CANDLES: usize = 100_000;
/// What a full series is cut back to, and where paging stops: a page asked for past it would be cut
/// again by the next refresh.
pub const FULL_CANDLES: usize = MAX_CANDLES - LARGEST_PAGE;
/// The newest candles a chart asks for when it first loads a native timeframe on a source whose
/// requests are fast and not spaced apart. Enough for a script's ordinary lookback without
/// paging: four times the old 500, and one or two provider requests for most native candles.
/// Only sources whose own page holds at least 1,000 bars (or a whole requested window) get it;
/// folded timeframes and paced or short-page sources keep [`REFRESH_CANDLES`]: a fold multiplies
/// the base candles by its `per_target` (22 one-minute bars for each 22-minute bar), and a short
/// page or paced source would spend many requests on a larger first load.
pub const INITIAL_CANDLES: u32 = 2_000;
/// The newest candles a refresh asks for. Kept apart from [`INITIAL_CANDLES`] so that a larger
/// first load never makes every poll ask for more: a cache patches the latest bars from the held
/// series with a short tail either way, and an older chart keeps what it already holds.
pub const REFRESH_CANDLES: u32 = 500;
/// How many candles a chart with a script on it pages back to by itself, without the user scrolling
/// there: the 5,000 bars TradingView's Basic plan runs a script over (a Basic account's 5m chart
/// of OKX BTC-USDC held 6,063, 21 days). A script keeps state across
/// days (sessions, last week's high, the crossovers of the last five days), and over the initial
/// 500-2,000 candles a chart first loads it draws less than it does there.
pub const SCRIPT_DEPTH: usize = 5_000;
/// Candles asked of `source` at once when scrolling back. A terminal on this computer answers
/// thousands of bars in the time a web provider takes for one request, so each page is five
/// times as long and scrolling back waits a fifth as often.
pub fn page(source: DataSource) -> usize {
    match source {
        DataSource::MetaTrader => LARGEST_PAGE,
        _ => PAGE,
    }
}

/// How long a failed request waits before the next one: scrolling must not hammer a provider.
pub const RETRY_AFTER: Duration = Duration::from_secs(15);

/// What a chart knows about the history behind its oldest candle.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct OlderHistory {
    /// A page has been merged.
    loaded: bool,
    /// The provider has nothing older.
    exhausted: bool,
    in_flight: bool,
    /// The series was rewritten while the request that is out was being answered.
    overtaken: bool,
    retry_at: Option<Instant>,
}

impl OlderHistory {
    /// Whether the chart should ask for a page now: the view is near the oldest candle held and
    /// nothing else is in the way.
    pub fn should_request(
        &self,
        supported: bool,
        near_oldest: bool,
        held: usize,
        now: Instant,
    ) -> bool {
        supported
            && near_oldest
            && !self.exhausted
            && !self.in_flight
            && held < FULL_CANDLES
            && self.retry_at.is_none_or(|at| now >= at)
    }

    /// Whether nothing has been asked of the provider yet for the candles held: the first page is
    /// worth fetching ahead of the user, so scrolling back finds it already there.
    pub fn untouched(&self) -> bool {
        !self.loaded && !self.exhausted && !self.in_flight && self.retry_at.is_none()
    }

    /// The chart already holds the full history window it would page back for: no automatic first
    /// page is fetched ahead of the user, while paging near the oldest candle still works.
    pub fn satisfied(&mut self) {
        self.loaded = true;
    }

    pub fn started(&mut self) {
        self.in_flight = true;
        self.overtaken = false;
    }

    /// What had been read of the past no longer holds, as when a series of the user's own is
    /// filled in backwards: what was its start may not be any more, and a page still on its way
    /// was read from what it was.
    pub fn rewritten(&mut self) {
        self.exhausted = false;
        self.overtaken = self.in_flight;
    }

    /// Whether a request is out.
    pub fn is_loading(&self) -> bool {
        self.in_flight
    }

    /// A page arrived. An empty one is the start of the provider's history.
    pub fn arrived(&mut self, added: usize) {
        self.arrived_batch(added, added == 0);
    }

    /// A batch of pages arrived: `added` candles were put in front, and `exhausted` says whether
    /// the provider has nothing older (an empty page ended the batch). A batch that applied some
    /// candles and then met the end of history both loads them and ends the history.
    pub fn arrived_batch(&mut self, added: usize, exhausted: bool) {
        self.in_flight = false;
        self.retry_at = None;
        if added == 0 {
            if !self.overtaken {
                self.exhausted = true;
            }
        } else {
            self.loaded = true;
            if exhausted && !self.overtaken {
                self.exhausted = true;
            }
        }
    }

    pub fn failed(&mut self, now: Instant) {
        self.in_flight = false;
        self.retry_at = Some(now + RETRY_AFTER);
    }

    /// Whether the last page failed and the next try is still waiting out [`RETRY_AFTER`].
    pub fn is_backing_off(&self, now: Instant) -> bool {
        self.retry_at.is_some_and(|at| now < at)
    }

    /// The last request failed and the next one is waiting its turn.
    pub fn has_failed(&self) -> bool {
        self.retry_at.is_some()
    }

    /// Someone asked for older history just now: a failure is not waited out for them.
    pub fn retry_now(&mut self) {
        self.retry_at = None;
    }

    /// The provider has said it has nothing older.
    pub fn is_exhausted(&self) -> bool {
        self.exhausted
    }

    /// A request was dropped (the market or timeframe changed under it).
    pub fn abandoned(&mut self) {
        self.in_flight = false;
    }
}

/// Whether a chart that runs scripts holds fewer candles than they are meant to run over.
pub fn short_for_scripts(runs_scripts: bool, held: usize) -> bool {
    runs_scripts && held < SCRIPT_DEPTH
}

/// Sources whose single newest request is cheap enough for [`INITIAL_CANDLES`]: an unpaced host
/// whose page holds at least 1,000 bars or a whole window. Providers with smaller pages (OKX
/// 300, Coinbase 290, Bitget 200, MEXC/Robinhood/MOEX 500), short Alpaca/MOEX/BCS windows and
/// unknown/custom sources keep [`REFRESH_CANDLES`] conservatively.
fn fast_initial_load(source: DataSource) -> bool {
    matches!(
        source,
        DataSource::Binance
            | DataSource::Bybit
            | DataSource::Gate
            | DataSource::KuCoin
            | DataSource::Bitstamp
            | DataSource::Bitvavo
            | DataSource::Bitpanda
            | DataSource::Hyperliquid
            | DataSource::Vci
            | DataSource::Biquote
    )
}

/// How many of the newest candles a chart asks for when it first loads `timeframe` of `source`.
/// A native timeframe of a fast source that does not space its requests apart gets
/// [`INITIAL_CANDLES`]; a folded timeframe (whose base candles are `per_target` times as many),
/// a paced source (whose requests wait for a scarce allowance, `paced`) and any other source keep
/// [`REFRESH_CANDLES`]. A source with no folding plan (a sampled line, a formula) keeps the
/// smaller count too, so nothing here can expand a multi-market request. `refresh_count` is the
/// separate limit every refresh uses.
pub fn initial_count(source: DataSource, timeframe: Timeframe, paced: bool) -> u32 {
    let native = source.plan(timeframe).is_some_and(|plan| plan.is_native());
    initial_count_for(source, native, paced)
}

/// [`initial_count`] when the caller already knows whether the market's plan is native (for
/// example a [`crate::VenueSymbol`] plan, which carries the market's own hours and natives).
pub fn initial_count_for(source: DataSource, native: bool, paced: bool) -> u32 {
    if native && !paced && fast_initial_load(source) {
        INITIAL_CANDLES
    } else {
        REFRESH_CANDLES
    }
}

/// How many of the newest candles a refresh asks for when `held` are on hand and `newest` is the
/// usual number: all of them where the whole series may have been rewritten.
pub fn refresh_count(source: DataSource, symbol: &str, held: usize, newest: u32) -> u32 {
    if source.restates_history(symbol) {
        newest.max(u32::try_from(held).unwrap_or(u32::MAX))
    } else {
        newest
    }
}

/// The open time before which a page is wanted: the oldest candle held.
pub fn page_end(held: &[Kline]) -> Option<i64> {
    held.first().map(|candle| candle.open_time)
}

/// Puts `page` in front of `held`, dropping what `held` already has and anything out of order.
/// Returns how many candles were added.
pub fn prepend(held: &mut Vec<Kline>, mut page: Vec<Kline>) -> usize {
    let Some(oldest) = page_end(held) else {
        let added = page.len();
        *held = page;
        return added;
    };
    page.sort_by_key(|candle| candle.open_time);
    page.dedup_by_key(|candle| candle.open_time);
    page.retain(|candle| candle.open_time < oldest);
    let added = page.len();
    if added > 0 {
        page.append(held);
        *held = page;
    }
    added
}

/// What a refresh leaves of a series.
#[derive(Debug, PartialEq)]
pub struct Refreshed {
    pub candles: Vec<Kline>,
    /// The candles held are gone, so what was learnt of the history behind them no longer holds.
    pub restarted: bool,
}

/// `held` brought up to date with `fresh`, a fetch of the newest candles of `source`.
///
/// The fetch says nothing about the candles before its first, so they stay: a series that dropped
/// one for each that opens would be another history on every new bar, and scripts would start over
/// on it. They stay only if the series has the candle the fetch begins with. Without it what lies
/// between is unknown (the computer slept, or a feed added a candle after an outage), so the series
/// starts again with the fetch. A fetch of nothing says nothing. A line chart is the window it was
/// asked for, with points that fall where the request put them: each answer replaces it. So it
/// does when the source has `rewritten` what was held, which only one that
/// [restates history](DataSource::restates_history) can; such a source is asked for as much as is
/// held ([`refresh_count`]).
pub fn refreshed(
    source: DataSource,
    held: &[Kline],
    mut fresh: Vec<Kline>,
    rewritten: bool,
) -> Refreshed {
    let kept = |candles| Refreshed {
        candles,
        restarted: false,
    };
    if source.is_line_chart() || rewritten {
        return kept(fresh);
    }
    let Some(first) = fresh.first().map(|candle| candle.open_time) else {
        return kept(held.to_vec());
    };
    let older = held.partition_point(|candle| candle.open_time < first);
    if older == 0 {
        return kept(fresh);
    }
    if held
        .get(older)
        .is_none_or(|candle| candle.open_time != first)
    {
        return Refreshed {
            candles: fresh,
            restarted: true,
        };
    }
    let mut candles = Vec::with_capacity(older + fresh.len());
    candles.extend_from_slice(&held[..older]);
    candles.append(&mut fresh);
    bound(&mut candles, FULL_CANDLES);
    kept(candles)
}

/// Cuts a series that new candles have taken more than a page past `depth` back to it, and says
/// whether it did. Cutting the front makes it another history, so a full series makes room for a
/// page of new candles at once rather than for each.
pub fn bound(candles: &mut Vec<Kline>, depth: usize) -> bool {
    let over = candles.len() > depth + PAGE;
    if over {
        candles.drain(..candles.len() - depth);
    }
    over
}

#[cfg(test)]
mod tests;
