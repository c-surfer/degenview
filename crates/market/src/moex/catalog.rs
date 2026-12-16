//! MOEX's lists and the search over them: the shares that trade on the TQBR board (`STATUS` `A`;
//! `N` is a security that does not trade today) and the indices, which ISS splits over two boards:
//! SNDX holds most of them and the RTSI board the rest (`RTSI`, `MOEXBC`), with a few hundred more
//! indices beside them. Only the indices the app names are listed: an index it does not know would
//! be read as a share (fifteen minutes late, roubles, turnover), and its candles are on SNDX
//! anyway.
//!
//! The boards answer different `securities` schemas: a share has `SHORTNAME`, `SECNAME`, `LATNAME`
//! and `STATUS`, an index has `NAME`, `SHORTNAME` and no status. Each is read by its own rules, and
//! a list that failed is not kept — not even a board that answered with no rows at all: half a
//! market must not be served from the cache for a day.
//!
//! ISS's names do not follow one language or one length. A share's `SHORTNAME` is Russian
//! (`Сбербанк`), while a fund's is the Latin ticker and its Russian name exists only in the
//! `SECNAME` (`AKMM ETF` and `БПИФ Альфа Денежный рынок`); `LATNAME` is the Latin name of either.
//! An index's `NAME` is long (`Индекс МосБиржи нефти и газа`) where the board's `SHORTNAME` is
//! short (`Индекс нефти и газа`), and the core and the Indices tab call it by the long one. So a
//! security is kept under the name it is shown by — a share's or fund's `SHORTNAME`, an index's
//! `NAME` — with its other names beside it for the search.
//!
//! A query is matched against the SECID and every one of those names, all normalised (`sber-p`
//! and `сбер банк` lose their separators), so people find `SBER` and `SBERP` by `sber` and by
//! `сбербанк`, a fund by `AKMM`, `БПИФ` or `Money market`, and an index by the long name the tab
//! shows and by the short one, as ISS's own search does. A hit is labelled `SBER — Сбербанк`, as
//! Alpaca labels a stock by its company.

use super::Moex;
use super::wire::{ISS, LIST_STATUSES, table};
use crate::catalog::search::HITS;
use crate::error::{ErrorKind, ProviderError};
use crate::ports::http::Request;
use crate::venue::search::{
    Cut, Found, NAME_SEPARATOR, NamedAssets, SearchResult, StockListing, SymbolSearch,
};
use degenview_market_core::DataSource;
use degenview_market_core::market::search_text::normalize;
use serde::{Deserialize, Serialize};
use std::collections::HashSet;

/// A board's `securities` list is a few hundred rows (TQBR's 511 are 158 KB); 8 MB is far more
/// than it has ever been.
const MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;

/// The exchange's name for the listing a stock's chart shows it on.
const EXCHANGE: &str = "MOEX";

impl SymbolSearch for Moex {
    fn search_tickers(&self, query: &str) -> Result<Found, ProviderError> {
        // An empty query lists nothing and asks for nothing: a picker opens on it.
        let needle = normalize(query);
        if needle.is_empty() {
            return Ok(Found::none());
        }
        let assets = self.catalog.get(|| self.download())?;
        let hits: Vec<SearchResult> = assets
            .iter()
            .filter(|asset| asset.matches(&needle))
            .map(|asset| {
                SearchResult::new(
                    DataSource::Moex,
                    format!("{}{NAME_SEPARATOR}{}", asset.secid, asset.name),
                    asset.secid.clone(),
                )
                .named(Some(&asset.name), None)
            })
            .collect();
        // The app ranks the hits by what was typed, as for every venue that answers a list.
        Ok(Found::ranked(hits, needle, Cut::First(HITS)))
    }
}

/// One SECID of either board: all that search needs of it, and the market a candle or a quote of
/// it is asked for. The fields are the cache's, so their names and the namespace stay stable.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Asset {
    secid: String,
    /// The name it is shown by: a share's or a fund's `SHORTNAME` (`Сбербанк`, `AKMM ETF`, the
    /// fund's ticker), an index's `NAME` (`Индекс МосБиржи нефти и газа`), which is what the core
    /// and the Indices tab call it.
    name: String,
    /// The other names a query is matched against: a share's full `SECNAME` and Latin `LATNAME`,
    /// an index's short `SHORTNAME`, trimmed, without blanks and without repeats of [`Self::name`].
    /// A cache written before this field held none.
    #[serde(default)]
    alt_names: Vec<String>,
    kind: Kind,
}

