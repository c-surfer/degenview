//! BCS's instrument list and the search over it. BCS has no search endpoint: `/instruments/by-type`
//! (paged, 100 a page) and `/instruments/by-tickers` hand over the board's instruments, and the app
//! searches the list. Until the download is filled in, a search answers nothing.

use super::Bcs;
use crate::error::ProviderError;
use crate::venue::search::{Found, SymbolSearch};
use serde::{Deserialize, Serialize};

/// The class MOEX's shares and funds trade in on BCS.
pub(crate) const SHARES_CLASS: &str = "TQBR";
/// The class FORTS futures trade in.
pub(crate) const FUTURES_CLASS: &str = "SPBFUT";

/// One instrument of BCS's catalog: what search needs of it and what a candle or a quote of it is
/// asked for. The fields are the lookup cache's, so their names and the namespace stay stable.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Asset {
    /// The ticker as BCS writes it (`SBER`, `SiZ6`): FORTS codes are case-sensitive.
    pub(crate) ticker: String,
    /// The class the instrument trades in: [`SHARES_CLASS`] or [`FUTURES_CLASS`].
    pub(crate) class_code: String,
    /// The name a hit is shown with (`Сбербанк`).
    pub(crate) name: String,
    /// The other names a query is matched against (`shortName`, `displayName`, the ISIN).
    pub(crate) alt_names: Vec<String>,
    pub(crate) kind: Kind,
}

/// What an instrument is: a share (or fund) of MOEX, or a FORTS future.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub(crate) enum Kind {
    Share,
    Future,
}

impl SymbolSearch for Bcs {
    fn search_tickers(&self, _query: &str) -> Result<Found, ProviderError> {
        // W2 downloads the catalog and searches it here.
        Ok(Found::none())
    }
}
