//! The market indices this build charts: a fixed list per exchange, so that every answer about
//! one (its name, whether it has turnover, that it is no share) comes from the symbol alone, with
//! no request.
//!
//! Two exchanges have one: Yahoo Finance ([`STOCK_INDICES`]) and the Moscow Exchange
//! ([`MOEX_INDICES`], [`find_moex`]). Yahoo's all but `^VIX` are calculated over the regular US
//! stock session (09:30 to 16:00 New York) and share a stock's time grid; `^VIX` has its own,
//! and the Indian ones keep the National Stock Exchange's ([`IndexHours`]). Yahoo lists many
//! more under a `^`, among them ones with other hours (`^TNX`, `^VXN`): those need hours of
//! their own and are not here.
//!
//! MOEX's indices are here because its gateway (ISS) says what a SECID is only in the board lists
//! the search downloads anyway: an `IMOEX` is otherwise read as a share of the exchange, and the
//! answers about it would be a share's (a currency written in roubles, turnover of its own, a
//! `stock` to a script, fifteen minutes late). In this build they are cut on the UTC grid, as
//! MOEX's shares are; the exchange's sessions are not modelled yet.

use super::search_text::{finds_entry, normalize};
use std::time::Duration;

/// The decimal places an index level is published in.
pub const DECIMALS: u8 = 2;

/// Which of Yahoo's bars carry an index's own turnover. Measured 2026-12-04 over 297 days:
/// `^NDX`'s daily volume is `^IXIC`'s (equal on 296 days, its 30 minute bars on none of 490), as
/// `^RUT`'s, `^NYA`'s and `^OEX`'s are `^GSPC`'s with none intraday, and `^SP600`'s daily figure is
/// some 800 times smaller than the sum of its intraday bars.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexVolume {
    /// Intraday and daily bars.
    Always,
    /// Intraday bars: the daily figure is not this index's.
    Intraday,
    Never,
}

/// When an index is calculated, which decides its time grid.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum IndexHours {
    /// The regular stock session.
    Stocks,
    /// Cboe's full day for `^VIX`: 03:15 to 16:15 New York, cut again at 09:30
    /// ([`Grid::CboeFull`](crate::market::bucket::Grid::CboeFull)).
    CboeFull,
    /// The Moscow Exchange's indices. In this build they are cut on the UTC grid, as its shares
    /// are ([`Grid::Utc`](crate::market::bucket::Grid::Utc)); Moscow's sessions are not modelled
    /// yet, so they need no grid of their own.
    Moex,
    /// The National Stock Exchange of India's session, 09:15 to 15:30 on India's clock.
    Nse,
}

/// One index, as its exchange names it: Yahoo's `^GSPC`, MOEX's `IMOEX`.
#[derive(Debug, Eq, PartialEq)]
pub struct StockIndex {
    /// The exchange's id: `^GSPC`, `IMOEX`.
    pub symbol: &'static str,
    pub name: &'static str,
    /// Other tickers people type for it (TradingView's `SPX`, a broker's `US500`).
    pub aliases: &'static [&'static str],
    pub volume: IndexVolume,
    pub hours: IndexHours,
    /// How late its exchange publishes it; `None` where it is current. Measured 2026-12-04 in the
    /// session: Yahoo's quotes and candles of the delayed ones were 901 to 912 seconds old, the
    /// others' 1 to 6. Yahoo's own `exchangeDataDelayedBy` says 15 for AAPL, which arrives in 2
    /// seconds, so it is not read. MOEX's ISS publishes its shares fifteen minutes late and its
    /// indices current (checked 2026-12-06), so only MOEX's shares carry a delay.
    pub delay: Option<Duration>,
}

/// The delay of the indices published late.
const DELAYED: Option<Duration> = Some(Duration::from_secs(15 * 60));

const fn index(
    symbol: &'static str,
    name: &'static str,
    aliases: &'static [&'static str],
    volume: IndexVolume,
) -> StockIndex {
    StockIndex {
        symbol,
        name,
        aliases,
        volume,
        hours: IndexHours::Stocks,
        delay: None,
    }
}

/// [`index`] published [`DELAYED`].
const fn late(
    symbol: &'static str,
    name: &'static str,
    aliases: &'static [&'static str],
    volume: IndexVolume,
) -> StockIndex {
    StockIndex {
        delay: DELAYED,
        ..index(symbol, name, aliases, volume)
    }
}

/// An index of the National Stock Exchange of India. Its intraday bars carry no volume, and its
/// daily figure is not taken for one.
const fn indian(
    symbol: &'static str,
    name: &'static str,
    aliases: &'static [&'static str],
) -> StockIndex {
    StockIndex {
        hours: IndexHours::Nse,
        ..index(symbol, name, aliases, Never)
    }
}

use IndexVolume::{Always, Intraday, Never};

