//! BCS Trade API (БКС Мир инвестиций): MOEX's shares and funds on the `TQBR` board and its FORTS
//! futures on `SPBFUT`, real time. The user saves the refresh token from their BCS account, the app
//! exchanges it for an access token (24 hours, rotated refresh token) and hands the access token to
//! the venue through [`Credentials::bcs`](crate::ports::credentials::Credentials::bcs); every HTTP
//! request and the `market-data/ws` handshake carry it as `Authorization: Bearer`.
//!
//! The venue spans two transports: REST (`wire`, `klines`, `catalog`, `quotes`) and the market data
//! socket (`candle_stream`, `quote_stream`). This build lays them out: the endpoints, the catalog
//! and the sockets are filled by the next workers.
//!
//! A market is a `(ticker, classCode)` pair on BCS — `SBER` on `TQBR`, `SiZ6` on `SPBFUT` — so
//! [`Bcs::class_code`] is what every request and subscription starts from.

// A skeleton: `wire`'s endpoints, the catalog and the sockets are filled by the next workers, so
// some of what is declared here has no caller yet.
#![allow(dead_code)]

mod candle_stream;
mod catalog;
mod klines;
mod quote_stream;
mod quotes;
#[cfg(test)]
mod tests;
mod wire;

use self::catalog::Asset;
use self::quotes::Quotes;
use super::catalog::Catalog;
use super::ports::cache::CacheStore;
use super::ports::clock::Clock;
use super::ports::context::MarketContext;
use super::ports::credentials::Credentials;
use super::ports::http::{Http, Pace};
use super::venue::Venue;
use super::venue::candles::Candles;
use super::venue::info::{Caching, VenueInfo};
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
    /// The last quote round's snapshot of the book, so one round prices a whole watchlist from one
    /// request (see `quotes`).
    quotes: Quotes,
}

impl Bcs {
    pub fn new(context: &MarketContext) -> Self {
        Self {
            credentials: context.credentials.clone(),
            http: context.http.clone(),
            clock: context.clock.clone(),
            cache: context.cache.clone(),
            catalog: Catalog::new(Listing::spot(DataSource::Bcs), "catalog_bcs_v1", context),
            quotes: Quotes::default(),
        }
    }

    /// Settings ▸ BCS ▸ Test Connection. A missing token is said before anything is asked; the
    /// cheapest read-only request that proves the token works is W2's, so a saved token answers
    /// `Ok` for now.
    pub fn test_connection(&self) -> Result<(), ProviderError> {
        self.token()?;
        Ok(())
    }

    /// The `classCode` a request for `symbol` names: the catalog's own when it knows the ticker,
    /// else the ticker's shape — MOEX's shares and funds trade on `TQBR`, a FORTS contract on
    /// `SPBFUT` ([`DataSource::syminfo_kind`](degenview_market_core::DataSource::syminfo_kind)).
    /// The catalog is only peeked at (memory or the lookup cache), never downloaded: a chart or a
    /// quote round must not wait on a list.
    pub(crate) fn class_code(&self, symbol: &str) -> String {
        let ticker = symbol.trim();
        if let Some(assets) = self.catalog.peek()
            && let Some(asset) = assets.iter().find(|asset| asset.ticker == ticker)
        {
            return asset.class_code.clone();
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
    // BCS answers real time, one request at a time, at ten requests a second for the account.
    // A chart polls REST every five seconds and its forming candle comes from the socket, so a
    // series is held ten seconds: a redraw or a second chart of the market costs no request, and
    // the HTTP load is halved without drawing anything stale.
    caching: Caching::Always(Duration::from_secs(10)),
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

    fn candle_stream(&self) -> Option<&dyn CandleStream> {
        Some(self)
    }

    fn quote_stream(&self) -> Option<&dyn QuoteStream> {
        Some(self)
    }
}
