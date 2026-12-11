//! BCS's instrument list and the search over it. BCS has no search endpoint: `/instruments/by-type`
//! (paged, 100 a page) and `/instruments/by-tickers` hand over the board's instruments, and the app
//! searches the list.
//!
//! The list is read for four types — MOEX's shares (`STOCK`), its funds (`ETF`, `MUTUAL_FUNDS`,
//! which the picker's ETF tab lists) and its FORTS futures (`FUTURES`) — and a type is read to its
//! end, one short page (`len < 100`) being the end. A live token lists 1,495 stocks over 15 pages
//! and 634 futures over 7, so 30 pages a type is well past the end and a server that ignores `page`
//! is told apart from a long list. A type that lists nothing is skipped — a fund list may be empty
//! — and only a list where every type is empty fails the download: half a market must not be served
//! from the cache for a day, and a market of no instruments is no answer either.
//!
//! A market on BCS is a `(ticker, classCode)` pair, and the class is a board's. A ticker is listed
//! once per board — the same share on `TQBR` and `SMAL`, a quotation-list or over-the-counter copy
//! beside it — so only MOEX's own boards are kept (`exchange: "MOEX"`; `SPB`, `OTC`, `OTC MOEX`
//! and `QUOTE` are other venues' or other markets'), one card per ticker, and the class is the
//! best of them: `TQBR`, then `SMAL` (`ABRD` trades only there), then `MTQR`. A FORTS future is
//! `SPBFUT` and is kept only while it trades: one that expired, or that BCS marks `isBlocked`, is no
//! chart. Where a card names no board at all, the ticker is taken for the market it looks like
//! (`degenview_market_core`'s shape says a FORTS contract from a share), the same heuristic
//! [`Bcs::class_code`](super::Bcs::class_code) uses before any list is downloaded.
//!
//! Names do not follow one language: a share's `shortName` is Russian (`Сбербанк`), a fund's is the
//! Latin ticker while its Russian name is the `displayName` (`АКММ` and `БПИФ Альфа Денежный
//! рынок`). A security is kept under the first name it says and searched by every one of them, all
//! normalised (`sber` and `сбер` lose their separators and case), so people find `SBER` by `sber`
//! and by `сбербанк`, and a fund by `AKMM` or by `денежный`. A hit is labelled
//! `SBER — Сбербанк`, as MOEX's is.

use super::Bcs;
use super::wire::{self, Api};
use crate::catalog::search::HITS;
use crate::error::ProviderError;
use crate::venue::search::{Cut, Found, NAME_SEPARATOR, SearchResult, SymbolSearch};
use degenview_market_core::DataSource;
use degenview_market_core::calendar::{parse_iso8601, parse_timestamp};
use degenview_market_core::market::search_text::normalize;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;

/// The class MOEX's shares and funds trade in on BCS.
pub(crate) const SHARES_CLASS: &str = "TQBR";
/// The class its small-cap shares trade in (ABRD trades only there).
const SMALL_CLASS: &str = "SMAL";
/// The class its quotation list trades in.
const QUOTES_CLASS: &str = "MTQR";
/// The class FORTS futures trade in.
pub(crate) const FUTURES_CLASS: &str = "SPBFUT";

/// The `type`s `/instruments/by-type` is read for, and what each is.
const TYPES: [(&str, Kind); 4] = [
    ("STOCK", Kind::Share),
    ("ETF", Kind::Fund),
    ("MUTUAL_FUNDS", Kind::Fund),
    ("FUTURES", Kind::Future),
];

/// The most pages one type is read to: 3,000 instruments, twice the longest list a live token
/// shows (1,495 stocks over 15 pages), so a server that ignores `page` ends the read instead of
/// being asked for ever.
const MAX_PAGES: usize = 30;

/// The one exchange this venue serves. A card on `SPB`, `OTC`, `OTC MOEX` or `QUOTE` is another
/// market's, and its candles and quotes are not BCS's.
const MOEX: &str = "MOEX";

