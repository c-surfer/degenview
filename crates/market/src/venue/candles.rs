//! A venue's candles: one call, for the newest ones or for a span of time.

use crate::error::{ErrorKind, ProviderError};
use degenview_market_core::{Kline, Listing, Timeframe, VenueSymbol};
use std::fmt;

/// Whether a request has been abandoned before its answer was whole: the chart's market,
/// timeframe or visibility moved on, or a newer fetch replaced its job. Providers check it
/// between requests — HTTP pages, windows and follow-up reads — so an abandoned fetch stops
/// rather than spending its remaining pages, and its answer is never kept or drawn.
#[derive(Clone, Copy)]
pub struct Cancel<'a> {
    cancelled: &'a (dyn Fn() -> bool + Sync),
}

impl<'a> Cancel<'a> {
    /// A cancel check backed by `cancelled`: true once the request is abandoned.
    pub fn new(cancelled: &'a (dyn Fn() -> bool + Sync)) -> Self {
        Self { cancelled }
    }

    /// Whether the request was abandoned.
    pub fn cancelled(&self) -> bool {
        (self.cancelled)()
    }
}

impl fmt::Debug for Cancel<'_> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("Cancel")
    }
}

/// `Ok` unless `cancel` says the request was abandoned; then the answer is
/// [`ProviderError::interrupted`] for `venue`.
pub fn check_cancel(
    cancel: Option<Cancel<'_>>,
    venue: impl Into<Listing>,
) -> Result<(), ProviderError> {
    if cancel.is_some_and(|cancel| cancel.cancelled()) {
        return Err(ProviderError::interrupted(venue));
    }
    Ok(())
}

/// Candles a refresh asks for when it only needs the end of a held series. Four is at least two
/// whole buckets of a folded interval, so the oldest (cut by the request) can be dropped. A venue
/// answers them in one request, whatever the interval it folds from (its tests hold it to that),
/// unless its history leaves out the forming candle: Robinhood reads finer rows beside it.
pub const TAIL_LIMIT: u32 = 4;

/// Which candles of a market are asked for.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Span {
    /// The newest `count`.
    Latest(usize),
    /// Those that open in `[start_ms, end_ms)`, the newest `max` of them if there are more: a
    /// page of history older than what is held starts at the beginning of time. `start_ms` is
    /// before 1970 where a chart is (an index's history begins in 1927), so a venue whose API takes
    /// no such time asks from 0.
    Between {
        start_ms: i64,
        end_ms: i64,
        max: usize,
    },
}

impl Span {
    /// The most candles the span holds.
    pub fn count(self) -> usize {
        match self {
            Self::Latest(count) => count,
            Self::Between { max, .. } => max,
        }
    }
}

/// Whether a request may be answered from a series a cache holds, or must be put to the provider.
///
/// A refresh is normally served from what is held ([`Self::Cached`]): the ordinary poll rides on
/// the freshness a source pins to its series. [`Self::Forced`] is the exception a chart asks for
/// once at a candle's close, so that the venue's own final figures of the bar that just closed
/// land at the close instead of a cache period later. It skips every read a cache would answer
/// from, and what comes back takes the place of what was held, as any other answer does.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum Refresh {
    /// Answered from a held series while it is fresh.
    #[default]
    Cached,
    /// Puts the request to the provider: no cache is read for it.
    Forced,
}

/// What a venue is asked for: candles of `timeframe` of one market.
#[derive(Clone, Copy, Debug)]
pub struct CandleRequest<'a> {
    pub symbol: &'a VenueSymbol,
    pub timeframe: Timeframe,
    pub span: Span,
    /// Whether a held series may answer it (see [`Refresh`]).
    pub refresh: Refresh,
    /// Whether the work was abandoned (see [`Cancel`]).
    pub cancel: Option<Cancel<'a>>,
}

impl<'a> CandleRequest<'a> {
    /// The newest `count` candles.
    pub fn latest(symbol: &'a VenueSymbol, timeframe: Timeframe, count: usize) -> Self {
        Self {
            symbol,
            timeframe,
            span: Span::Latest(count),
            refresh: Refresh::Cached,
            cancel: None,
        }
    }

    /// The same request, put to the provider rather than answered from a held series.
    pub fn refreshed(self, refresh: Refresh) -> Self {
        Self { refresh, ..self }
    }

