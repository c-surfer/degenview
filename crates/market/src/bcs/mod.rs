//! BCS Trade API (БКС Мир инвестиций): MOEX's shares and funds on the `TQBR` board and its FORTS
//! futures on `SPBFUT`, real time. The user saves the refresh token from their BCS account, the app
//! exchanges it for an access token (24 hours, rotated refresh token) and hands the access token to
//! the venue through [`Credentials::bcs`](crate::ports::credentials::Credentials::bcs); every HTTP
//! request and the `market-data/ws` handshake carry it as `Authorization: Bearer`.
//!
//! The venue spans two transports: REST (`wire`, `klines`, `catalog`, `quotes`) and the market data
//! socket (`candle_stream`, `quote_stream`).
//!
//! A market is a `(ticker, classCode)` pair on BCS — `SBER` on `TQBR`, `SiZ6` on `SPBFUT` — so
//! [`Bcs::class_code`] is what every request and subscription starts from.

mod candle_stream;
mod catalog;
mod klines;
mod quote_stream;
mod quotes;
#[cfg(test)]
mod tests;
mod wire;

use self::catalog::Asset;
use super::catalog::Catalog;
use super::ports::cache::CacheStore;
use super::ports::clock::Clock;
use super::ports::context::MarketContext;
use super::ports::credentials::Credentials;
use super::ports::http::{Http, Pace};
use super::venue::Venue;
use super::venue::candles::Candles;
use super::venue::info::{Caching, OlderPages, VenueInfo};
use super::venue::quotes::QuoteSource;
use super::venue::search::SymbolSearch;
use super::venue::streams::{CandleStream, QuoteStream};
use crate::error::ProviderError;
use degenview_market_core::{DataSource, Listing};
use std::sync::Arc;
use std::time::Duration;

pub struct Bcs {
    credentials: Arc<dyn Credentials>,
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    cache: Arc<dyn CacheStore>,
    /// The tickers and their classes, searched locally once downloaded (`catalog`).
    catalog: Catalog<Asset>,
}

impl Bcs {
    pub fn new(context: &MarketContext) -> Self {
        Self {
            credentials: context.credentials.clone(),
            http: context.http.clone(),
            clock: context.clock.clone(),
            cache: context.cache.clone(),
            catalog: Catalog::new(Listing::spot(DataSource::Bcs), "catalog_bcs_v1", context),
        }
    }

    /// Settings ▸ BCS ▸ Test Connection. A missing token is said before anything is asked; a saved
    /// one is proved by the cheapest read-only request BCS has, one instrument of the catalog.
    pub fn test_connection(&self) -> Result<(), ProviderError> {
        let token = self.token()?;
        wire::Api::new(self.http.clone()).probe(&token).map(|_| ())
    }

    /// The `classCode` a request for `symbol` names: the catalog's own when it knows the ticker,
    /// else the ticker's shape — MOEX's shares and funds trade on `TQBR`, a FORTS contract on
    /// `SPBFUT` ([`DataSource::syminfo_kind`](degenview_market_core::DataSource::syminfo_kind)).
    /// The catalog is only peeked at (memory or the lookup cache), never downloaded: a chart or a
    /// quote round must not wait on a list.
    pub(crate) fn class_code(&self, symbol: &str) -> String {
        let ticker = symbol.trim();
        if let Some(class_code) = self.class_code_of(ticker) {
            return class_code;
        }
        if DataSource::Bcs.syminfo_kind(ticker) == "futures" {
            catalog::FUTURES_CLASS.to_owned()
        } else {
            catalog::SHARES_CLASS.to_owned()
        }
    }
}

static INFO: VenueInfo = VenueInfo {
    id: DataSource::Bcs,
    // BCS allows ten requests a second for the account and the app waits three hundred
    // milliseconds between requests (`service::net::rate_limit::bcs`), so a workspace of many
    // panes must ask for far fewer. Fifty distinct series at twenty seconds of freshness are 2.5
    // requests a second, which fits that gap; at ten seconds they would need five. A redraw or a
    // second chart of the market costs no request at all. Only closed history redraws slower: the
    // bar forming now still arrives over the socket.
    caching: Caching::Always(Duration::from_secs(20)),
    // The past is settled on BCS, as on MOEX ISS: an older page may be served again.
    older_pages: OlderPages::Reuse,
    pace: Some(Pace::Bcs),
};

impl Venue for Bcs {
    fn info(&self) -> &'static VenueInfo {
        &INFO
    }

    fn candles(&self) -> Candles<'_> {
        Candles::Ranged(self)
    }

    fn search(&self) -> &dyn SymbolSearch {
        self
    }

    fn quotes(&self) -> Option<&dyn QuoteSource> {
        Some(self)
    }

    /// No token, no socket: a handshake without one is answered 401 and the feed would reconnect
    /// for ever, so a keyless BCS offers no stream and a chart polls the REST history (which says
    /// the key is missing) until Settings ▸ BCS signs in.
    fn candle_stream(&self) -> Option<&dyn CandleStream> {
        self.signed_in().then_some(self as &dyn CandleStream)
    }

    fn quote_stream(&self) -> Option<&dyn QuoteStream> {
        self.signed_in().then_some(self as &dyn QuoteStream)
    }
}
