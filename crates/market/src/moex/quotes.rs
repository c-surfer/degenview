//! MOEX watchlist prices: one request per board for its whole market.
//!
//! `.../boards/TQBR/securities.json?iss.only=securities,marketdata` answers every SECID the board
//! lists, so a round prices all of a board's symbols at once, however many there are. The boards
//! are asked only when the round holds symbols of their kind, and an answer is kept for half a
//! round so a second lookup in a row does not ask again.
//!
//! A share's `PREVPRICE` is in the `securities` table and not in `marketdata`; an index has no
//! `PREVPRICE` but a `PREV_DAY_CLOSE` in `marketdata`, which is the reference its change is from,
//! and no volume at all (`VALTODAY` is turnover in roubles, not a count of anything an index
//! trades). Shares are published 15 minutes late and indices are not; that is a delay of the
//! market, not of a quote, and the app marks it from `DataSource::data_delay`.
//!
//! ISS splits its indices' market data over two boards: SNDX holds most of them and the RTSI board
//! `RTSI`, `MOEXBC` and the rest of its own. A round therefore asks SNDX, and the indices it does
//! not answer it asks of RTSI once. So a round makes at most three requests, one after another,
//! each on the transport's slow path (a board is hundreds of kilobytes and has answered past the
//! ordinary deadline); the engine polls the source a minute apart and keeps the last prices
//! through a round that fails.

use super::Moex;
use super::catalog::{Board, Kind};
use super::wire::{ISS, LIST_STATUSES, MSK_OFFSET_MS, table};
use crate::error::ProviderError;
use crate::ports::http::{Request, Retry};
use crate::venue::quotes::{Fetched, Outcome, QuoteRequest, QuoteSource};
use degenview_market_core::DataSource;
use degenview_market_core::calendar::parse_timestamp;
use degenview_market_core::exchange::Market;
use degenview_market_core::lock::lock;
use degenview_market_core::market::quote::{SourceQuote, VolumeKind};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// How long a board's market data is reused: one quote round's symbols share a request, and a
/// lookup that comes on the heels of a round (a market added a moment after it, a sidebar that
/// woke) is answered from that round's answer rather than paying for the whole board again.
///
/// It is half the source's own round, so a scheduled round normally reads its own answer. A
/// lookup made *between* rounds can be held, though, and the scheduled round that follows it
/// inside the hold then reads an answer up to `HOLD_MS` old. That is bounded and deliberate: the
/// answer is a board's whole market data, ISS's shares are a quarter hour late whatever it says,
/// and the alternative is a second 355 KB request for the same minute.
const HOLD_MS: i64 = 30_000;

/// A board's answer with both tables: about 355 KB for TQBR's 511 securities and 35 KB for SNDX's
/// 69 (RTSI's 413 are about 290 KB). The limit leaves room for a much longer board.
const MAX_BODY_BYTES: u64 = 4 * 1024 * 1024;

const DAY_MS: i64 = 86_400_000;

/// The last answer of each board's market data.
#[derive(Default)]
pub(super) struct Boards(Mutex<HashMap<Board, Held>>);

struct Held {
    at_ms: i64,
    rows: Arc<HashMap<String, Row>>,
}

/// One SECID's market data, as far as a quote needs it.
#[derive(Clone, Copy, Debug, Default)]
struct Row {
    last: Option<f64>,
    bid: Option<f64>,
    offer: Option<f64>,
    /// The close of the previous trading day, or the previous value of an index.
    previous: Option<f64>,
    /// Money turned over today, in roubles: ISS's `VALTODAY`. A share's volume, never an index's.
    value_today: Option<f64>,
    /// The last trade's instant, in epoch milliseconds; `None` while no trade is dated.
    timestamp_ms: Option<i64>,
}

impl QuoteSource for Moex {
    /// A board's whole market is one answer, so one round prices every market it has.
    fn batch_size(&self, _: Market) -> usize {
        usize::MAX
    }