    /// The same request, abandoned as soon as `cancel` says so.
    pub fn with_cancel(mut self, cancel: Option<Cancel<'a>>) -> Self {
        self.cancel = cancel;
        self
    }

    /// Whether the request was abandoned.
    pub fn is_cancelled(&self) -> bool {
        self.cancel.is_some_and(|cancel| cancel.cancelled())
    }

    /// The newest `max` candles that open in `[start_ms, end_ms)`.
    pub fn between(
        symbol: &'a VenueSymbol,
        timeframe: Timeframe,
        start_ms: i64,
        end_ms: i64,
        max: usize,
    ) -> Self {
        Self {
            symbol,
            timeframe,
            span: Span::Between {
                start_ms,
                end_ms,
                max,
            },
            refresh: Refresh::Cached,
            cancel: None,
        }
    }
}

/// A venue that serves any span: the newest candles, older pages and a time range.
pub trait CandleSource: Send + Sync {
    /// The candles `request` names, oldest first.
    fn fetch_candles(&self, request: &CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError>;

    /// The most candles of one of the venue's own lengths one request reaches back to, however
    /// many it asks for: `usize::MAX` where it pages to any count. None where that is not one
    /// number (the venue serves a window of its own). Whoever puts the answers of two requests
    /// together stays within it, so as never to hold what one request would not give.
    fn request_reach(&self) -> Option<usize> {
        None
    }

    /// Whether the venue keeps only a rolling window of history, so a short or empty page ends
    /// what can be read without saying where the market began (`HistoryStart::Rolling` and
    /// `HistoryStart::RollingWindow`). Such a page never proves the start of history.
    fn rolling_history(&self) -> bool {
        false
    }
}

/// A venue that keeps the candles it downloads for good (`ports::archive`) and can answer from
/// them alone. A glance (a sparkline, the symbol picker's preview) asks this, so that resting on a
/// market never spends a rationed plan's requests: what is not kept yet is `ErrorKind::NoData`.
pub trait KeptCandles: Send + Sync {
    /// The kept candles `request` names, oldest first, without asking the provider.
    fn kept_candles(&self, request: &CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError>;
}

/// A venue that serves the newest candles only (a price line it samples itself), so that it has
/// no time range to be asked for and takes none.
pub trait NewestCandles: Send + Sync {
    /// The newest `count` candles of `symbol`, oldest first.
    fn fetch_newest(
        &self,
        symbol: &VenueSymbol,
        timeframe: Timeframe,
        count: usize,
    ) -> Result<Vec<Kline>, ProviderError>;
}

/// How a venue serves candles. A venue that has no time range is never asked for one and nothing
/// pages back from it: that is read from which of the two it offers.
#[derive(Clone, Copy)]
pub enum Candles<'a> {
    /// Only the newest candles.
    Newest(&'a dyn NewestCandles),
    /// The newest, older pages and a time range.
    Ranged(&'a dyn CandleSource),
}

impl Candles<'_> {
    /// Whether a time range can be asked of the venue.
    pub fn serves_ranges(&self) -> bool {
        matches!(self, Self::Ranged(_))
    }

    /// Whether a short or empty page of the venue only marks the edge of a rolling history,
    /// not where the market began.
    pub fn rolling_history(&self) -> bool {
        match self {
            Self::Ranged(source) => source.rolling_history(),
            Self::Newest(_) => false,
        }
    }

    /// The candles `request` names, oldest first; `ErrorKind::NoTimeRange` for a time range asked
    /// of a venue that serves the newest only.
    pub fn fetch(&self, request: &CandleRequest<'_>) -> Result<Vec<Kline>, ProviderError> {
        let source = request.symbol.source();
        check_cancel(request.cancel, source)?;
        let result = match (self, request.span) {
            (Self::Ranged(source), _) => source.fetch_candles(request),
            (Self::Newest(source), Span::Latest(count)) => {
                source.fetch_newest(request.symbol, request.timeframe, count)
            }
            (Self::Newest(_), Span::Between { .. }) => Err(ProviderError::new(
                request.symbol.source(),
                ErrorKind::NoTimeRange,
            )),
        };
        check_cancel(request.cancel, source)?;
        result
    }
}
