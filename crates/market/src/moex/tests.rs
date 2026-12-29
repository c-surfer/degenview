//! ISS's answers as this venue reads them: the three boards, the Moscow stamps, the paging by
//! `till` and an independent `start` (a day's cursor three hours off, a second's resolution), the
//! two market data schemas and the refusals ISS does give.
//!
//! The paging tests drive the real venue against [`Iss`], a gateway that answers a page the way
//! ISS does — the rows whose Moscow `begin` is not after `till`, from the `start`-th of them —
//! so a wrong cursor or a wrong offset repeats or loses a bar instead of only changing an address.

use super::Moex;
use super::catalog::Kind;
use super::wire::{MSK_OFFSET_MS, msk_text, parse_msk};
use crate::error::{ErrorKind, ProviderError};
use crate::ports::context::MarketContext;
use crate::ports::fakes::Rig;
use crate::ports::http::{self, Request};
use crate::url::encode_component;
use crate::venue::candles::{Cancel, CandleRequest, CandleSource};
use crate::venue::quotes::{QuoteRequest, QuoteSource};
use crate::venue::search::SymbolSearch;
use degenview_market_core::calendar::{days_from_civil, parse_timestamp};
use degenview_market_core::exchange::Market;
use degenview_market_core::lock::lock;
use degenview_market_core::market::index::MOEX_INDICES;
use degenview_market_core::market::quote::VolumeKind;
use degenview_market_core::{DataSource, Timeframe, VenueSymbol};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const MINUTE: i64 = 60_000;
const DAY: i64 = 86_400_000;
const NOON: i64 = Rig::NOON;

const ISS: &str = "https://iss.moex.com/iss";

/// A board's `securities` list, as search downloads it.
const TQBR_LIST: &str =
    "/engines/stock/markets/shares/boards/TQBR/securities.json?iss.meta=off&iss.only=securities";
const SNDX_LIST: &str =
    "/engines/stock/markets/index/boards/SNDX/securities.json?iss.meta=off&iss.only=securities";
const RTSI_LIST: &str =
    "/engines/stock/markets/index/boards/RTSI/securities.json?iss.meta=off&iss.only=securities";

/// A board's whole market data, as a quote round asks for it.
const TQBR_MARKETDATA: &str = "/engines/stock/markets/shares/boards/TQBR/securities.json?iss.meta=off&iss.only=securities,marketdata";
const SNDX_MARKETDATA: &str = "/engines/stock/markets/index/boards/SNDX/securities.json?iss.meta=off&iss.only=securities,marketdata";
const RTSI_MARKETDATA: &str = "/engines/stock/markets/index/boards/RTSI/securities.json?iss.meta=off&iss.only=securities,marketdata";

const SHARES: &str = r#"{"securities":{"columns":["SECID","SHORTNAME","SECNAME","PREVPRICE","STATUS"],"data":[
    ["SBER","Сбербанк","Сбербанк России ПАО ао",283.32,"A"],
    ["SBERP","Сбербанк-п","Сбербанк России ПАО ап",280.0,"A"],
    ["GAZP","Газпром","Газпром ПАО ао",120.5,"A"],
    ["SCFT","Т-Технологии","Т-Технологии ПАО ао",null,"N"]]}}"#;

/// SNDX holds indices the app does not name (`MOEXBMI`, `MRBC`) beside the named ones.
const SNDX: &str = r#"{"securities":{"columns":["SECID","NAME","SHORTNAME"],"data":[
    ["IMOEX","Индекс МосБиржи","Индекс МосБиржи"],
    ["MOEXBMI","Индекс МосБиржи широкий","Индекс МосБиржи широкий"],
    ["MRBC","Индекс МосБиржи малой капитализации","Индекс МосБиржи малой капитализации"]]}}"#;

/// TQBR as ISS names funds (checked 2026-12-06): a fund's `SHORTNAME` is its Latin ticker, its
/// Russian name exists only in `SECNAME`, and `LATNAME` is the Latin name ISS gives either a fund
/// or a share. `DUP` repeats one name in every column and `BLANK` has none at all.
const FUNDS: &str = r#"{"securities":{"columns":["SECID","SHORTNAME","SECNAME","LATNAME","STATUS"],"data":[
    ["AKMM","AKMM ETF","БПИФ Альфа Денежный рынок","AKMM ETF Money market","A"],
    ["AKMB","ETF AKMB","БПИФ Альфа Управляем облигации","ETF AKMB Alfa Managed Bonds","A"],
    ["AIIQ","AIIQ ETF","БПИФ Первая ИИнтеллект","AIIQ ETF AI","A"],
    ["GOLD","GOLD ETF","БПИФ ВИМ - Золото","GOLD ETF Gold Fund","A"],
    ["GAZP","Газпром","Газпром ПАО ао","Gazprom","A"],
    ["DUP","Дубль","Дубль","Дубль","A"],
    ["BLANK","","","","A"]]}}"#;

/// The index boards' long `NAME` beside the short `SHORTNAME` they list: the core and the Indices
/// tab call `MOEXOG` «Индекс МосБиржи нефти и газа», while the board's short name is «Индекс нефти
/// и газа» (checked 2026-12-06).
const SNDX_NAMED: &str = r#"{"securities":{"columns":["SECID","NAME","SHORTNAME"],"data":[
    ["MOEXOG","Индекс МосБиржи нефти и газа","Индекс нефти и газа"]]}}"#;

const RTSI_NAMED: &str = r#"{"securities":{"columns":["SECID","NAME","SHORTNAME"],"data":[
    ["MOEXBC","Индекс МосБиржи голубых фишек","Индекс голубых фишек"],
    ["AIMOEX","Индекс МосБиржи (агрегат)","Индекс МосБиржи (агрегат)"]]}}"#;

/// The RTSI board lists `RTSI` and `MOEXBC` (SNDX does not: checked 2026-12-06, SNDX holds the
/// other nine indices the app names) and hundreds of RTS indices it does not (`AIMOEX`).
const RTSI: &str = r#"{"securities":{"columns":["SECID","NAME","SHORTNAME"],"data":[
    ["RTSI","Индекс РТС","Индекс РТС"],
    ["MOEXBC","Индекс МосБиржи голубых фишек","Индекс МосБиржи голубых фишек"],
    ["AIMOEX","Индекс МосБиржи (агрегат)","Индекс МосБиржи (агрегат)"]]}}"#;

const QUOTES_SHARES: &str = r#"{
 "securities":{"columns":["SECID","SHORTNAME","PREVPRICE","STATUS"],"data":[
   ["SBER","Сбербанк",283.32,"A"],
   ["GAZP","Газпром",120.5,"A"],
   ["LKOH","Лукойл",6000.0,"A"],
   ["TSTA","Без времени",100.0,"A"],
   ["NOPE","Нет цены",null,"A"]]},
 "marketdata":{"columns":["SECID","LAST","BID","OFFER","VALTODAY","UPDATETIME","SYSTIME"],"data":[
   ["SBER",282.82,282.81,282.82,836509624.0,"16:39:08","2026-12-06 16:54:09"],
   ["GAZP",null,120.4,120.6,1000.0,"16:39:15","2026-12-06 16:54:15"],
   ["LKOH",null,null,null,0.0,"23:59:50","2026-12-07 00:05:00"],
   ["TSTA",101.0,null,null,10.0,"","2026-12-06 16:54:09"],
   ["NOPE",null,null,null,0.0,"06:27:54","2026-12-06 16:54:09"]]}}"#;

const QUOTES_SNDX: &str = r#"{
 "securities":{"columns":["SECID","NAME","SHORTNAME"],"data":[
   ["IMOEX","Индекс МосБиржи","Индекс МосБиржи"]]},
 "marketdata":{"columns":["SECID","LASTVALUE","CURRENTVALUE","OPENVALUE","VALTODAY","PREV_DAY_CLOSE","UPDATETIME","SYSTIME"],"data":[
   ["IMOEX",2271.86,2273.25,2275.95,2168905260.0,2275.51,"16:54:13","2026-12-06 16:54:13"]]}}"#;

const QUOTES_RTSI: &str = r#"{
 "securities":{"columns":["SECID","NAME","SHORTNAME"],"data":[
   ["RTSI","Индекс РТС","Индекс РТС"],
   ["MOEXBC","Индекс МосБиржи голубых фишек","Индекс МосБиржи голубых фишек"]]},
 "marketdata":{"columns":["SECID","LASTVALUE","CURRENTVALUE","OPENVALUE","VALTODAY","PREV_DAY_CLOSE","UPDATETIME","SYSTIME"],"data":[
   ["RTSI",1150.0,1152.5,1148.0,0.0,1145.0,"16:54:13","2026-12-06 16:54:13"],
   ["MOEXBC",3100.0,3105.0,3095.0,0.0,3090.0,"16:54:13","2026-12-06 16:54:13"]]}}"#;

/// A candle as ISS writes it: `begin` and `end` in Moscow time and the four prices around them.
struct Candle {
    begin: String,
    end: String,
    open: f64,
    close: f64,
    high: f64,
    low: f64,
    volume: f64,
}

impl Candle {
    fn new(begin: &str, open: f64, close: f64) -> Self {
        Self {
            begin: begin.to_owned(),
            end: begin.to_owned(),
            open,
            close,
            high: open.max(close),
            low: open.min(close),
            volume: 1.0,
        }
    }

    fn end(mut self, end: &str) -> Self {
        self.end = end.to_owned();
        self
    }

    fn range(mut self, high: f64, low: f64) -> Self {
        self.high = high;
        self.low = low;
        self
    }

    fn volume(mut self, volume: f64) -> Self {
        self.volume = volume;
        self
    }
}

/// An ISS `candles` answer, its columns in ISS's order (open and close before high and low) and
/// its rows in the order given.
fn candles(rows: &[Candle]) -> String {
    let data: Vec<String> = rows
        .iter()
        .map(|candle| {
            format!(
                "[{},{},{},{},0.0,{},\"{}\",\"{}\"]",
                candle.open,
                candle.close,
                candle.high,
                candle.low,
                candle.volume,
                candle.begin,
                candle.end
            )
        })
        .collect();
    format!(
        r#"{{"candles":{{"columns":["open","close","high","low","value","volume","begin","end"],"data":[{}]}}}}"#,
        data.join(",")
    )
}