impl Asset {
    /// Whether the normalised `needle` is part of the SECID or of one of the names it is known by.
    fn matches(&self, needle: &str) -> bool {
        normalize(&self.secid).contains(needle)
            || normalize(&self.name).contains(needle)
            || self
                .alt_names
                .iter()
                .any(|name| normalize(name).contains(needle))
    }
}

/// What a SECID is: a share of the exchange, or one of its indices.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub enum Kind {
    Share,
    Index,
}

/// The ISS boards this venue reads. A share's list, candles and quotes are all on `TQBR`; an
/// index's candles are on `SNDX` whatever its market data, which SNDX serves for most indices and
/// the `RTSI` board for `RTSI`, `MOEXBC` and the rest of that board's.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(super) enum Board {
    Shares,
    Sndx,
    Rtsi,
}

impl Board {
    /// The board whose candles and lists serve `kind`: a share's on TQBR, every index's on SNDX.
    pub(super) const fn of(kind: Kind) -> Self {
        match kind {
            Kind::Share => Self::Shares,
            Kind::Index => Self::Sndx,
        }
    }

    /// What the board lists.
    pub(super) const fn kind(self) -> Kind {
        match self {
            Self::Shares => Kind::Share,
            Self::Sndx | Self::Rtsi => Kind::Index,
        }
    }

    /// The ISS engine, market and board of this address.
    const fn address(self) -> (&'static str, &'static str, &'static str) {
        match self {
            Self::Shares => ("stock", "shares", "TQBR"),
            Self::Sndx => ("stock", "index", "SNDX"),
            Self::Rtsi => ("stock", "index", "RTSI"),
        }
    }

    /// `engines/stock/markets/shares/boards/TQBR`: the address of a board before a SECID.
    pub(super) fn path(self) -> String {
        let (engine, market, board) = self.address();
        format!("engines/{engine}/markets/{market}/boards/{board}")
    }

    /// The board's ISS code, as it is named in a message about it.
    const fn code(self) -> &'static str {
        self.address().2
    }
}

