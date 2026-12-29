//! MOEX (Moscow Exchange) through ISS, its public data gateway: candles of the shares that trade
//! on the TQBR board and of the indices of SNDX, the lists of those and the RTSI index board for
//! search, and watchlist prices. ISS needs no key.
//!
//! Its concerns are beside this file: `klines` (candles, six pages of `iss.reverse` + `start` in
//! flight at once), `catalog` (the boards' lists, the search over them and the market a SECID is),
//! `wire` (ISS's tables, the Moscow clock and what its statuses mean) and `quotes` (watchlist
//! prices, one request per board, with one fallback to the RTSI board for the indices SNDX does
//! not price).
//!
//! ISS publishes shares fifteen minutes late and indices current, answers an unknown market with
//! HTTP 200 and no rows, and takes one to three seconds a request. Nothing here asks it for the
//! same series twice in five minutes: shares are already fifteen minutes behind, so switching
//! timeframe within that time costs no request, and a `Latest` series is on the disk for those
//! five minutes (`klines::CANDLES_TTL`), so a relaunch costs none either.

mod catalog;
mod klines;
mod quotes;
#[cfg(test)]
mod tests;
mod wire;

use self::catalog::Asset;
use super::catalog::Catalog;
use super::ports::cache::CacheStore;
use super::ports::clock::Clock;
use super::ports::context::MarketContext;
use super::ports::http::Http;
use super::venue::Venue;
use super::venue::candles::Candles;
use super::venue::info::{Caching, OlderPages, VenueInfo};
use super::venue::quotes::QuoteSource;
use super::venue::search::{NamedAssets, SymbolSearch};
use degenview_market_core::{DataSource, Listing};
use std::sync::Arc;
use std::time::Duration;

pub struct Moex {
    http: Arc<dyn Http>,
    clock: Arc<dyn Clock>,
    /// The lookups kept between launches: the catalog, and the newest candles of a request
    /// (`klines::CANDLES_NAMESPACE`).
    cache: Arc<dyn CacheStore>,
    /// The shares and indices searches use, and the one place the market of an unlisted SECID is
    /// read from.
    catalog: Catalog<Asset>,
    /// The boards' market data held for a moment, so one quote round prices a whole board from one
    /// request.
    boards: quotes::Boards,
}

impl Moex {
    pub fn new(context: &MarketContext) -> Self {
        Self {
            http: context.http.clone(),
            clock: context.clock.clone(),
            cache: context.cache.clone(),
            catalog: Catalog::new(Listing::spot(DataSource::Moex), "catalog_moex_v2", context),
            boards: quotes::Boards::default(),
        }
    }
}

static INFO: VenueInfo = VenueInfo {
    id: DataSource::Moex,
    // ISS publishes shares fifteen minutes late (indices are current) and a page takes seconds to
    // arrive, so a series is held for five minutes: a redraw, a second chart of the market, a
    // picker's preview or a switch of timeframe must not each cost a two-second request, and a
    // series that is fifteen minutes behind loses nothing by being at most five minutes older.
    caching: Caching::Always(Duration::from_secs(300)),
    // The past is settled on ISS: an older page may be served again.
    older_pages: OlderPages::Reuse,
    // ISS documents a limit of one to five requests a second per address: the pages of each
    // request are spaced by `klines::Gate`, so no lane of its own is needed here.
    pace: None,
};

impl Venue for Moex {
    fn info(&self) -> &'static VenueInfo {
        &INFO
    }

    fn candles(&self) -> Candles<'_> {
        Candles::Ranged(self)
    }

    fn search(&self) -> &dyn SymbolSearch {
        self
    }

    fn asset_names(&self) -> Option<&dyn NamedAssets> {
        Some(self)
    }

    fn quotes(&self) -> Option<&dyn QuoteSource> {
        Some(self)
    }
}