fn day(year: i64, month: i64, date: i64) -> i64 {
    days_from_civil(year, month, date) * DAY
}

fn venue(rig: &Rig) -> Moex {
    Moex::new(&rig.context())
}

fn symbol(text: &str) -> VenueSymbol {
    VenueSymbol::new(DataSource::Moex, text)
}

/// Every board's list, as search downloads them. A board's market data is registered before these
/// when a test asks for quotes: its address is the longer one, so its route answers first.
fn lists(rig: &Rig) {
    rig.http
        .on(TQBR_LIST, SHARES)
        .on(SNDX_LIST, SNDX)
        .on(RTSI_LIST, RTSI);
}

/// How often a board's list was asked for (`.../securities.json` without market data).
fn list_asks(rig: &Rig, board: &str) -> usize {
    let board = format!("/boards/{board}/securities.json");
    rig.http
        .urls()
        .iter()
        .filter(|url| url.contains(&board) && !url.contains("marketdata"))
        .count()
}

/// How often a board's whole market data was asked for.
fn marketdata_asks(rig: &Rig, board: &str) -> usize {
    let board = format!("/boards/{board}/securities.json");
    rig.http
        .urls()
        .iter()
        .filter(|url| url.contains(&board) && url.contains("marketdata"))
        .count()
}

/// How often a board's whole market data was asked for on the transport's slow path.
fn slow_marketdata_asks(rig: &Rig, board: &str) -> usize {
    let board = format!("/boards/{board}/securities.json");
    rig.http
        .slow_urls()
        .iter()
        .filter(|url| url.contains(&board) && url.contains("marketdata"))
        .count()
}

fn parsed(body: &str, base: Timeframe) -> Vec<degenview_market_core::Kline> {
    super::klines::parse_candles(body, base, 500, None).expect("candles")
}

/// ISS as far as the paging tests need it: a candle history per market, answered the way the
/// gateway answers a page — the rows whose Moscow `begin` is not after `till`, newest first, 500
/// at a time, from the `start`-th row of that walk back. `start` is independent of `till`, as it
/// is at ISS, so pages are answered at any offset however many are in flight.
#[derive(Default)]
struct Iss {
    /// Opens (epoch ms, ascending) by `(SECID, interval)`.
    books: HashMap<(String, String), Vec<i64>>,
    /// The `till` of every candle request, in the order the requests were made.
    tills: Mutex<Vec<String>>,
    /// The `start` of every candle request, in the order the requests were made.
    starts: Mutex<Vec<usize>>,
    /// The `start` of one page that fails, if a test asks for a broken page.
    fails_at: Option<usize>,
    /// The `start` of a page ISS refuses with 429 once, as it does when a request comes too fast.
    rate_limited_once_at: Option<usize>,
    /// The `start` of a page ISS refuses with 429 however often it is asked.
    rate_limited_always_at: Option<usize>,
    /// How often each page's `start` was asked.
    asks: Mutex<HashMap<usize, usize>>,
}

impl Iss {
    fn book(mut self, secid: &str, interval: &str, opens: Vec<i64>) -> Self {
        self.books
            .insert((secid.to_owned(), interval.to_owned()), opens);
        self
    }

    /// The page at `start` fails with HTTP 500, as ISS does when it is having a bad minute.
    fn failing_at(mut self, start: usize) -> Self {
        self.fails_at = Some(start);
        self
    }

    /// The page at `start` is refused with 429 on its first ask and answered on its second.
    fn rate_limited_once_at(mut self, start: usize) -> Self {
        self.rate_limited_once_at = Some(start);
        self
    }

    /// The page at `start` is refused with 429 however often it is asked.
    fn rate_limited_always_at(mut self, start: usize) -> Self {
        self.rate_limited_always_at = Some(start);
        self
    }

    fn tills(&self) -> Vec<String> {
        lock(&self.tills).clone()
    }

    fn starts(&self) -> Vec<usize> {
        lock(&self.starts).clone()
    }

    fn answer(&self, url: &str) -> Result<String, http::Error> {
        let query = url.split_once('?').expect("a query").1;
        let param = |name: &str| {
            query
                .split('&')
                .find_map(|pair| pair.strip_prefix(name)?.strip_prefix('='))
                .map(decode)
        };
        let till = param("till").expect("a till");
        let interval = param("interval").expect("an interval");
        let start: usize = param("start").map_or(0, |start| start.parse().expect("a start"));
        let secid = url
            .split("/securities/")
            .nth(1)
            .and_then(|rest| rest.split('/').next())
            .expect("a SECID");
        lock(&self.tills).push(till.clone());
        lock(&self.starts).push(start);
        let asked = {
            let mut asks = lock(&self.asks);
            let asked = asks.entry(start).or_insert(0);
            *asked += 1;
            *asked
        };
        if self.fails_at == Some(start) {
            return Err(http::Error::Status(500));
        }
        if self.rate_limited_always_at == Some(start)
            || (self.rate_limited_once_at == Some(start) && asked == 1)
        {
            return Err(http::Error::Status(429));
        }
        let naive_till = parse_timestamp(&till).expect("a till");
        let opens = self
            .books
            .get(&(secid.to_owned(), interval.clone()))
            .unwrap_or_else(|| panic!("no history for {secid} {interval}"));
        let rows: Vec<String> = opens
            .iter()
            .rev()
            .filter(|open| begin_naive(**open, &interval) <= naive_till)
            .skip(start)
            .take(500)
            .map(|open| row(*open, &interval))
            .collect();
        Ok(format!(
            r#"{{"candles":{{"columns":["open","close","high","low","value","volume","begin","end"],"data":[{}]}}}}"#,
            rows.join(",")
        ))
    }
}

impl http::Http for Iss {
    fn get(&self, request: &Request<'_>) -> Result<String, http::Error> {
        self.answer(request.url)
    }

    fn get_bytes(&self, request: &Request<'_>) -> Result<Vec<u8>, http::Error> {
        Ok(self.answer(request.url)?.into_bytes())
    }

    fn get_raw(&self, request: &Request<'_>) -> Result<http::Answer, http::Error> {
        Ok(http::Answer {
            status: 200,
            body: self.answer(request.url)?,
            set_cookies: Vec::new(),
        })
    }

    fn post_json(&self, _: &Request<'_>, _: &str) -> Result<http::Answer, http::Error> {
        unreachable!("ISS is read with GET")
    }
}

/// The naive Moscow stamp of a bar's `begin`, which is what ISS compares with `till`: a day is
/// stamped at 00:00 MSK of its date (the digits of the app's UTC midnight), an intraday bar three
/// hours after its instant.
fn begin_naive(open: i64, interval: &str) -> i64 {
    match interval {
        "24" | "7" | "31" => open,
        _ => open + MSK_OFFSET_MS,
    }
}

/// One row of [`Iss`]'s answer, in ISS's column order.
fn row(open: i64, interval: &str) -> String {
    let begin = match interval {
        "24" | "7" | "31" => msk_text(open - MSK_OFFSET_MS),
        _ => msk_text(open),
    };
    format!("[1.0,2.0,2.0,1.0,0.0,1.0,\"{begin}\",\"{begin}\"]")
}

/// `%20`, `%3A` and the rest of an escaped query back to text.
fn decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::new();
    let mut index = 0;
    while index < bytes.len() {
        if bytes[index] == b'%' && index + 2 < bytes.len() {
            let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).unwrap_or("");
            if let Ok(byte) = u8::from_str_radix(hex, 16) {
                out.push(byte);
                index += 3;
                continue;
            }
        }
        out.push(bytes[index]);
        index += 1;
    }
    String::from_utf8(out).expect("escaped text")
}

/// A venue over `iss`, with the rig's cache, clock and registry: the real pager against a gateway
/// that answers like ISS.
fn venue_with(rig: &Rig, iss: Arc<Iss>) -> Moex {
    let context = MarketContext {
        http: iss,
        socket: rig.socket.clone(),
        gateway: rig.gateway.clone(),
        clock: rig.clock.clone(),
        credentials: rig.credentials.clone(),
        cache: rig.cache.clone(),
        archive: rig.archive.clone(),
        ledger: rig.ledger.clone(),
        diagnostics: rig.diagnostics.clone(),
        catalogs: rig.catalogs.clone(),
        legs: rig.legs.clone(),
        series: rig.series.clone(),
        terminal: rig.terminal.clone(),
        dxlink: rig.dxlink.clone(),
    };
    Moex::new(&context)
}

fn minute_history(last: i64, count: usize) -> Vec<i64> {
    (0..count as i64)
        .rev()
        .map(|index| last - index * MINUTE)
        .collect()
}

fn day_history(newest: i64, count: usize) -> Vec<i64> {
    (0..count as i64)
        .rev()
        .map(|index| newest - index * DAY)
        .collect()
}

#[test]
fn the_three_boards_are_downloaded_once_and_searched_by_secid_or_name() {
    let rig = Rig::new();
    lists(&rig);
    let moex = venue(&rig);

    // The Latin SECID, its Russian name and a separated spelling all find the share, labelled as
    // Alpaca labels one.
    for query in ["sber", " SBER ", "сбербанк", "сбер банк"] {
        let found = moex.search_tickers(query).expect("hits").hits;
        let symbols: Vec<&str> = found.iter().map(|hit| hit.full_symbol.as_str()).collect();
        assert!(symbols.contains(&"SBER"), "{query}: {symbols:?}");
        let sber = found
            .iter()
            .find(|hit| hit.full_symbol == "SBER")
            .expect("SBER");
        assert_eq!(sber.symbol, "SBER — Сбербанк", "{query}");
        assert_eq!(sber.source, DataSource::Moex);
        assert_eq!(sber.names.base.as_deref(), Some("Сбербанк"));
        assert_eq!(sber.names.quote, None);
    }
    // A separator the SECID does not carry is dropped before the match.
    for query in ["sber-p", "sberp", "сбербанк-п"] {
        let found = moex.search_tickers(query).expect("hits").hits;
        let symbols: Vec<&str> = found.iter().map(|hit| hit.full_symbol.as_str()).collect();
        assert!(symbols.contains(&"SBERP"), "{query}: {symbols:?}");
    }
    for (query, symbol) in [
        ("imoex", "IMOEX"),
        ("мосбиржи", "IMOEX"),
        ("rtsi", "RTSI"),
        ("moexbc", "MOEXBC"),
    ] {
        let found = moex.search_tickers(query).expect("hits").hits;
        assert!(
            found.iter().any(|hit| hit.full_symbol == symbol),
            "{query} does not find {symbol}"
        );
    }

    // The lists are asked once each, in board order.
    let sent = rig.http.sent();
    assert_eq!(sent.len(), 3, "one list each, downloaded once");
    assert_eq!(sent[0].url, format!("{ISS}{TQBR_LIST}"));
    assert_eq!(sent[1].url, format!("{ISS}{SNDX_LIST}"));
    assert_eq!(sent[2].url, format!("{ISS}{RTSI_LIST}"));
    assert_eq!(sent[0].max_body_bytes, Some(8 * 1024 * 1024));
    assert_eq!(sent[0].retry, http::Retry::Transient);

    // A security that does not trade today is not on the list.
    assert!(moex.search_tickers("scft").expect("hits").hits.is_empty());
    // Nor is an index the app does not name, though the boards list several hundred.
    for query in ["moexbmi", "mrbc", "aimoex"] {
        assert!(
            moex.search_tickers(query).expect("hits").hits.is_empty(),
            "{query} is not an index of this build"
        );
    }
}