/// One instrument of BCS's catalog: what search needs of it and what a candle or a quote of it is
/// asked for. The fields are the lookup cache's, so their names and the namespace stay stable.
#[derive(Clone, Debug, Deserialize, Serialize)]
pub(crate) struct Asset {
    /// The ticker as BCS writes it (`SBER`, `SiZ6`): FORTS codes are case-sensitive.
    pub(crate) ticker: String,
    /// The class the instrument trades in: [`SHARES_CLASS`], [`SMALL_CLASS`] or [`FUTURES_CLASS`].
    pub(crate) class_code: String,
    /// The name a hit is shown with (`Сбербанк`, the fund's ticker).
    pub(crate) name: String,
    /// The other names a query is matched against (`shortName`, `displayName`, `baseAsset`),
    /// trimmed, without blanks and without repeats of [`Self::name`]. A cache written before this
    /// field held none.
    #[serde(default)]
    alt_names: Vec<String>,
    kind: Kind,
}

impl Asset {
    /// Whether the normalised `needle` is part of the ticker or of one of the names it is known by.
    fn matches(&self, needle: &str) -> bool {
        normalize(&self.ticker).contains(needle)
            || normalize(&self.name).contains(needle)
            || self
                .alt_names
                .iter()
                .any(|name| normalize(name).contains(needle))
    }
}

/// What an instrument is: a share of MOEX, one of its funds (a share and a fund differ only in the
/// picker's ETF tab), or a FORTS future.
#[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq, Serialize)]
pub(crate) enum Kind {
    Share,
    Fund,
    Future,
}

impl Kind {
    /// The class an instrument of this kind trades in where its card names no board.
    const fn default_class(self) -> &'static str {
        match self {
            Self::Share | Self::Fund => SHARES_CLASS,
            Self::Future => FUTURES_CLASS,
        }
    }

    /// How good a board of this kind is, lowest first: `TQBR`, `SMAL`, `MTQR` for a share or a
    /// fund, `SPBFUT` for a future — and `None` for a board of another market, which is no chart
    /// here (a future on a board that is not FORTS's; a share's board is taken as it is named).
    fn class_rank(self, class_code: &str) -> Option<u8> {
        let order: &[&str] = match self {
            Self::Share | Self::Fund => &[SHARES_CLASS, SMALL_CLASS, QUOTES_CLASS],
            Self::Future => &[FUTURES_CLASS],
        };
        if let Some(rank) = order
            .iter()
            .position(|known| known.eq_ignore_ascii_case(class_code))
        {
            return Some(rank as u8);
        }
        match self {
            // A share or a fund on a MOEX board the list does not name by heart is still a market.
            Self::Share | Self::Fund => Some(u8::MAX),
            Self::Future => None,
        }
    }
}

impl SymbolSearch for Bcs {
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
                    DataSource::Bcs,
                    format!("{}{NAME_SEPARATOR}{}", asset.ticker, asset.name),
                    asset.ticker.clone(),
                )
                .named(Some(&asset.name), None)
                // A fund is a fund on the picker's ETF tab, as a share is on its Stocks one.
                .fund(asset.kind == Kind::Fund)
            })
            .collect();
        // The app ranks the hits by what was typed, as for every venue that answers a list.
        Ok(Found::ranked(hits, needle, Cut::First(HITS)))
    }
}

impl Bcs {
    /// The class a ticker trades in, from the list search already has ([`Catalog::peek`]: memory or
    /// the lookup cache, never a download). Nothing is downloaded for a chart or a quote round.
    pub(super) fn class_code_of(&self, ticker: &str) -> Option<String> {
        let ticker = ticker.trim();
        self.catalog
            .peek()?
            .iter()
            .find(|asset| asset.ticker.eq_ignore_ascii_case(ticker))
            .map(|asset| asset.class_code.clone())
    }