    fn fetch_quotes(&self, _: Market, requests: &[QuoteRequest]) -> Result<Fetched, ProviderError> {
        // Each SECID's market is read once, before any board is asked for, so a round looks no
        // SECID up twice. Nothing is downloaded for it: the list search keeps is read if there is
        // one (`kind_of`), and until then a SECID is taken as a share.
        let mut shares: Vec<String> = Vec::new();
        let mut indices: Vec<String> = Vec::new();
        for request in requests {
            let id = request.symbol.as_str().to_owned();
            match self.kind_of(&id) {
                Kind::Share => shares.push(id),
                Kind::Index => indices.push(id),
            }
        }
        let mut outcome = Outcome::default();
        // Whether a symbol missing from every answer may be believed unknown: it takes a whole
        // list from each board that could have listed it, and a board that failed or came back
        // empty takes that away.
        let mut complete = true;

        if !shares.is_empty() {
            match self.board(Board::Shares) {
                Ok(rows) if !rows.is_empty() => {
                    // TQBR is the only board a share is listed on.
                    let missing = quote_rows(&rows, shares, &mut outcome);
                    outcome.rejected.extend(missing);
                }
                Ok(_) => complete = false,
                Err(error) => {
                    complete = false;
                    outcome.absorb(Outcome::failing(shares, error));
                }
            }
        }

        if !indices.is_empty() {
            // SNDX first: it is where most indices' market data is. The ones it does not answer
            // are asked of the RTSI board once, and only then is a missing index rejected.
            let mut missing = indices;
            let mut sndx_listed = false;
            match self.board(Board::Sndx) {
                Ok(rows) if !rows.is_empty() => {
                    sndx_listed = true;
                    missing = quote_rows(&rows, missing, &mut outcome);
                }
                Ok(_) => complete = false,
                Err(error) => {
                    complete = false;
                    outcome.absorb(Outcome::failing(missing, error));
                    missing = Vec::new();
                }
            }
            if !missing.is_empty() {
                match self.board(Board::Rtsi) {
                    Ok(rows) if !rows.is_empty() => {
                        let still = quote_rows(&rows, missing, &mut outcome);
                        // Both index boards were read: what neither lists is unknown.
                        if sndx_listed {
                            outcome.rejected.extend(still);
                        } else {
                            complete = false;
                        }
                    }
                    Ok(_) => complete = false,
                    Err(error) => {
                        complete = false;
                        outcome.absorb(Outcome::failing(missing, error));
                    }
                }
            }
        }

        outcome.complete = complete;
        Ok(outcome.into())
    }
}

impl Moex {
    /// `board`'s whole market data, from the hold when it is there and from ISS otherwise. The
    /// answer is not held while it is asked for, so a watchlist's round never waits on another
    /// round's request.
    fn board(&self, board: Board) -> Result<Arc<HashMap<String, Row>>, ProviderError> {
        let now = self.clock.now_ms();
        let held = lock(&self.boards.0)
            .get(&board)
            .filter(|held| now - held.at_ms < HOLD_MS)
            .map(|held| Arc::clone(&held.rows));
        if let Some(rows) = held {
            return Ok(rows);
        }
        let url = format!(
            "{ISS}/{}/securities.json?iss.meta=off&iss.only=securities,marketdata",
            board.path()
        );
        // One attempt, not a retry: the slow path's own deadline (20 s, `service::net::http`)
        // bounds a board, and the engine already answers a failed round by keeping the last price
        // and asking again at the source's next round a minute later. A retry here would double
        // the time the whole quote loop waits on a stalled ISS — for every other source's ticks
        // too — which is worse than one quiet round with the last price kept.
        //
        // The slow path is for these requests and no other. TQBR's market data is about 355 KB and
        // its time to first byte has been measured past the shared 12 s timeout, which cut every
        // round off before it could price a share. Candles and the boards' lists, which are smaller
        // and answered sooner, stay on the ordinary path.
        let body = self.http.fetch_slow(
            DataSource::Moex,
            &Request::get(&url)
                .statuses(LIST_STATUSES)
                .retry(Retry::Never)
                .max_body_bytes(MAX_BODY_BYTES),
        )?;
        let rows = Arc::new(parse_board(&body, board)?);
        lock(&self.boards.0).insert(
            board,
            Held {
                at_ms: now,
                rows: Arc::clone(&rows),
            },
        );
        Ok(rows)
    }
}

/// A board's `securities` and `marketdata` tables joined by SECID, keyed by it. The two schemas
/// are read apart: a share's price is `LAST` and its reference `PREVPRICE` (from `securities`), an
/// index has no book and no `LAST`, its value is `CURRENTVALUE` and its reference `PREV_DAY_CLOSE`.
fn parse_board(body: &str, board: Board) -> Result<HashMap<String, Row>, ProviderError> {
    let market = table(body, "marketdata")?;
    let securities = table(body, "securities")?;
    let kind = board.kind();
    let previous: HashMap<&str, f64> = if kind == Kind::Share {
        securities
            .rows()
            .filter_map(|row| {
                Some((
                    securities.text(row, "SECID")?,
                    securities.number(row, "PREVPRICE")?,
                ))
            })
            .collect()
    } else {
        HashMap::new()
    };
    let mut rows = HashMap::new();
    for row in market.rows() {
        let Some(secid) = market.text(row, "SECID") else {
            continue;
        };
        let timestamp_ms = market.text(row, "SYSTIME").and_then(|system| {
            market
                .text(row, "UPDATETIME")
                .and_then(|updated| updated_ms(updated, system))
        });
        let row = match kind {
            Kind::Share => Row {
                last: market.number(row, "LAST"),
                bid: market.number(row, "BID"),
                offer: market.number(row, "OFFER"),
                previous: previous.get(secid).copied(),
                value_today: market.number(row, "VALTODAY"),
                timestamp_ms,
            },
            Kind::Index => Row {
                // The value now, else the last one before a break.
                last: market
                    .number(row, "CURRENTVALUE")
                    .or_else(|| market.number(row, "LASTVALUE")),
                previous: market.number(row, "PREV_DAY_CLOSE"),
                timestamp_ms,
                // An index has no volume: `VALTODAY` is turnover in roubles, not a count of
                // anything it trades.
                ..Row::default()
            },
        };
        rows.insert(secid.to_owned(), row);
    }
    Ok(rows)
}