#[test]
fn a_fund_is_found_by_its_russian_names_and_shown_by_its_latin_one() {
    let rig = Rig::new();
    rig.http.on(TQBR_LIST, FUNDS);
    rig.http.on(SNDX_LIST, SNDX_NAMED);
    rig.http.on(RTSI_LIST, RTSI_NAMED);
    let moex = venue(&rig);

    // A fund's ticker is its Latin `SHORTNAME`, and it is what the hit is labelled by; its Russian
    // name is the `SECNAME`, which is matched beside it.
    for query in ["AKMM", "akmm", "БПИФ", "Альфа", "Денежный рынок"] {
        let hits = moex.search_tickers(query).expect("hits").hits;
        let symbols: Vec<&str> = hits.iter().map(|hit| hit.symbol.as_str()).collect();
        let hit = hits
            .iter()
            .find(|hit| hit.full_symbol == "AKMM")
            .unwrap_or_else(|| panic!("{query} does not find AKMM: {symbols:?}"));
        assert_eq!(hit.symbol, "AKMM — AKMM ETF", "{query}");
        assert_eq!(hit.names.base.as_deref(), Some("AKMM ETF"), "{query}");
    }
    // ISS's Latin `LATNAME` is searched too: `Alfa` finds the fund that carries it, `Money market`
    // the one that spells its Russian name so.
    let named = |query: &str, secid: &str| {
        moex.search_tickers(query)
            .expect("hits")
            .hits
            .iter()
            .any(|hit| hit.full_symbol == secid)
    };
    assert!(
        named("Alfa", "AKMB"),
        "AKMB's LATNAME is Alfa Managed Bonds"
    );
    assert!(named("Money market", "AKMM"));
    assert!(
        named("gazprom", "GAZP"),
        "a share's LATNAME is searched as well, though its Russian name is shown"
    );

    // The names are kept with the list: a relaunch reads them from the cache and searches as well.
    let relaunched = venue(&rig);
    assert!(
        relaunched
            .search_tickers("БПИФ")
            .expect("hits")
            .hits
            .iter()
            .any(|hit| hit.full_symbol == "AKMM")
    );
    assert_eq!(list_asks(&rig, "TQBR"), 1, "the list is the cache's");
}

#[test]
fn an_index_is_shown_by_the_long_name_and_found_by_the_short_one() {
    let rig = Rig::new();
    rig.http.on(TQBR_LIST, FUNDS);
    rig.http.on(SNDX_LIST, SNDX_NAMED);
    rig.http.on(RTSI_LIST, RTSI_NAMED);
    let moex = venue(&rig);

    // The name the core and the Indices tab show is the hit's; the board's short name finds it too.
    for query in [
        "MOEXOG",
        "Индекс МосБиржи нефти",
        "Индекс нефти и газа",
        "нефти и газа",
    ] {
        let hits = moex.search_tickers(query).expect("hits").hits;
        let symbols: Vec<&str> = hits.iter().map(|hit| hit.symbol.as_str()).collect();
        let hit = hits
            .iter()
            .find(|hit| hit.full_symbol == "MOEXOG")
            .unwrap_or_else(|| panic!("{query} does not find MOEXOG: {symbols:?}"));
        assert_eq!(
            hit.symbol, "MOEXOG — Индекс МосБиржи нефти и газа",
            "{query}"
        );
        assert_eq!(
            hit.names.base.as_deref(),
            Some("Индекс МосБиржи нефти и газа"),
            "{query}"
        );
    }
    // The RTSI board's indices are named the same way.
    let hits = moex.search_tickers("голубых фишек").expect("hits").hits;
    assert_eq!(
        hits.iter()
            .find(|hit| hit.full_symbol == "MOEXBC")
            .map(|hit| hit.symbol.as_str()),
        Some("MOEXBC — Индекс МосБиржи голубых фишек")
    );
    // An index the app does not name is still left out, though its names match.
    assert!(
        moex.search_tickers("агрегат")
            .expect("hits")
            .hits
            .is_empty(),
        "AIMOEX is not an index of this build"
    );
}

#[test]
fn names_that_repeat_or_are_blank_leave_one_market_with_one_name() {
    let rig = Rig::new();
    rig.http.on(TQBR_LIST, FUNDS);
    rig.http.on(SNDX_LIST, SNDX_NAMED);
    rig.http.on(RTSI_LIST, RTSI_NAMED);
    let moex = venue(&rig);

    // One name in every column is one hit under it, not three.
    let hits = moex.search_tickers("дубль").expect("hits").hits;
    assert_eq!(
        hits.iter()
            .filter(|hit| hit.full_symbol == "DUP")
            .map(|hit| hit.symbol.as_str())
            .collect::<Vec<_>>(),
        ["DUP — Дубль"]
    );
    // No name at all leaves the SECID as the name.
    let hits = moex.search_tickers("blank").expect("hits").hits;
    assert_eq!(
        hits.iter()
            .find(|hit| hit.full_symbol == "BLANK")
            .map(|hit| hit.symbol.as_str()),
        Some("BLANK — BLANK")
    );
}

#[test]
fn an_empty_query_lists_nothing_and_asks_for_nothing() {
    for query in ["", "   ", "-/"] {
        let rig = Rig::new();
        let found = venue(&rig).search_tickers(query).expect("no hits");
        assert!(found.hits.is_empty(), "{query:?}");
        assert!(rig.http.urls().is_empty(), "{query:?}");
    }
}

#[test]
fn a_query_that_matches_nothing_is_no_hits() {
    let rig = Rig::new();
    lists(&rig);
    let found = venue(&rig).search_tickers("zzzz").expect("no hits").hits;
    assert!(found.is_empty());
    assert_eq!(
        list_asks(&rig, "TQBR") + list_asks(&rig, "SNDX") + list_asks(&rig, "RTSI"),
        3
    );
}

#[test]
fn a_secid_listed_on_both_boards_stays_a_share() {
    let rig = Rig::new();
    rig.http.on(TQBR_LIST, SHARES);
    rig.http.on(
        SNDX_LIST,
        r#"{"securities":{"columns":["SECID","NAME","SHORTNAME"],"data":[
            ["SBER","Индекс Сбера","Сбер"],
            ["IMOEX","Индекс МосБиржи","Индекс МосБиржи"]]}}"#,
    );
    rig.http.on(RTSI_LIST, RTSI);
    let moex = venue(&rig);
    let hits = moex.search_tickers("sber").expect("hits").hits;
    let shares: Vec<_> = hits
        .iter()
        .filter(|hit| hit.full_symbol == "SBER")
        .collect();
    assert_eq!(shares.len(), 1, "SBER is listed once");
    assert_eq!(shares[0].names.base.as_deref(), Some("Сбербанк"));

    assert_eq!(moex.kind_of("sber"), Kind::Share);
    assert_eq!(moex.kind_of("IMOEX"), Kind::Index);
    assert_eq!(
        moex.kind_of("NOSUCH"),
        Kind::Share,
        "an unlisted SECID is charted as a share when the lists are not to be trusted with it"
    );
}

#[test]
fn a_board_that_fails_fails_the_list_and_is_asked_again() {
    let rig = Rig::new();
    rig.http.on_raw(TQBR_LIST, 500, "", &[]);
    rig.http.on_raw(TQBR_LIST, 500, "", &[]);
    rig.http.on(SNDX_LIST, SNDX);
    let moex = venue(&rig);

    let error = moex.search_tickers("sber").expect_err("no list");
    assert_eq!(error.kind, ErrorKind::Transport(http::Error::Status(500)));
    // The half list is not kept: the next search asks again.
    moex.search_tickers("sber").expect_err("no list");
    assert_eq!(
        list_asks(&rig, "TQBR"),
        2,
        "asked again, not served from a cache"
    );
    assert_eq!(
        list_asks(&rig, "SNDX"),
        0,
        "the first failure stops the download"
    );

    // A failure of an index board fails the list too, though the shares came back.
    let rig = Rig::new();
    rig.http.on(TQBR_LIST, SHARES);
    rig.http.on(TQBR_LIST, SHARES);
    rig.http.on(SNDX_LIST, SNDX);
    rig.http.on(SNDX_LIST, SNDX);
    rig.http.on_raw(RTSI_LIST, 500, "", &[]);
    rig.http.on_raw(RTSI_LIST, 500, "", &[]);
    let moex = venue(&rig);
    moex.search_tickers("sber").expect_err("no list");
    moex.search_tickers("sber").expect_err("no list");
    assert_eq!(
        list_asks(&rig, "TQBR"),
        2,
        "the shares are not cached either"
    );
    assert_eq!(list_asks(&rig, "SNDX"), 2);
    assert_eq!(list_asks(&rig, "RTSI"), 2);
}