pub const STOCK_INDICES: [StockIndex; 13] = [
    index("^GSPC", "S&P 500", &["SPX", "US500"], Always),
    index("^NDX", "Nasdaq 100", &["NDX", "NAS100", "US100"], Intraday),
    index("^IXIC", "Nasdaq Composite", &["IXIC"], Always),
    index(
        "^DJI",
        "Dow Jones Industrial Average",
        &["DJI", "DJIA", "US30"],
        Always,
    ),
    late("^RUT", "Russell 2000", &["RUT", "US2000"], Never),
    late("^NYA", "NYSE Composite", &["NYA"], Never),
    index("^SOX", "PHLX Semiconductor", &["SOX"], Never),
    late("^OEX", "S&P 100", &["OEX"], Never),
    late("^MID", "S&P MidCap 400", &["SP400"], Never),
    index("^SP600", "S&P SmallCap 600", &["SP600", "SML"], Intraday),
    StockIndex {
        hours: IndexHours::CboeFull,
        ..late("^VIX", "Cboe Volatility Index", &["VIX"], Never)
    },
    indian("^NSEI", "Nifty 50", &["NIFTY", "NIFTY50"]),
    indian("^NSEBANK", "Nifty Bank", &["BANKNIFTY", "NIFTYBANK"]),
];

/// The Yahoo index called `symbol`, in any case.
pub fn find(symbol: &str) -> Option<&'static StockIndex> {
    let symbol = symbol.trim();
    STOCK_INDICES
        .iter()
        .find(|index| index.symbol.eq_ignore_ascii_case(symbol))
}

/// The one MOEX index whose level ISS quotes in dollars: its `CURRENCYID` reads `USD`, the other
/// indices' `RUB` (read 2026-12-06 on the RTSI board's list).
pub const DOLLAR_MOEX_INDEX: &str = "RTSI";

/// A MOEX index: no turnover of its own, published current, on the exchange's hours.
const fn moex(symbol: &'static str, name: &'static str) -> StockIndex {
    StockIndex {
        symbol,
        name,
        aliases: &[],
        volume: Never,
        hours: IndexHours::Moex,
        delay: None,
    }
}

/// MOEX's indices, as the ISS names them: the broad market, its sectors and the government bonds'.
/// A SECID outside this list is not an index: the vendor lists a market only as a share (TQBR) or
/// as an index, and its funds, bonds and futures are not listed at all, so one of those is read as
/// a share of the exchange. These are answered without the lists.
pub const MOEX_INDICES: [StockIndex; 11] = [
    moex("IMOEX", "Индекс МосБиржи"),
    moex("RTSI", "Индекс РТС"),
    moex("MOEXBC", "Индекс МосБиржи голубых фишек"),
    moex("MOEXOG", "Индекс МосБиржи нефти и газа"),
    moex("MOEXEU", "Индекс МосБиржи электроэнергетики"),
    moex("MOEXFN", "Индекс МосБиржи финансов"),
    moex("MOEXMM", "Индекс МосБиржи металлов и добычи"),
    moex("MOEXCN", "Индекс МосБиржи потребительского сектора"),
    moex("MOEXTN", "Индекс МосБиржи транспорта"),
    moex("MOEXINN", "Индекс МосБиржи инноваций"),
    moex("RGBI", "Индекс Мосбиржи государственных облигаций ценовой"),
];

/// The MOEX index the SECID `symbol` names, in any case: `IMOEX`, `rtsi`. Separate from [`find`],
/// whose list is Yahoo's: a ticker of one exchange is not a market of the other.
pub fn find_moex(symbol: &str) -> Option<&'static StockIndex> {
    let symbol = symbol.trim();
    MOEX_INDICES
        .iter()
        .find(|index| index.symbol.eq_ignore_ascii_case(symbol))
}

/// The index the National Stock Exchange's `ticker` names (`NIFTY`), as TradingView writes it
/// after `NSE:`.
pub fn nse_index(ticker: &str) -> Option<&'static StockIndex> {
    let needle = normalize(ticker);
    STOCK_INDICES
        .iter()
        .find(|index| index.hours == IndexHours::Nse && index.is_ticker(&needle))
}

impl StockIndex {
    /// The currency its level is in.
    pub fn currency(&self) -> &'static str {
        match self.hours {
            IndexHours::Stocks | IndexHours::CboeFull => "USD",
            IndexHours::Nse => "INR",
            // MOEX's indices are quoted in roubles, but the RTS Index in dollars.
            IndexHours::Moex => {
                if self.symbol == DOLLAR_MOEX_INDEX {
                    "USD"
                } else {
                    "RUB"
                }
            }
        }
    }

    /// Whether bars shorter than a day (`intraday`), or of days, carry this index's turnover.
    pub fn has_volume(&self, intraday: bool) -> bool {
        match self.volume {
            IndexVolume::Always => true,
            IndexVolume::Intraday => intraday,
            IndexVolume::Never => false,
        }
    }

    /// Whether `needle` (as [`normalize`] writes text) is a ticker of this index.
    pub fn is_ticker(&self, needle: &str) -> bool {
        std::iter::once(self.symbol)
            .chain(self.aliases.iter().copied())
            .any(|ticker| normalize(ticker) == needle)
    }

    /// Whether a search for `needle` (as [`normalize`] writes text) finds this index, by the one
    /// rule of the app's fixed lists ([`finds_entry`]): the start of a ticker, of the name or of a
    /// later word of it.
    pub fn is_found_by(&self, needle: &str) -> bool {
        finds_entry(
            std::iter::once(self.symbol).chain(self.aliases.iter().copied()),
            self.name,
            needle,
        )
    }
}