    /// Every type of [`TYPES`], their pages read to the end. A page that fails, a type that answers
    /// nothing and a list that never ends fail the download: a cached half-market would hide its
    /// shares for a day.
    fn download(&self) -> Result<Vec<Asset>, ProviderError> {
        let token = self.token()?;
        let api = Api::new(self.http.clone());
        let mut assets: Vec<Asset> = Vec::new();
        // The position of each ticker, which its later boards upgrade in place.
        let mut seen: HashMap<String, usize> = HashMap::new();
        for (kind, asset_kind) in TYPES {
            let mut page = 0;
            loop {
                if page >= MAX_PAGES {
                    return Err(ProviderError::malformed(
                        DataSource::Bcs,
                        format!("{kind} lists more than {MAX_PAGES} pages"),
                    ));
                }
                let body = api.instruments_page(&token, kind, page, wire::INSTRUMENTS_PAGE)?;
                let rows = instruments_of(&body)?;
                // A type that lists nothing is a type this account has none of (a fund list may
                // be empty): it is skipped, and only a list where every type is empty is no list.
                if rows.is_empty() {
                    break;
                }
                // A short page is the end of the type's list.
                let short = rows.len() < wire::INSTRUMENTS_PAGE;
                for row in &rows {
                    let Some(asset) = self.asset_of(row, asset_kind) else {
                        continue;
                    };
                    match seen.get(&asset.ticker) {
                        // One card a ticker: a better board takes the class, the name stays.
                        Some(&at) => {
                            let known: &mut Asset = &mut assets[at];
                            if asset.kind.class_rank(&asset.class_code)
                                < known.kind.class_rank(&known.class_code)
                            {
                                known.class_code = asset.class_code;
                            }
                        }
                        None => {
                            seen.insert(asset.ticker.clone(), assets.len());
                            assets.push(asset);
                        }
                    }
                }
                page += 1;
                if short {
                    break;
                }
            }
        }
        if assets.is_empty() {
            return Err(ProviderError::malformed(DataSource::Bcs, "no instruments"));
        }
        Ok(assets)
    }

    /// One card as an [`Asset`], or `None` for an instrument that is no market here: another
    /// exchange's board, a future that expired or that BCS blocks.
    fn asset_of(&self, row: &Value, kind: Kind) -> Option<Asset> {
        let ticker = text(row, "ticker")?;
        if !self.trades_today(row, kind) {
            return None;
        }
        let boards = boards_of(row);
        let class_code = match &boards {
            // The card names no board: the ticker's kind says which class it trades in.
            None => kind.default_class().to_owned(),
            Some(boards) if boards.is_empty() => kind.default_class().to_owned(),
            Some(boards) => {
                let moex: Vec<&Board> = boards
                    .iter()
                    .filter(|board| board.is_moex() && kind.class_rank(&board.class_code).is_some())
                    .collect();
                // A card whose every board is another exchange's (or another market's) is an
                // instrument BCS does not serve.
                if moex.is_empty() {
                    return None;
                }
                // A board that names its exchange is the market's; a bare class is a hint at best.
                // A live ABRD card carries `primaryBoard: "TQBR"` beside a `boards` entry of
                // `SMAL` on MOEX, and the share trades on `SMAL`: the hint must not win.
                let best = moex.iter().min_by_key(|board| {
                    (
                        u8::from(!board.names_exchange()),
                        kind.class_rank(&board.class_code).unwrap_or(u8::MAX),
                    )
                })?;
                best.class_code.clone()
            }
        };
        let (name, alt_names) = names_of([
            text(row, "shortName"),
            text(row, "displayName"),
            text(row, "baseAsset"),
        ])
        .unwrap_or_else(|| (ticker.to_owned(), Vec::new()));
        Some(Asset {
            ticker: ticker.to_owned(),
            class_code,
            name,
            alt_names,
            kind,
        })
    }

    /// Whether a card of this kind is a market to chart today. A share or fund is; a future is
    /// only while it trades — its `expireDate` (or `maturityDate`) is not past, and BCS does not
    /// mark it `isBlocked`.
    fn trades_today(&self, row: &Value, kind: Kind) -> bool {
        if kind != Kind::Future {
            return true;
        }
        if row.get("isBlocked").and_then(Value::as_bool) == Some(true) {
            return false;
        }
        let expiry = ["expireDate", "maturityDate"]
            .iter()
            .find_map(|name| date_of(row, name));
        expiry.is_none_or(|at| at >= self.clock.now_ms())
    }
}

/// A page's instrument cards. BCS wraps a list in `items` (an answer of another service of the API
/// may carry it under `instruments`, `records` or `content`, and a card itself is never a list),
/// but a bare array is read too.
fn instruments_of(body: &str) -> Result<Vec<Value>, ProviderError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| ProviderError::malformed(DataSource::Bcs, error))?;
    let rows = list_of(&value)
        .ok_or_else(|| ProviderError::malformed(DataSource::Bcs, "no instrument list"))?;
    Ok(rows.iter().filter(|row| row.is_object()).cloned().collect())
}