#[test]
fn a_board_that_answers_with_no_rows_fails_the_list_and_is_asked_again() {
    let rig = Rig::new();
    let empty = r#"{"securities":{"columns":["SECID","SHORTNAME","SECNAME","PREVPRICE","STATUS"],"data":[]}}"#;
    // ISS answers a board it cannot serve with 200 and no rows; the two index boards are fine.
    rig.http.on(TQBR_LIST, empty);
    rig.http.on(TQBR_LIST, empty);
    rig.http.on(SNDX_LIST, SNDX);
    rig.http.on(SNDX_LIST, SNDX);
    rig.http.on(RTSI_LIST, RTSI);
    rig.http.on(RTSI_LIST, RTSI);
    let moex = venue(&rig);

    let error = moex.search_tickers("sber").expect_err("no shares");
    assert!(matches!(error.kind, ErrorKind::Malformed(_)), "{error:?}");
    // Nothing of the round is kept: not the full index boards either, so the next search asks
    // the same empty board again instead of serving a market without its shares for a day.
    moex.search_tickers("sber").expect_err("no shares");
    assert_eq!(list_asks(&rig, "TQBR"), 2, "asked again, not cached");
    assert_eq!(
        list_asks(&rig, "SNDX"),
        0,
        "the first failure stops the download"
    );
    assert_eq!(list_asks(&rig, "RTSI"), 0);
}

#[test]
fn an_unknown_secid_fails_the_chart_once_search_keeps_the_list() {
    let rig = Rig::new();
    lists(&rig);
    let moex = venue(&rig);
    // The list is search's to download; a chart reads it from there.
    assert!(!moex.search_tickers("sber").expect("hits").hits.is_empty());
    assert_eq!(list_asks(&rig, "TQBR"), 1);
    let error = moex
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBERN"),
            Timeframe::MINUTE_1,
            10,
        ))
        .expect_err("an unknown SECID");
    assert_eq!(error.kind, ErrorKind::UnknownSymbol);
    assert_eq!(
        list_asks(&rig, "TQBR"),
        1,
        "one look at the list, shared with search"
    );
    assert!(
        rig.http
            .urls()
            .iter()
            .all(|url| !url.contains("candles.json")),
        "no request for a SECID the board does not list"
    );
}

#[test]
fn a_chart_downloads_no_catalog_before_a_search_asks_for_one() {
    let rig = Rig::new();
    lists(&rig);
    rig.http.on(
        "candles.json",
        &candles(&[Candle::new("2026-11-16 14:59:00", 1.0, 2.0)]),
    );
    let candles = venue(&rig)
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            1,
        ))
        .expect("candles");
    assert_eq!(candles.len(), 1);
    // Without a list, a SECID is taken as a share: the chart asks TQBR for candles and the boards
    // for nothing. Three lists take seconds, and a chart must not wait for them.
    let urls = rig.http.urls();
    assert!(
        urls.iter()
            .any(|url| url.contains("/markets/shares/boards/TQBR/securities/SBER/candles.json")),
        "{urls:?}"
    );
    assert!(
        urls.iter().all(|url| !url.ends_with("securities.json")),
        "no board's list is downloaded for a chart: {urls:?}"
    );
}

#[test]
fn a_restart_reads_the_catalog_from_the_disk_without_downloading() {
    let rig = Rig::new();
    lists(&rig);
    venue(&rig).search_tickers("sber").expect("hits");
    assert_eq!(
        list_asks(&rig, "TQBR") + list_asks(&rig, "SNDX") + list_asks(&rig, "RTSI"),
        3
    );

    // A second venue over the same cache is a relaunch: nothing is in memory, the list is on disk.
    let relaunched = venue(&rig);
    let error = relaunched
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBERN"),
            Timeframe::MINUTE_1,
            10,
        ))
        .expect_err("the list on disk lacks SBERN");
    assert_eq!(error.kind, ErrorKind::UnknownSymbol);
    assert_eq!(
        list_asks(&rig, "TQBR") + list_asks(&rig, "SNDX") + list_asks(&rig, "RTSI"),
        3,
        "peek reads the disk and asks the boards for nothing"
    );
}

#[test]
fn a_chart_before_the_lists_can_be_had_is_a_share() {
    let rig = Rig::new();
    let error = venue(&rig)
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            10,
        ))
        .expect_err("no candles recorded, no candles");
    assert_ne!(error.kind, ErrorKind::UnknownSymbol);
    assert!(
        rig.http
            .urls()
            .iter()
            .any(|url| url.contains("/markets/shares/boards/TQBR/securities/SBER/candles.json")),
        "a share is tried on TQBR when no list says otherwise"
    );
    assert!(
        rig.http
            .urls()
            .iter()
            .all(|url| !url.ends_with("securities.json")),
        "no catalog is downloaded to decide it"
    );
}

#[test]
fn every_index_the_core_names_is_asked_on_sndx_without_a_list() {
    let rig = Rig::new();
    rig.http.on(
        "candles.json",
        &candles(&[Candle::new("2026-11-16 14:59:00", 1.0, 2.0)]),
    );
    rig.http.on(
        "candles.json",
        &candles(&[Candle::new("2026-11-16 14:59:00", 1.0, 2.0)]),
    );
    let moex = venue(&rig);
    for index in MOEX_INDICES {
        assert_eq!(moex.kind_of(index.symbol), Kind::Index, "{}", index.symbol);
        assert_eq!(
            moex.kind_of(&index.symbol.to_lowercase()),
            Kind::Index,
            "{} in another case",
            index.symbol
        );
    }
    for id in ["IMOEX", "RGBI"] {
        moex.fetch_candles(&CandleRequest::latest(&symbol(id), Timeframe::MINUTE_1, 1))
            .expect("candles");
    }
    let urls = rig.http.urls();
    let asked: Vec<&String> = urls
        .iter()
        .filter(|url| url.contains("candles.json"))
        .collect();
    assert_eq!(asked.len(), 2);
    assert!(
        asked[0].contains("/markets/index/boards/SNDX/securities/IMOEX/"),
        "{}",
        asked[0]
    );
    assert!(
        asked[1].contains("/markets/index/boards/SNDX/securities/RGBI/"),
        "{}",
        asked[1]
    );
    assert_eq!(
        list_asks(&rig, "TQBR") + list_asks(&rig, "SNDX") + list_asks(&rig, "RTSI"),
        0
    );
}

#[test]
fn a_day_a_week_and_a_month_open_at_utc_midnight_of_the_msk_date() {
    let daily = parsed(
        &candles(&[Candle::new("2026-12-06 00:00:00", 283.29, 282.79)
            .range(283.32, 282.52)
            .end("2026-12-06 17:02:16")]),
        Timeframe::DAY_1,
    );
    assert_eq!(daily.len(), 1);
    assert_eq!(daily[0].open_time, day(2026, 12, 6));
    assert_eq!(daily[0].close_time, day(2026, 12, 7) - 1);
    // The columns are open, close, high and low in that order, and are read by name.
    assert_eq!(
        (daily[0].open, daily[0].close, daily[0].high, daily[0].low),
        (283.29, 282.79, 283.32, 282.52)
    );

    let weekly = parsed(
        &candles(&[Candle::new("2026-11-30 00:00:00", 288.6, 282.81)]),
        Timeframe::WEEK_1,
    );
    assert_eq!(
        weekly[0].open_time,
        day(2026, 11, 30),
        "the Monday of that date"
    );
    assert_eq!(weekly[0].close_time, day(2026, 12, 7) - 1);

    let monthly = parsed(
        &candles(&[Candle::new("2026-12-01 00:00:00", 287.69, 282.81)]),
        Timeframe::MONTH_1,
    );
    assert_eq!(
        monthly[0].open_time,
        day(2026, 12, 1),
        "the 1st of that date"
    );
    assert_eq!(monthly[0].close_time, day(2027, 1, 1) - 1);
}

#[test]
fn an_intraday_stamp_is_the_true_instant_three_hours_behind_moscow() {
    let minute = parsed(
        &candles(&[
            // The `end` is absurd on purpose: it is never read.
            Candle::new("2026-12-06 16:45:00", 282.92, 282.74).end("1999-01-01 00:00:00"),
        ]),
        Timeframe::MINUTE_1,
    );
    let open = day(2026, 12, 6) + 13 * 3_600_000 + 45 * MINUTE;
    assert_eq!(minute[0].open_time, open);
    assert_eq!(minute[0].close_time, open + MINUTE - 1);

    let hour = parsed(
        &candles(&[Candle::new("2026-12-06 15:00:00", 282.92, 282.74)]),
        Timeframe::HOUR_1,
    );
    assert_eq!(hour[0].open_time, day(2026, 12, 6) + 12 * 3_600_000);
    assert_eq!(hour[0].close_time, day(2026, 12, 6) + 13 * 3_600_000 - 1);
}

#[test]
fn a_ten_minute_bar_off_the_grid_is_left_out() {
    // 16:45 Moscow is 13:45 UTC, which is no ten-minute bucket (13:40 and 13:50 are).
    let ten = parsed(
        &candles(&[
            Candle::new("2026-12-06 16:45:00", 1.0, 2.0),
            Candle::new("2026-12-06 16:40:00", 1.0, 2.0),
        ]),
        Timeframe::parse("10m").expect("a length"),
    );
    assert_eq!(ten.len(), 1);
    assert_eq!(
        ten[0].open_time,
        day(2026, 12, 6) + 13 * 3_600_000 + 40 * MINUTE
    );
}

#[test]
fn a_page_is_asked_with_its_interval_reverse_and_a_moscow_till() {
    let rig = Rig::new();
    lists(&rig);
    rig.http.on(
        "candles.json",
        &candles(&[Candle::new("2026-11-16 14:59:00", 1.0, 2.0)]),
    );
    let candles = venue(&rig)
        .fetch_candles(&CandleRequest::latest(
            &symbol("sber"),
            Timeframe::MINUTE_1,
            1,
        ))
        .expect("candles");
    assert_eq!(candles.len(), 1);
    let asked = rig
        .http
        .sent()
        .into_iter()
        .find(|sent| sent.url.contains("candles.json"))
        .expect("a candle request");
    assert_eq!(
        asked.url,
        format!(
            "{ISS}/engines/stock/markets/shares/boards/TQBR/securities/SBER/candles.json?iss.meta=off&iss.only=candles&candles.columns=begin,open,close,high,low,volume&interval=1&iss.reverse=true&till={}",
            encode_component(&msk_text(NOON))
        )
    );
    assert_eq!(asked.retry, http::Retry::Transient);
}