/// The Yahoo indices a search for `query` finds, in the list's order.
pub fn matching(query: &str) -> impl Iterator<Item = &'static StockIndex> {
    let needle = normalize(query);
    STOCK_INDICES
        .iter()
        .filter(move |index| !needle.is_empty() && index.is_found_by(&needle))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(query: &str) -> Vec<&'static str> {
        matching(query).map(|index| index.symbol).collect()
    }

    #[test]
    fn an_index_is_found_by_its_id_its_other_tickers_and_its_name() {
        assert_eq!(found("^gspc"), ["^GSPC"]);
        assert_eq!(found("spx"), ["^GSPC"]);
        assert_eq!(found("s&p 500"), ["^GSPC"]);
        assert_eq!(found("dow"), ["^DJI"]);
        assert_eq!(found("semiconductor"), ["^SOX"]);
        assert_eq!(found("nasdaq"), ["^NDX", "^IXIC"]);
        assert!(found("").is_empty());
        assert!(found("AAPL").is_empty());
        assert_eq!(found("vix"), ["^VIX"]);
        assert_eq!(found("banknifty"), ["^NSEBANK"]);
        assert_eq!(found("nifty"), ["^NSEI", "^NSEBANK"]);
    }

    #[test]
    fn five_indices_are_published_a_quarter_hour_late() {
        let late: Vec<_> = STOCK_INDICES
            .iter()
            .filter(|index| index.delay.is_some())
            .map(|index| index.symbol)
            .collect();
        assert_eq!(late, ["^RUT", "^NYA", "^OEX", "^MID", "^VIX"]);
        assert!(
            STOCK_INDICES
                .iter()
                .all(|index| index.delay.is_none_or(|delay| delay.as_secs() == 900))
        );
    }

    #[test]
    fn only_a_listed_symbol_is_an_index() {
        assert_eq!(find(" ^gspc ").map(|index| index.name), Some("S&P 500"));
        assert_eq!(find("^TNX"), None);
        assert_eq!(
            find("^vix").map(|index| index.hours),
            Some(IndexHours::CboeFull)
        );
        assert_eq!(find("SPX"), None);
        assert_eq!(find("AAPL"), None);
        // Yahoo's list does not hold MOEX's indices, nor the other way round.
        assert_eq!(find("IMOEX"), None);
        assert_eq!(find_moex("^GSPC"), None);
    }

    #[test]
    fn every_moex_index_is_found_by_its_secid_in_any_case() {
        let secids: Vec<&str> = MOEX_INDICES.iter().map(|index| index.symbol).collect();
        assert_eq!(
            secids,
            [
                "IMOEX", "RTSI", "MOEXBC", "MOEXOG", "MOEXEU", "MOEXFN", "MOEXMM", "MOEXCN",
                "MOEXTN", "MOEXINN", "RGBI"
            ]
        );
        for index in &MOEX_INDICES {
            let lower = index.symbol.to_lowercase();
            for spelling in [index.symbol, lower.as_str()] {
                assert_eq!(
                    find_moex(spelling).map(|found| found.symbol),
                    Some(index.symbol),
                    "{spelling}"
                );
            }
            assert_eq!(
                find_moex(&format!(" {} ", index.symbol)).map(|found| found.symbol),
                Some(index.symbol)
            );
        }
        assert_eq!(
            find_moex(" imoex ").map(|index| index.name),
            Some("Индекс МосБиржи")
        );
        // The exchange's shares, funds and futures are not indices.
        for secid in ["SBER", "GAZP", "SiZ6", "", "GSPC"] {
            assert_eq!(find_moex(secid), None, "{secid}");
        }
    }

    #[test]
    fn a_moex_index_has_no_turnover_of_its_own_and_is_published_current() {
        for index in &MOEX_INDICES {
            assert_eq!(index.hours, IndexHours::Moex, "{}", index.symbol);
            assert_eq!(index.volume, IndexVolume::Never, "{}", index.symbol);
            assert_eq!(index.delay, None, "{}", index.symbol);
            assert!(index.aliases.is_empty(), "{}", index.symbol);
            assert!(!index.has_volume(true) && !index.has_volume(false));
        }
        // Its names are the exchange's, in Russian.
        assert_eq!(
            find_moex("RGBI").map(|index| index.name),
            Some("Индекс Мосбиржи государственных облигаций ценовой")
        );
    }
}