/// The quotes `symbols` have in `rows`, put into `outcome`; answers the ones the board does not
/// list at all (a SECID whose row has no price yet is listed, and is left out without a word).
fn quote_rows(
    rows: &HashMap<String, Row>,
    symbols: Vec<String>,
    outcome: &mut Outcome,
) -> Vec<String> {
    let mut missing = Vec::new();
    for symbol in symbols {
        match row_of(rows, &symbol) {
            Some(row) => {
                if let Some(quote) = quote_of(row) {
                    outcome.quotes.insert(symbol, quote);
                }
            }
            None => missing.push(symbol),
        }
    }
    missing
}

fn row_of<'a>(rows: &'a HashMap<String, Row>, symbol: &str) -> Option<&'a Row> {
    rows.get(symbol).or_else(|| {
        rows.iter()
            .find(|(secid, _)| secid.eq_ignore_ascii_case(symbol))
            .map(|(_, row)| row)
    })
}

/// A quote from one row: the last trade, else the mid of the book, else the previous close. A row
/// with none of them has no price to show and is no quote.
///
/// Only a price that traded now carries a time: a previous close has none of its own, and dating it
/// with the last trade's would make a security that has not traded look current. A price with no
/// trade instant at all (`UPDATETIME` empty) says so through `trade_time_unknown`, so the row keeps
/// no time and is not read as current, while a price that traded at a moment the answer names keeps
/// its own.
fn quote_of(row: &Row) -> Option<SourceQuote> {
    let (price, traded) = match row.last {
        Some(last) => (last, true),
        None => match row.bid.zip(row.offer) {
            Some((bid, offer)) => ((bid + offer) / 2.0, true),
            None => (row.previous?, false),
        },
    };
    if price <= 0.0 {
        return None;
    }
    let timestamp_ms = if traded { row.timestamp_ms } else { None };
    Some(SourceQuote {
        price,
        previous_day_price: row.previous,
        volume_24h: row.value_today,
        volume_kind: row.value_today.map(|_| VolumeKind::QuoteCurrency),
        timestamp_ms,
        trade_time_unknown: timestamp_ms.is_none(),
        extended: None,
        market_closed: false,
        // ISS lists markets, never a series the user keeps: no leg of a formula is its own.
        own: Vec::new(),
    })
}

/// The instant a share's `UPDATETIME` (`HH:MM:SS`, Moscow) happened on the date of `SYSTIME`
/// (`YYYY-MM-DD HH:MM:SS`, Moscow), in epoch milliseconds; `None` when there is no time to read,
/// since a security that has not traded must not look fresh.
///
/// A time later than the system's own is taken as the day before: the update crossed midnight.
/// That is all a time of day can say — it cannot tell a Friday evening read on a Monday from a
/// Sunday evening, so the date may be a day, or a weekend, off. The delay the app marks is
/// `DataSource::data_delay`'s, never this date's.
fn updated_ms(updated: &str, system: &str) -> Option<i64> {
    let updated = updated.trim();
    if updated.is_empty() {
        return None;
    }
    let system = parse_timestamp(system)?;
    let mut parts = updated.split(':');
    let hours: i64 = parts.next()?.trim().parse().ok()?;
    let minutes: i64 = parts.next()?.parse().ok()?;
    let seconds: i64 = parts.next()?.parse().ok()?;
    if parts.next().is_some() || hours > 23 || minutes > 59 || seconds > 59 {
        return None;
    }
    let midnight = system.div_euclid(DAY_MS) * DAY_MS;
    let at = midnight + ((hours * 60 + minutes) * 60 + seconds) * 1_000;
    let at = if at > system { at - DAY_MS } else { at };
    Some(at - MSK_OFFSET_MS)
}