#[test]
fn a_page_asks_for_the_six_columns_it_reads() {
    let rig = Rig::new();
    lists(&rig);
    rig.http.on(
        "candles.json",
        &candles(&[Candle::new("2026-11-16 14:59:00", 1.0, 2.0)]),
    );
    venue(&rig)
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            1,
        ))
        .expect("candles");
    let asked = rig
        .http
        .urls()
        .into_iter()
        .find(|url| url.contains("candles.json"))
        .expect("a candle request");
    // ISS answers eight columns; `value` (an index's turnover) and `end` (which drifts on the
    // forming bar) are never read, so the page does not carry them.
    assert!(
        asked.contains("&candles.columns=begin,open,close,high,low,volume&"),
        "{asked}"
    );

    // The answer is read by name, so the six projected columns give the same candles as the eight.
    let projected = super::klines::parse_candles(
        r#"{"candles":{"columns":["begin","open","close","high","low","volume"],"data":[
            ["2026-12-06 16:45:00",282.92,282.74,283.32,282.52,10.0],
            ["2026-12-06 16:44:00",282.80,282.92,282.95,282.75,12.0]]}}"#,
        Timeframe::MINUTE_1,
        500,
        None,
    )
    .expect("candles");
    let eight = parsed(
        &candles(&[
            Candle::new("2026-12-06 16:45:00", 282.92, 282.74)
                .range(283.32, 282.52)
                .end("1999-01-01 00:00:00")
                .volume(10.0),
            Candle::new("2026-12-06 16:44:00", 282.80, 282.92)
                .range(282.95, 282.75)
                .volume(12.0),
        ]),
        Timeframe::MINUTE_1,
    );
    assert_eq!(projected.len(), 2);
    assert_eq!(
        projected
            .iter()
            .map(|candle| (
                candle.open_time,
                candle.close_time,
                candle.open,
                candle.high,
                candle.low,
                candle.close,
                candle.volume
            ))
            .collect::<Vec<_>>(),
        eight
            .iter()
            .map(|candle| (
                candle.open_time,
                candle.close_time,
                candle.open,
                candle.high,
                candle.low,
                candle.close,
                candle.volume
            ))
            .collect::<Vec<_>>(),
        "the projection drops two columns the parse never reads"
    );
}

#[test]
fn a_cancelled_fetch_asks_no_page_and_stops_between_pages() {
    let last = NOON - MINUTE;
    let imoex = symbol("IMOEX");

    // Cancelled before start: no page is asked.
    let rig = Rig::new();
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 100)));
    let cancelled = AtomicBool::new(true);
    let check = || cancelled.load(Ordering::Acquire);
    let cancel = Cancel::new(&check);
    let request = CandleRequest::latest(&imoex, Timeframe::MINUTE_1, 100).with_cancel(Some(cancel));
    let error = venue_with(&rig, iss.clone())
        .fetch_candles(&request)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert!(iss.tills().is_empty());

    // A single page answered: abandonment after it returns interrupted, not a series.
    let rig = Rig::new();
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 100)));
    let is = iss.clone();
    let check = move || !is.tills().is_empty();
    let cancel = Cancel::new(&check);
    let request = CandleRequest::latest(&imoex, Timeframe::MINUTE_1, 100).with_cancel(Some(cancel));
    let error = venue_with(&rig, iss.clone())
        .fetch_candles(&request)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert_eq!(iss.tills().len(), 1);

    // A ten-page request: once the first page has been answered the rest are not asked.
    let rig = Rig::new();
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 5_000)));
    let is = iss.clone();
    let check = move || !is.tills().is_empty();
    let cancel = Cancel::new(&check);
    let request =
        CandleRequest::latest(&imoex, Timeframe::MINUTE_1, 5_000).with_cancel(Some(cancel));
    let error = venue_with(&rig, iss.clone())
        .fetch_candles(&request)
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    let asked = iss.tills().len();
    assert!(
        (1..10).contains(&asked),
        "only the pages already in flight were asked: {asked}"
    );
}

#[test]
fn a_longer_request_pages_from_one_till_by_each_page_start() {
    let rig = Rig::new();
    let last = NOON - MINUTE;
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 700)));
    let candles = venue_with(&rig, iss.clone())
        .fetch_candles(&CandleRequest::latest(
            &symbol("IMOEX"),
            Timeframe::MINUTE_1,
            700,
        ))
        .expect("candles");
    assert_eq!(candles.len(), 700);
    assert_eq!(
        candles.first().map(|candle| candle.open_time),
        Some(last - 699 * MINUTE)
    );
    assert_eq!(candles.last().map(|candle| candle.open_time), Some(last));
    assert!(
        candles
            .windows(2)
            .all(|pair| pair[0].open_time < pair[1].open_time),
        "no duplicate and no gap"
    );
    // Both pages walk back from one `till`, and their `start` is just their offset in that walk:
    // the second page is not asked from the cursor of the first.
    assert_eq!(iss.tills(), [msk_text(NOON), msk_text(NOON)]);
    let mut starts = iss.starts();
    starts.sort_unstable();
    assert_eq!(starts, [0, 500]);
}

#[test]
fn a_latest_series_is_served_from_the_disk_by_a_second_venue() {
    let rig = Rig::new();
    let last = NOON - MINUTE;
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 700)));
    let imoex = symbol("IMOEX");
    let request = CandleRequest::latest(&imoex, Timeframe::MINUTE_1, 700);
    let first = venue_with(&rig, iss.clone())
        .fetch_candles(&request)
        .expect("candles");
    assert_eq!(first.len(), 700);
    assert_eq!(iss.starts().len(), 2, "two pages of the first request");

    // A second venue over the same cache is a relaunch: the series is on the disk, and not one
    // page is asked again.
    let second = venue_with(&rig, iss.clone())
        .fetch_candles(&request)
        .expect("candles");
    assert_eq!(second, first);
    assert_eq!(iss.starts().len(), 2, "a series on the disk asks nothing");

    // Another count is another key: the series of 700 does not answer a chart of 300.
    let shorter = venue_with(&rig, iss.clone())
        .fetch_candles(&CandleRequest::latest(&imoex, Timeframe::MINUTE_1, 300))
        .expect("candles");
    assert_eq!(shorter.len(), 300);
    assert_eq!(iss.starts().len(), 3, "another count is another series");
}

#[test]
fn a_cache_that_knows_nothing_asks_iss_again() {
    let rig = Rig::new();
    let last = NOON - MINUTE;
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 700)));
    let imoex = symbol("IMOEX");
    let request = CandleRequest::latest(&imoex, Timeframe::MINUTE_1, 700);
    venue_with(&rig, iss.clone())
        .fetch_candles(&request)
        .expect("candles");
    assert_eq!(iss.starts().len(), 2);

    // A cache the user cleared holds nothing: the pages are asked again, and the answer is kept
    // for the next launch as before.
    let cleared = Rig::new();
    let candles = venue_with(&cleared, iss.clone())
        .fetch_candles(&request)
        .expect("candles");
    assert_eq!(candles.len(), 700);
    assert_eq!(iss.starts().len(), 4, "a cache with nothing in it asks ISS");
    venue_with(&cleared, iss.clone())
        .fetch_candles(&request)
        .expect("candles");
    assert_eq!(
        iss.starts().len(),
        4,
        "the second venue wrote the series again"
    );
}

#[test]
fn a_range_is_neither_read_from_the_disk_nor_written_to_it() {
    let rig = Rig::new();
    let last = NOON - MINUTE;
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 2_400)));
    let venue = venue_with(&rig, iss.clone());
    let imoex = symbol("IMOEX");
    let latest = CandleRequest::latest(&imoex, Timeframe::MINUTE_1, 700);
    venue.fetch_candles(&latest).expect("candles");
    let asked = iss.starts().len();

    // A range of the same market is read from ISS, not from the newest series the disk holds.
    let range = CandleRequest::between(
        &imoex,
        Timeframe::MINUTE_1,
        NOON - 1_400 * MINUTE,
        NOON,
        700,
    );
    venue.fetch_candles(&range).expect("candles");
    assert!(iss.starts().len() > asked, "a range asks its pages");

    // And it wrote nothing: with a fresh cache a range asks the same pages, and the newest series
    // of the same count is asked for afterwards as if the range had never run.
    let cleared = Rig::new();
    let fresh = venue_with(&cleared, iss.clone());
    let asked = iss.starts().len();
    fresh.fetch_candles(&range).expect("candles");
    let after_range = iss.starts().len();
    assert!(after_range > asked, "the range's pages are asked");
    fresh.fetch_candles(&latest).expect("candles");
    assert!(
        iss.starts().len() > after_range,
        "a range leaves no `latest-700` series behind"
    );
}

#[test]
fn an_empty_answer_is_not_kept_on_the_disk() {
    let rig = Rig::new();
    lists(&rig);
    rig.http.on("candles.json", &candles(&[]));
    rig.http.on("candles.json", &candles(&[]));
    let sber = symbol("SBER");
    let request = CandleRequest::latest(&sber, Timeframe::MINUTE_1, 10);
    assert!(
        venue(&rig)
            .fetch_candles(&request)
            .expect("no candles")
            .is_empty()
    );
    assert!(
        venue(&rig)
            .fetch_candles(&request)
            .expect("no candles")
            .is_empty()
    );
    assert_eq!(
        rig.http
            .urls()
            .iter()
            .filter(|url| url.contains("candles.json"))
            .count(),
        2,
        "an empty answer is asked again, not served from the disk"
    );
}

#[test]
fn a_day_history_pages_from_one_till_three_hours_back() {
    let rig = Rig::new();
    let newest = day(2026, 11, 16);
    let iss = Arc::new(Iss::default().book("IMOEX", "24", day_history(newest, 700)));
    let candles = venue_with(&rig, iss.clone())
        .fetch_candles(&CandleRequest::latest(
            &symbol("IMOEX"),
            Timeframe::DAY_1,
            700,
        ))
        .expect("candles");
    assert_eq!(candles.len(), 700, "a full page, not one day short");
    assert_eq!(
        candles.first().map(|candle| candle.open_time),
        Some(newest - 699 * DAY)
    );
    assert_eq!(candles.last().map(|candle| candle.open_time), Some(newest));
    assert!(
        candles
            .windows(2)
            .all(|pair| pair[0].open_time < pair[1].open_time),
        "the day the request ends at is not repeated"
    );
    // A day's cursor is three hours back: ISS stamps the day at 00:00 MSK and the app opens it at
    // 00:00 UTC, so without that shift the inclusive `till` still holds the day the request ends
    // at. Both pages of the request share that cursor; only their `start` differs.
    let till = msk_text(NOON - MSK_OFFSET_MS);
    assert_eq!(iss.tills(), [till.clone(), till]);
    let mut starts = iss.starts();
    starts.sort_unstable();
    assert_eq!(starts, [0, 500]);
}