/// The array of a list, wherever the envelope puts it.
fn list_of(value: &Value) -> Option<&Vec<Value>> {
    if let Some(rows) = value.as_array() {
        return Some(rows);
    }
    let map = value.as_object()?;
    ["items", "instruments", "records", "content"]
        .iter()
        .find_map(|name| map.get(*name).and_then(Value::as_array))
        .or_else(|| map.get("data").and_then(list_of))
}

/// A row's names: the first non-empty one is the name the instrument is shown by; the others
/// follow it, trimmed, without blanks and without repeats of it or of one another.
fn names_of<'a>(
    columns: impl IntoIterator<Item = Option<&'a str>>,
) -> Option<(String, Vec<String>)> {
    let mut texts = columns.into_iter().flatten();
    let name = texts.next()?.to_owned();
    let mut alt_names: Vec<String> = Vec::new();
    for text in texts {
        if text != name && !alt_names.iter().any(|alt| alt == text) {
            alt_names.push(text.to_owned());
        }
    }
    Some((name, alt_names))
}

/// `name` of a card as text, trimmed; `None` when it is missing, not text or blank.
fn text<'a>(value: &'a Value, name: &str) -> Option<&'a str> {
    value
        .get(name)
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
}

/// The instant `name` of a card names: an ISO-8601 date-time, or the date alone BCS writes for a
/// contract's expiry.
fn date_of(row: &Value, name: &str) -> Option<i64> {
    let text = text(row, name)?;
    parse_iso8601(text).or_else(|| parse_timestamp(text))
}

/// One board a card names: the class a market is asked for by, and the exchange it trades on when
/// the card says.
#[derive(Clone, Debug)]
struct Board {
    class_code: String,
    exchange: Option<String>,
}

impl Board {
    /// The exchange the board names, when it names one.
    fn exchange_name(&self) -> Option<&str> {
        self.exchange
            .as_deref()
            .map(str::trim)
            .filter(|exchange| !exchange.is_empty())
    }

    /// Whether the board names its exchange at all: a bare class code (`"TQBR"` as a
    /// `primaryBoard`) is a hint, and is ranked below a board that names MOEX.
    fn names_exchange(&self) -> bool {
        self.exchange_name().is_some()
    }

    /// MOEX's own board. A `FOREIGN_STOCK`'s and a `SPB` or `OTC` copy name another exchange, and
    /// are not served here; a board that does not say is taken as MOEX's, its class code being the
    /// only word on it.
    fn is_moex(&self) -> bool {
        self.exchange_name()
            .is_none_or(|exchange| exchange.eq_ignore_ascii_case(MOEX))
    }
}

/// The boards a card names, from `boards`, `primaryBoard`, `secondaryBoards` and the card itself,
/// in that order, without repeats of a class. `None` when the card names no board at all.
fn boards_of(row: &Value) -> Option<Vec<Board>> {
    let mut boards: Vec<Board> = Vec::new();
    let mut named = false;
    let mut push = |board: Board| {
        if !boards
            .iter()
            .any(|known| known.class_code == board.class_code)
        {
            boards.push(board);
        }
    };
    if let Some(value) = row.get("boards") {
        named = true;
        match value {
            Value::Array(items) => {
                for item in items {
                    if let Some(board) = board_of(item) {
                        push(board);
                    }
                }
            }
            item => {
                if let Some(board) = board_of(item) {
                    push(board);
                }
            }
        }
    }
    for name in ["primaryBoard", "secondaryBoards"] {
        let Some(value) = row.get(name) else {
            continue;
        };
        named = true;
        match value {
            Value::Array(items) => {
                for item in items {
                    if let Some(board) = board_of(item) {
                        push(board);
                    }
                }
            }
            item => {
                if let Some(board) = board_of(item) {
                    push(board);
                }
            }
        }
    }
    // Some cards put the class and the exchange on the instrument itself.
    if let Some(board) = board_of(row) {
        named = true;
        push(board);
    }
    named.then_some(boards)
}

/// One board as a card writes it: an object with `classCode` (and `exchange`), or the class alone.
fn board_of(value: &Value) -> Option<Board> {
    if let Some(class_code) = value
        .as_str()
        .map(str::trim)
        .filter(|text| !text.is_empty())
    {
        return Some(Board {
            class_code: class_code.to_owned(),
            exchange: None,
        });
    }
    let class_code = text(value, "classCode")?.to_owned();
    let exchange = text(value, "exchange").map(str::to_owned);
    Some(Board {
        class_code,
        exchange,
    })
}