impl NamedAssets for Moex {
    fn fetch_asset_names(&self) -> Vec<(String, String)> {
        self.catalog
            .get(|| self.download())
            .map(|assets| {
                assets
                    .iter()
                    .filter(|asset| asset.kind == Kind::Share && !asset.name.is_empty())
                    .map(|asset| (asset.secid.to_uppercase(), asset.name.clone()))
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Moex {
    /// What the exchange lists `ticker` as, for a chart's header and a watchlist row saved by its
    /// ticker alone: the name from the same boards search reads. `None` for a ticker no share
    /// board lists; a list that cannot be had is an error, so the lookup is asked again.
    pub fn stock_listing(&self, ticker: &str) -> Result<Option<StockListing>, ProviderError> {
        let ticker = ticker.trim();
        let listed = self.catalog.get(|| self.download())?;
        Ok(listed
            .iter()
            .find(|asset| asset.kind == Kind::Share && asset.secid.eq_ignore_ascii_case(ticker))
            .filter(|asset| !asset.name.is_empty())
            .map(|asset| StockListing {
                company: asset.name.clone(),
                exchange: Some(EXCHANGE.to_owned()),
            }))
    }

    /// The market a SECID is, from the list search keeps.
    ///
    /// The indices the app names (`degenview_market_core::market::index`) are an index whether the
    /// lists are downloaded or not, so a chart of one is asked on the right board at once. Another
    /// SECID is read from the list search already has ([`Catalog::peek`]: memory or the lookup
    /// cache, never a download): one the list lacks is unknown, so a typo fails the chart instead
    /// of drawing nothing for ever. Before any search there is no list — and a chart or a quote
    /// round must not spend seconds downloading three boards for it — so the SECID is taken as a
    /// share, the market this venue exists for; an unknown one then draws an empty chart.
    pub(super) fn board_of(&self, secid: &str) -> Result<Kind, ProviderError> {
        let secid = secid.trim();
        if DataSource::Moex.index(secid).is_some() {
            return Ok(Kind::Index);
        }
        let Some(assets) = self.catalog.peek() else {
            return Ok(Kind::Share);
        };
        assets
            .iter()
            .find(|asset| asset.secid.eq_ignore_ascii_case(secid))
            .map(|asset| asset.kind)
            .ok_or_else(|| ProviderError::new(DataSource::Moex, ErrorKind::UnknownSymbol))
    }

    /// [`Self::board_of`] where an answer is needed rather than a chart: an unknown SECID is taken
    /// as a share, and its quote round then finds no row and leaves it out.
    pub(super) fn kind_of(&self, secid: &str) -> Kind {
        self.board_of(secid).unwrap_or(Kind::Share)
    }

    /// Every board's list, the shares first so that a SECID listed twice stays a share, then SNDX
    /// before RTSI. A board that failed — or answered with no rows at all — fails the whole list:
    /// a cached half-market would hide its shares for a day.
    fn download(&self) -> Result<Vec<Asset>, ProviderError> {
        let mut assets: Vec<Asset> = Vec::new();
        let mut seen = HashSet::new();
        for board in [Board::Shares, Board::Sndx, Board::Rtsi] {
            for asset in self.download_board(board)? {
                if seen.insert(asset.secid.clone()) {
                    assets.push(asset);
                }
            }
        }
        if assets.is_empty() {
            return Err(ProviderError::malformed(
                DataSource::Moex,
                "no symbols on any board",
            ));
        }
        Ok(assets)
    }

    fn download_board(&self, board: Board) -> Result<Vec<Asset>, ProviderError> {
        let url = format!(
            "{ISS}/{}/securities.json?iss.meta=off&iss.only=securities",
            board.path()
        );
        let body = self.http.fetch(
            DataSource::Moex,
            &Request::get(&url)
                .statuses(LIST_STATUSES)
                .max_body_bytes(MAX_BODY_BYTES),
        )?;
        parse_securities(&body, board)
    }
}

/// One board's `securities` table. A share is listed only while it trades (`STATUS` `A`); of an
/// index, only one the app names is kept — the boards list several hundred more, which would be
/// charted as shares of the exchange and priced wrong. A row without a SECID is not a market.
/// An empty table, though, is no list at all: ISS answers an address it cannot serve with HTTP
/// 200 and no rows, so a board that came back empty has failed and is asked again rather than
/// cached as a market that has none. (An index board whose rows are all indices the app does not
/// name is a list without a market here, not a failure: nothing is served from it either way.)
pub(super) fn parse_securities(body: &str, board: Board) -> Result<Vec<Asset>, ProviderError> {
    let rows = table(body, "securities")?;
    if rows.rows().next().is_none() {
        return Err(ProviderError::malformed(
            DataSource::Moex,
            format!("no securities on the {}", board.code()),
        ));
    }
    let kind = board.kind();
    // The name columns in the order a security is named by them: the first that says anything is
    // the name it is shown by, the rest are searched beside it. A share's `SHORTNAME` is Russian
    // and a fund's Latin, an index's `NAME` is the long one the app shows and its `SHORTNAME` the
    // short one, and `LATNAME` is the Latin name ISS gives either. A share's board has no `NAME`.
    let columns = match board {
        Board::Shares => ["SHORTNAME", "SECNAME", "NAME", "LATNAME"],
        Board::Sndx | Board::Rtsi => ["NAME", "SHORTNAME", "SECNAME", "LATNAME"],
    };
    let mut assets = Vec::new();
    for row in rows.rows() {
        let Some(secid) = rows.text(row, "SECID").filter(|text| !text.is_empty()) else {
            continue;
        };
        match board {
            Board::Shares => {
                if rows.text(row, "STATUS") != Some("A") {
                    continue;
                }
            }
            Board::Sndx | Board::Rtsi => {
                if DataSource::Moex.index(secid).is_none() {
                    continue;
                }
            }
        }
        let (name, alt_names) = names_of(columns.map(|column| rows.text(row, column)))
            .unwrap_or_else(|| (secid.to_owned(), Vec::new()));
        assets.push(Asset {
            secid: secid.to_owned(),
            name,
            alt_names,
            kind,
        });
    }
    Ok(assets)
}

/// A row's names: the first non-empty column, trimmed, is the name the security is shown by; the
/// others follow it in the order given, trimmed, without blanks and without repeats of it or of one
/// another. `None` when every column is empty.
fn names_of<'a>(
    columns: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<(String, Vec<String>)> {
    let mut texts = columns
        .into_iter()
        .flatten()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    let name = texts.next()?.to_owned();
    let mut alt_names: Vec<String> = Vec::new();
    for text in texts {
        if text != name && !alt_names.iter().any(|alt| alt == text) {
            alt_names.push(text.to_owned());
        }
    }
    Some((name, alt_names))
}