#[test]
fn a_long_fifteen_minute_request_asks_every_page_from_its_own_start() {
    let rig = Rig::new();
    // Fifteen minutes have no native length at ISS: the fold asks 1m bars, one more bucket than
    // the chart shows, so 301 * 15 = 4,515 rows — ten pages of 500.
    let last = NOON - MINUTE;
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 6_000)));
    let candles = venue_with(&rig, iss.clone())
        .fetch_candles(&CandleRequest::latest(
            &symbol("IMOEX"),
            Timeframe::parse("15m").expect("a length"),
            300,
        ))
        .expect("candles");

    // Every page of the request is asked, once, at its own offset from the same `till`.
    let mut starts = iss.starts();
    starts.sort_unstable();
    assert_eq!(starts, (0..10).map(|page| page * 500).collect::<Vec<_>>());
    assert!(iss.tills().iter().all(|till| *till == msk_text(NOON)));

    // The seams repeat nothing: 300 whole buckets of 15 one-minute bars, the fragment of the 301st
    // (cut by the request) dropped.
    assert_eq!(candles.len(), 300);
    assert_eq!(
        candles.first().map(|candle| candle.open_time),
        Some(NOON - 4_500 * MINUTE)
    );
    assert_eq!(
        candles.last().map(|candle| candle.open_time),
        Some(NOON - 15 * MINUTE)
    );
    assert!(candles.iter().all(|candle| candle.volume == 15.0));
    assert!(
        candles
            .windows(2)
            .all(|pair| pair[0].open_time < pair[1].open_time),
        "one bar per bucket, no duplicate and no gap"
    );
}

#[test]
fn a_range_across_a_page_seam_keeps_one_row_per_bar_and_the_first_whole_bucket() {
    let rig = Rig::new();
    let last = NOON - MINUTE;
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 2_000)));
    // 1,400 minutes hold 1,400 one-minute bars: three pages, two seams. The window opens ten
    // minutes into a 15-minute bucket, so the first whole one is 13:55 UTC (NOON - 1,395 minutes).
    let start = NOON - 1_400 * MINUTE;
    let candles = venue_with(&rig, iss)
        .fetch_candles(&CandleRequest::between(
            &symbol("IMOEX"),
            Timeframe::parse("15m").expect("a length"),
            start,
            NOON,
            100,
        ))
        .expect("candles");

    assert_eq!(
        candles.first().map(|candle| candle.open_time),
        Some(NOON - 1_395 * MINUTE),
        "the bucket the window cuts is no candle of fifteen minutes"
    );
    assert_eq!(
        candles.last().map(|candle| candle.open_time),
        Some(NOON - 15 * MINUTE)
    );
    assert_eq!(candles.len(), 93, "the whole buckets of the window");
    assert!(candles.iter().all(|candle| candle.volume == 15.0));
    assert!(
        candles
            .windows(2)
            .all(|pair| pair[0].open_time < pair[1].open_time),
        "no duplicate across a page seam and no gap"
    );
}

#[test]
fn a_history_shorter_than_the_request_keeps_its_first_bucket() {
    let rig = Rig::new();
    // 1,200 minutes: pages three to ten come back empty, and those after the second hold the start
    // of the history, not a cut series. 1,200 is eighty whole buckets, and all eighty are kept.
    let last = NOON - MINUTE;
    let iss = Arc::new(Iss::default().book("IMOEX", "1", minute_history(last, 1_200)));
    let candles = venue_with(&rig, iss)
        .fetch_candles(&CandleRequest::latest(
            &symbol("IMOEX"),
            Timeframe::parse("15m").expect("a length"),
            300,
        ))
        .expect("candles");
    assert_eq!(candles.len(), 80);
    assert_eq!(
        candles.first().map(|candle| candle.open_time),
        Some(NOON - 1_200 * MINUTE)
    );
    assert_eq!(candles.first().map(|candle| candle.volume), Some(15.0));
}

#[test]
fn a_failed_page_fails_the_whole_answer() {
    let rig = Rig::new();
    let last = NOON - MINUTE;
    let iss = Arc::new(
        Iss::default()
            .book("IMOEX", "1", minute_history(last, 6_000))
            .failing_at(1_000),
    );
    let error = venue_with(&rig, iss)
        .fetch_candles(&CandleRequest::latest(
            &symbol("IMOEX"),
            Timeframe::parse("15m").expect("a length"),
            300,
        ))
        .expect_err("a broken page");
    assert_eq!(error.kind, ErrorKind::Transport(http::Error::Status(500)));
    assert_eq!(
        error.venue,
        degenview_market_core::Listing::spot(DataSource::Moex)
    );
}

#[test]
fn a_page_refused_with_a_rate_limit_is_asked_once_more() {
    let rig = Rig::new();
    // One page of a ten-page request is refused once, as ISS does when a burst comes too fast: it
    // is asked again, while the other workers keep going, and the answer is whole.
    let last = NOON - MINUTE;
    let iss = Arc::new(
        Iss::default()
            .book("IMOEX", "1", minute_history(last, 6_000))
            .rate_limited_once_at(1_000),
    );
    let candles = venue_with(&rig, iss.clone())
        .fetch_candles(&CandleRequest::latest(
            &symbol("IMOEX"),
            Timeframe::parse("15m").expect("a length"),
            300,
        ))
        .expect("candles");

    let mut starts = iss.starts();
    starts.sort_unstable();
    let mut expected: Vec<usize> = (0..10).map(|page| page * 500).collect();
    expected.push(1_000);
    expected.sort_unstable();
    assert_eq!(starts, expected, "every page, and the refused one twice");
    assert_eq!(candles.len(), 300);
    assert_eq!(
        candles.first().map(|candle| candle.open_time),
        Some(NOON - 4_500 * MINUTE)
    );
    assert_eq!(
        candles.last().map(|candle| candle.open_time),
        Some(NOON - 15 * MINUTE)
    );
    assert!(
        candles
            .windows(2)
            .all(|pair| pair[0].open_time < pair[1].open_time),
        "the retried page leaves no duplicate and no gap"
    );
}

#[test]
fn a_page_refused_twice_fails_the_answer_as_a_rate_limit() {
    let rig = Rig::new();
    let last = NOON - MINUTE;
    let iss = Arc::new(
        Iss::default()
            .book("IMOEX", "1", minute_history(last, 6_000))
            .rate_limited_always_at(1_000),
    );
    let error = venue_with(&rig, iss)
        .fetch_candles(&CandleRequest::latest(
            &symbol("IMOEX"),
            Timeframe::parse("15m").expect("a length"),
            300,
        ))
        .expect_err("a page the gateway keeps refusing");
    assert_eq!(error.kind, ErrorKind::RateLimited);
    assert_eq!(
        error.venue,
        degenview_market_core::Listing::spot(DataSource::Moex)
    );
}

#[test]
fn the_gate_keeps_the_gap_between_starts() {
    // A small interval in place of the 180 ms of a request: the second start waits for the first's
    // gap, and a rate limit widens it for the rest of the request.
    let gate = super::klines::Gate::new(Duration::from_millis(30), Duration::from_millis(60));
    let started = std::time::Instant::now();
    gate.pass();
    gate.pass();
    assert!(
        started.elapsed() >= Duration::from_millis(25),
        "the second start waits: {:?}",
        started.elapsed()
    );

    gate.slow();
    let started = std::time::Instant::now();
    gate.pass();
    gate.pass();
    assert!(
        started.elapsed() >= Duration::from_millis(55),
        "the slower gap is used: {:?}",
        started.elapsed()
    );
}

#[test]
fn a_long_range_of_days_is_not_cut_short_by_its_cursor() {
    let rig = Rig::new();
    let newest = day(2026, 11, 16);
    let iss = Arc::new(Iss::default().book("IMOEX", "24", day_history(newest, 2_000)));
    let candles = venue_with(&rig, iss)
        .fetch_candles(&CandleRequest::between(
            &symbol("IMOEX"),
            Timeframe::DAY_1,
            0,
            NOON,
            1_200,
        ))
        .expect("candles");
    // Three pages, asked at once from one cursor three hours before noon; the request for 1,200
    // days is filled by the newest 1,200 of them.
    assert_eq!(candles.len(), 1_200);
    assert_eq!(
        candles.first().map(|candle| candle.open_time),
        Some(newest - 1_199 * DAY)
    );
    assert_eq!(candles.last().map(|candle| candle.open_time), Some(newest));
}

#[test]
fn a_range_of_one_day_ending_on_a_midnight_finds_the_day_before() {
    let rig = Rig::new();
    let cursor = day(2026, 11, 16);
    let iss = Arc::new(Iss::default().book("IMOEX", "24", day_history(cursor, 20)));
    let candles = venue_with(&rig, iss)
        .fetch_candles(&CandleRequest::between(
            &symbol("IMOEX"),
            Timeframe::DAY_1,
            cursor - 10 * DAY,
            cursor,
            1,
        ))
        .expect("candles");
    // A cursor that still holds the bar opening at `end` leaves the page with nothing.
    assert_eq!(candles.len(), 1);
    assert_eq!(candles[0].open_time, cursor - DAY);
}

#[test]
fn the_day_a_page_ends_at_is_no_candle_of_the_page() {
    let cursor = day(2026, 12, 6);
    let body = candles(&[
        // ISS writes the day's `begin` three hours before the app's own stamp.
        Candle::new("2026-12-06 00:00:00", 3.0, 4.0),
        Candle::new("2026-12-05 00:00:00", 1.0, 2.0),
    ]);
    let candles =
        super::klines::parse_candles(&body, Timeframe::DAY_1, 1, Some(cursor)).expect("candles");
    assert_eq!(candles.len(), 1);
    assert_eq!(
        candles[0].open_time,
        cursor - DAY,
        "the bar at the cursor is not the page's newest"
    );
}

#[test]
fn a_range_ending_between_two_seconds_keeps_the_bar_of_that_second() {
    let rig = Rig::new();
    lists(&rig);
    let last = NOON - MINUTE;
    let end = last + 500;
    let body = candles(&[
        Candle::new(&msk_text(last), 1.0, 2.0),
        Candle::new(&msk_text(last - MINUTE), 1.0, 2.0),
    ]);
    rig.http.on("candles.json", &body);
    let candles = venue(&rig)
        .fetch_candles(&CandleRequest::between(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            last - 10 * MINUTE,
            end,
            2,
        ))
        .expect("candles");
    assert_eq!(candles.len(), 2);
    let urls = rig.http.urls();
    let asked = urls
        .iter()
        .find(|url| url.contains("candles.json"))
        .expect("a candle request");
    // The whole second `end` falls in is kept, so the bar opening there is not cut off.
    assert!(
        asked.ends_with(&format!("till={}", encode_component(&msk_text(last)))),
        "{}",
        asked
    );
}

#[test]
fn an_empty_answer_is_no_candles_and_not_a_panic() {
    let rig = Rig::new();
    lists(&rig);
    rig.http.on("candles.json", &candles(&[]));
    let candles = venue(&rig)
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            10,
        ))
        .expect("no candles");
    assert!(candles.is_empty());

    // An empty board is a malformed answer, not a market list of nothing.
    let rig = Rig::new();
    let empty = r#"{"securities":{"columns":["SECID"],"data":[]}}"#;
    rig.http.on(TQBR_LIST, empty);
    rig.http.on(SNDX_LIST, empty);
    rig.http.on(RTSI_LIST, empty);
    let error = venue(&rig).search_tickers("sber").expect_err("no list");
    assert!(matches!(error.kind, ErrorKind::Malformed(_)), "{error:?}");

    // Market data without rows is no quote, not a failed round.
    let rig = Rig::new();
    rig.http.on(
        TQBR_MARKETDATA,
        r#"{"securities":{"columns":["SECID"],"data":[]},"marketdata":{"columns":["SECID"],"data":[]}}"#,
    );
    lists(&rig);
    let fetched = venue(&rig)
        .fetch_quotes(
            Market::Spot,
            &[QuoteRequest::plain(DataSource::Moex, "SBER")],
        )
        .expect("a round");
    assert!(fetched.outcome.quotes.is_empty());
    assert!(fetched.outcome.failed.is_empty());
    assert!(
        !fetched.outcome.complete,
        "an empty board says nothing of any symbol"
    );
}

#[test]
fn a_share_is_priced_from_its_last_trade_the_book_or_the_previous_close() {
    let rig = Rig::new();
    rig.http.on(TQBR_MARKETDATA, QUOTES_SHARES);
    lists(&rig);
    let requests: Vec<QuoteRequest> = ["SBER", "GAZP", "LKOH", "TSTA", "NOPE"]
        .into_iter()
        .map(|id| QuoteRequest::plain(DataSource::Moex, id))
        .collect();
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &requests)
        .expect("a round");
    assert!(fetched.background.is_none());
    let quotes = &fetched.outcome.quotes;
    assert_eq!(quotes.len(), 4, "the one with no price at all is left out");
    assert!(fetched.outcome.rejected.is_empty(), "all five are listed");
    assert!(fetched.outcome.complete);

    let sber = quotes.get("SBER").expect("SBER");
    assert_eq!(sber.price, 282.82);
    assert_eq!(sber.previous_day_price, Some(283.32));
    assert_eq!(sber.volume_24h, Some(836_509_624.0));
    assert_eq!(sber.volume_kind, Some(VolumeKind::QuoteCurrency));
    assert_eq!(sber.timestamp_ms, parse_msk("2026-12-06 16:39:08"));
    assert!(
        !sber.trade_time_unknown,
        "`UPDATETIME` is when the trade happened"
    );

    let gazp = quotes.get("GAZP").expect("GAZP");
    assert_eq!(gazp.price, 120.5, "the mid of the book");

    // A price from the previous close has no time of its own: the security has not traded since.
    let lkoh = quotes.get("LKOH").expect("LKOH");
    assert_eq!(lkoh.price, 6000.0, "the previous close");
    assert_eq!(lkoh.timestamp_ms, None);
    assert!(
        lkoh.trade_time_unknown,
        "a previous close is no trade's time"
    );

    // A last trade without a time is no fresh quote either: the system's clock is not the trade's.
    let tsta = quotes.get("TSTA").expect("TSTA");
    assert_eq!(tsta.price, 101.0);
    assert_eq!(tsta.timestamp_ms, None);
    assert!(tsta.trade_time_unknown, "`UPDATETIME` is empty");
    assert_eq!(tsta.previous_day_price, Some(100.0));

    assert_eq!(
        marketdata_asks(&rig, "TQBR"),
        1,
        "one request prices the board"
    );
    assert_eq!(marketdata_asks(&rig, "SNDX"), 0);
    assert_eq!(marketdata_asks(&rig, "RTSI"), 0);
}

#[test]
fn a_symbol_the_board_does_not_list_is_rejected() {
    let rig = Rig::new();
    rig.http.on(TQBR_MARKETDATA, QUOTES_SHARES);
    lists(&rig);
    let requests: Vec<QuoteRequest> = ["SBER", "SBERN"]
        .into_iter()
        .map(|id| QuoteRequest::plain(DataSource::Moex, id))
        .collect();
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &requests)
        .expect("a round");
    assert_eq!(fetched.outcome.quotes.keys().collect::<Vec<_>>(), ["SBER"]);
    assert!(
        fetched.outcome.rejected.contains("SBERN"),
        "a board is the whole list, so a SECID it lacks is not a market"
    );
    assert!(fetched.outcome.complete);
    assert!(fetched.outcome.failed.is_empty());
}

#[test]
fn an_index_is_priced_from_its_current_value_against_its_previous_close() {
    let rig = Rig::new();
    rig.http.on(SNDX_MARKETDATA, QUOTES_SNDX);
    let fetched = venue(&rig)
        .fetch_quotes(
            Market::Spot,
            &[QuoteRequest::plain(DataSource::Moex, "IMOEX")],
        )
        .expect("a round");
    let imoex = fetched.outcome.quotes.get("IMOEX").expect("IMOEX");
    assert_eq!(imoex.price, 2273.25);
    assert_eq!(imoex.previous_day_price, Some(2275.51));
    assert_eq!(imoex.timestamp_ms, parse_msk("2026-12-06 16:54:13"));
    assert!(!imoex.trade_time_unknown);
    // An index has no volume: `VALTODAY` is turnover in roubles, not a count of anything.
    assert_eq!(imoex.volume_24h, None);
    assert_eq!(imoex.volume_kind, None);

    assert_eq!(marketdata_asks(&rig, "SNDX"), 1);
    assert_eq!(marketdata_asks(&rig, "TQBR"), 0, "no share board is asked");
    assert_eq!(
        marketdata_asks(&rig, "RTSI"),
        0,
        "the RTSI board is only asked for indices SNDX does not answer"
    );
}

#[test]
fn a_round_with_an_index_of_each_index_board_asks_sndx_then_rtsi() {
    let rig = Rig::new();
    rig.http.on(SNDX_MARKETDATA, QUOTES_SNDX);
    rig.http.on(RTSI_MARKETDATA, QUOTES_RTSI);
    let requests: Vec<QuoteRequest> = ["IMOEX", "RTSI"]
        .into_iter()
        .map(|id| QuoteRequest::plain(DataSource::Moex, id))
        .collect();
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &requests)
        .expect("a round");
    assert_eq!(
        fetched.outcome.quotes.get("IMOEX").map(|quote| quote.price),
        Some(2273.25)
    );
    assert_eq!(
        fetched.outcome.quotes.get("RTSI").map(|quote| quote.price),
        Some(1152.5)
    );
    assert!(fetched.outcome.rejected.is_empty());
    assert!(fetched.outcome.complete);
    // One answer per index board, and the lists are not read at all: both SECIDs are indices the
    // core names, so their kind needs no download.
    assert_eq!(marketdata_asks(&rig, "SNDX"), 1);
    assert_eq!(marketdata_asks(&rig, "RTSI"), 1);
    assert_eq!(marketdata_asks(&rig, "TQBR"), 0);
    assert_eq!(
        list_asks(&rig, "TQBR") + list_asks(&rig, "SNDX") + list_asks(&rig, "RTSI"),
        0
    );
}

#[test]
fn an_index_only_the_rtsi_board_lists_is_priced_from_it() {
    let rig = Rig::new();
    rig.http.on(SNDX_MARKETDATA, QUOTES_SNDX);
    rig.http.on(RTSI_MARKETDATA, QUOTES_RTSI);
    let fetched = venue(&rig)
        .fetch_quotes(
            Market::Spot,
            &[QuoteRequest::plain(DataSource::Moex, "MOEXBC")],
        )
        .expect("a round");
    let moexbc = fetched.outcome.quotes.get("MOEXBC").expect("MOEXBC");
    assert_eq!(moexbc.price, 3105.0);
    assert_eq!(moexbc.previous_day_price, Some(3090.0));
    assert!(fetched.outcome.rejected.is_empty());
    assert_eq!(marketdata_asks(&rig, "SNDX"), 1);
    assert_eq!(marketdata_asks(&rig, "RTSI"), 1);
}

#[test]
fn an_index_neither_board_lists_is_rejected() {
    let rig = Rig::new();
    rig.http.on(SNDX_MARKETDATA, QUOTES_SNDX);
    rig.http.on(RTSI_MARKETDATA, QUOTES_RTSI);
    let fetched = venue(&rig)
        .fetch_quotes(
            Market::Spot,
            &[QuoteRequest::plain(DataSource::Moex, "MOEXMM")],
        )
        .expect("a round");
    assert!(fetched.outcome.quotes.is_empty());
    assert!(
        fetched.outcome.rejected.contains("MOEXMM"),
        "an index is only unknown once both index boards were read"
    );
    assert!(fetched.outcome.complete);
    assert_eq!(marketdata_asks(&rig, "SNDX"), 1);
    assert_eq!(marketdata_asks(&rig, "RTSI"), 1);
}

#[test]
fn a_round_asks_each_board_once_for_a_kind() {
    let rig = Rig::new();
    rig.http.on(TQBR_MARKETDATA, QUOTES_SHARES);
    rig.http.on(SNDX_MARKETDATA, QUOTES_SNDX);
    lists(&rig);
    let requests: Vec<QuoteRequest> = ["SBER", "GAZP", "IMOEX"]
        .into_iter()
        .map(|id| QuoteRequest::plain(DataSource::Moex, id))
        .collect();
    let fetched = venue(&rig)
        .fetch_quotes(Market::Spot, &requests)
        .expect("a round");
    assert_eq!(fetched.outcome.quotes.len(), 3);
    // The shares are read as shares without a list, the index is known without one, and nothing
    // is downloaded for the round: a catalog is search's to fetch.
    assert_eq!(list_asks(&rig, "TQBR"), 0);
    assert_eq!(list_asks(&rig, "SNDX"), 0);
    assert_eq!(list_asks(&rig, "RTSI"), 0);
    assert_eq!(marketdata_asks(&rig, "TQBR"), 1);
    assert_eq!(marketdata_asks(&rig, "SNDX"), 1);
    assert_eq!(marketdata_asks(&rig, "RTSI"), 0);
}

#[test]
fn a_quote_board_is_asked_on_the_slow_path_and_nothing_else_is() {
    let rig = Rig::new();
    // The board's route is registered before the lists': its address is the longer one.
    rig.http.on(TQBR_MARKETDATA, QUOTES_SHARES);
    rig.http.on(
        "candles.json",
        &candles(&[Candle::new("2026-11-16 14:59:00", 1.0, 2.0)]),
    );
    lists(&rig);
    let moex = venue(&rig);

    let fetched = moex
        .fetch_quotes(
            Market::Spot,
            &[QuoteRequest::plain(DataSource::Moex, "SBER")],
        )
        .expect("a round");
    assert_eq!(
        fetched.outcome.quotes.get("SBER").map(|quote| quote.price),
        Some(282.82)
    );
    // A board is hundreds of kilobytes and has answered past the ordinary deadline: its request
    // alone is given the slow transport, while its round still makes one attempt.
    assert_eq!(marketdata_asks(&rig, "TQBR"), 1);
    assert_eq!(slow_marketdata_asks(&rig, "TQBR"), 1);
    assert_eq!(
        rig.http.sent().last().map(|sent| sent.retry),
        Some(http::Retry::Never)
    );

    // The candles and the catalog's lists are not slow: they are small and answered sooner.
    moex.fetch_candles(&CandleRequest::latest(
        &symbol("SBER"),
        Timeframe::MINUTE_1,
        1,
    ))
    .expect("candles");
    assert!(!moex.search_tickers("sber").expect("hits").hits.is_empty());
    assert_eq!(
        rig.http.slow_urls().len(),
        1,
        "the board is the only slow request: {:?}",
        rig.http.slow_urls()
    );
    assert!(
        rig.http
            .slow_urls()
            .iter()
            .all(|url| url.contains("marketdata")),
        "{:?}",
        rig.http.slow_urls()
    );
}

#[test]
fn a_board_is_held_for_thirty_seconds_and_asked_again_after_that() {
    let rig = Rig::new();
    rig.http.on(TQBR_MARKETDATA, QUOTES_SHARES);
    lists(&rig);
    let moex = venue(&rig);
    let round = || {
        [
            QuoteRequest::plain(DataSource::Moex, "SBER"),
            QuoteRequest::plain(DataSource::Moex, "GAZP"),
        ]
    };
    assert_eq!(
        moex.fetch_quotes(Market::Spot, &round())
            .expect("a round")
            .outcome
            .quotes
            .len(),
        2
    );
    assert_eq!(marketdata_asks(&rig, "TQBR"), 1);
    assert_eq!(list_asks(&rig, "TQBR"), 0, "a quote round reads no catalog");
    assert_eq!(
        rig.http.sent().last().map(|sent| sent.retry),
        Some(http::Retry::Never),
        "one attempt per board: a retry would double a stalled round"
    );

    // A second lookup inside the hold is served from memory, even a market the first did not
    // ask for: a symbol added just after a round costs no request of its own.
    moex.fetch_quotes(Market::Spot, &round()).expect("a round");
    assert_eq!(marketdata_asks(&rig, "TQBR"), 1);
    assert_eq!(list_asks(&rig, "TQBR"), 0);
    let later = [
        QuoteRequest::plain(DataSource::Moex, "SBER"),
        QuoteRequest::plain(DataSource::Moex, "LKOH"),
    ];
    let fetched = moex.fetch_quotes(Market::Spot, &later).expect("a round");
    assert_eq!(
        fetched.outcome.quotes.get("LKOH").map(|quote| quote.price),
        Some(6000.0)
    );
    assert_eq!(marketdata_asks(&rig, "TQBR"), 1);

    // Ten seconds on, the answer is still held: a five-second hold would have asked again here.
    rig.clock.advance(Duration::from_secs(10));
    moex.fetch_quotes(Market::Spot, &round()).expect("a round");
    assert_eq!(marketdata_asks(&rig, "TQBR"), 1);

    // Just inside the half minute, still held...
    rig.clock.advance(Duration::from_millis(19_999));
    moex.fetch_quotes(Market::Spot, &round()).expect("a round");
    assert_eq!(marketdata_asks(&rig, "TQBR"), 1);

    // ...and a millisecond past it, asked for again.
    rig.clock.advance(Duration::from_millis(2));
    moex.fetch_quotes(Market::Spot, &round()).expect("a round");
    assert_eq!(marketdata_asks(&rig, "TQBR"), 2);
    assert_eq!(
        list_asks(&rig, "TQBR"),
        0,
        "each round still reads no catalog"
    );
}

#[test]
fn a_share_is_asked_on_tqbr_and_an_index_on_sndx() {
    let rig = Rig::new();
    lists(&rig);
    rig.http.on(
        "candles.json",
        &candles(&[Candle::new("2026-11-16 14:59:00", 1.0, 2.0)]),
    );
    rig.http.on(
        "candles.json",
        &candles(&[Candle::new("2026-11-16 14:59:00", 1.0, 2.0)]),
    );
    let moex = venue(&rig);
    for id in ["SBER", "IMOEX"] {
        moex.fetch_candles(&CandleRequest::latest(&symbol(id), Timeframe::MINUTE_1, 1))
            .expect("candles");
    }
    let urls = rig.http.urls();
    let asked: Vec<&String> = urls
        .iter()
        .filter(|url| url.contains("candles.json"))
        .collect();
    assert_eq!(asked.len(), 2);
    assert!(
        asked[0].contains("/markets/shares/boards/TQBR/securities/SBER/"),
        "{}",
        asked[0]
    );
    assert!(
        asked[1].contains("/markets/index/boards/SNDX/securities/IMOEX/"),
        "{}",
        asked[1]
    );
    assert_eq!(
        list_asks(&rig, "TQBR"),
        0,
        "the catalog is not downloaded to chart a share"
    );
}

#[test]
fn what_iss_refuses_is_told_by_kind() {
    let error_of = |status: u16| {
        let rig = Rig::new();
        lists(&rig);
        rig.http.on_raw("candles.json", status, "", &[]);
        if status == 429 {
            // A rate limit is retried once by the candle page (and again at the transport, which
            // this fake does not do): both answers are refused, so the error is the rate limit.
            rig.http.on_raw("candles.json", status, "", &[]);
        }
        venue(&rig)
            .fetch_candles(&CandleRequest::latest(
                &symbol("SBER"),
                Timeframe::HOUR_1,
                5,
            ))
            .expect_err("refused")
            .kind
    };
    assert_eq!(error_of(400), ErrorKind::UnknownSymbol);
    assert_eq!(error_of(404), ErrorKind::UnknownSymbol);
    assert_eq!(error_of(403), ErrorKind::Blocked);
    assert_eq!(error_of(429), ErrorKind::RateLimited);
    assert_eq!(
        error_of(500),
        ErrorKind::Transport(http::Error::Status(500))
    );
}

#[test]
fn a_status_means_what_the_kind_of_request_makes_of_it() {
    let kind = |statuses, code| {
        ProviderError::http_with(DataSource::Moex, statuses, http::Error::Status(code)).kind
    };
    assert_eq!(
        kind(super::wire::MARKET_STATUSES, 400),
        ErrorKind::UnknownSymbol
    );
    assert_eq!(
        kind(super::wire::MARKET_STATUSES, 404),
        ErrorKind::UnknownSymbol
    );
    assert_eq!(kind(super::wire::MARKET_STATUSES, 403), ErrorKind::Blocked);
    // The boards' lists name no market: a 400 there says nothing about any.
    assert_eq!(
        kind(super::wire::LIST_STATUSES, 400),
        ErrorKind::Transport(http::Error::Status(400))
    );
    assert_eq!(kind(super::wire::LIST_STATUSES, 403), ErrorKind::Blocked);
}

#[test]
fn moscow_text_is_utc_plus_three_hours() {
    assert_eq!(
        parse_msk("2026-12-06 00:00:00"),
        Some(day(2026, 12, 5) + 21 * 3_600_000)
    );
    assert_eq!(
        msk_text(day(2026, 12, 5) + 21 * 3_600_000),
        "2026-12-06 00:00:00"
    );
    assert_eq!(msk_text(0), "1970-01-01 03:00:00");
    assert_eq!(
        parse_msk("2026-12-06 17:02:16"),
        Some(day(2026, 12, 6) + 14 * 3_600_000 + 2 * MINUTE + 16_000)
    );
    assert_eq!(parse_msk("nonsense"), None);
    assert_eq!(parse_msk("2026-13-06 00:00:00"), None);
}

#[test]
fn iss_tables_are_read_by_column_name() {
    let rows = super::wire::table(
        r#"{"candles":{"columns":["volume","begin","open"],"data":[[7,"2026-12-06 00:00:00",1.5]]}}"#,
        "candles",
    )
    .expect("a table");
    let row = rows.rows().next().expect("a row");
    assert_eq!(rows.text(row, "begin"), Some("2026-12-06 00:00:00"));
    assert_eq!(rows.number(row, "open"), Some(1.5));
    assert_eq!(rows.number(row, "volume"), Some(7.0));
    assert_eq!(rows.text(row, "missing"), None);

    assert!(super::wire::table(r#"{"candles":{}}"#, "candles").is_err());
    assert!(super::wire::table("not json", "candles").is_err());
    assert!(super::wire::table(r#"{"securities":{}}"#, "candles").is_err());
}
