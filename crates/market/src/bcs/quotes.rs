//! BCS's watchlist prices: `POST /api/v1/quotes` prices up to 100 `(ticker, classCode)` pairs in
//! one snapshot, one record a market.
//!
//! A round is one request a hundred instruments, and a watchlist longer than that is asked in
//! chunks: a chunk that fails is reported as its own failure, and the rest of the round keeps its
//! prices. A ticker the answer has no record of is one BCS does not list (an unknown one, or one
//! whose class was guessed wrong) and is rejected by name, which lets the engine say so instead of
//! showing a price that is not there.
//!
//! A record's price is its last trade, else the mid of its book, else `close`. `close` is the
//! **previous session's** close, not today's (a live SBER reads last 277.49, close 279.99, change
//! −2.50 — and `last - change` is 279.99), so it is the reference the day's change is measured
//! from; where BCS does not say a change, `last - change` is not made up and the close stands for
//! the reference itself. `dateTime` is the quote's own instant, always UTC; `securityTradingStatus`
//! says whether the market is shut (17 trading, 18 closed), so the row does not have to guess from
//! a clock. A share's volume is a count of shares and a future's of contracts, but `/quotes`
//! carries no volume at all, so a watchlist shows none. Prices are in roubles (`currency: "RUB"`),
//! which the source's own currency rule already says.

use super::Bcs;
use super::catalog;
use super::wire::{self, Api};
use crate::error::ProviderError;
use crate::venue::quotes::{Fetched, Outcome, QuoteRequest, QuoteSource};
use crate::venue::ticker::number;
use degenview_market_core::DataSource;
use degenview_market_core::calendar::parse_iso8601;
use degenview_market_core::exchange::Market;
use degenview_market_core::market::quote::{SourceQuote, VolumeKind};
use serde_json::Value;

/// `/api/v1/quotes` takes at most 100 instruments a request.
const BATCH: usize = wire::QUOTES_BATCH;

impl QuoteSource for Bcs {
    /// A hundred a request, and a round of more is chunked (`fetch_quotes`).
    fn batch_size(&self, _: Market) -> usize {
        BATCH
    }

    fn fetch_quotes(&self, _: Market, requests: &[QuoteRequest]) -> Result<Fetched, ProviderError> {
        let token = self.token()?;
        let api = Api::new(self.http.clone());
        let mut outcome = Outcome::default();
        // Whether every chunk answered: only then may a ticker missing from its answer be believed
        // a market BCS does not list.
        let mut complete = true;
        for chunk in requests.chunks(BATCH) {
            let symbols = || -> Vec<String> {
                chunk
                    .iter()
                    .map(|request| request.symbol.as_str().to_owned())
                    .collect()
            };
            // The class each market is asked for by, kept beside its id so that the record is
            // read as that market's and not as another class's of the same ticker.
            let asked: Vec<(String, String)> = chunk
                .iter()
                .map(|request| {
                    let symbol = request.symbol.as_str();
                    (symbol.to_owned(), self.class_code(symbol))
                })
                .collect();
            let records = match api
                .quotes(&token, &asked)
                .and_then(|body| records_of(&body))
            {
                Ok(records) => records,
                Err(error) => {
                    complete = false;
                    outcome.absorb(Outcome::failing(symbols(), error));
                    continue;
                }
            };
            for (id, class_code) in &asked {
                match row_of(&records, id, class_code) {
                    Some(row) => {
                        if let Some(quote) = quote_of(row) {
                            outcome.quotes.insert(id.to_owned(), quote);
                        }
                    }
                    // The answer did not price it: BCS does not list the market.
                    None => {
                        outcome.rejected.insert(id.to_owned());
                    }
                }
            }
        }
        outcome.complete = complete;
        Ok(outcome.into())
    }
}

/// One quote record, as far as a price needs it. BCS writes its numbers as numbers (and its
/// statuses as numbers too); a field it leaves out is `None`.
#[derive(Clone, Debug, Default)]
struct Row {
    ticker: String,
    class_code: String,
    date_time: Option<i64>,
    status: Option<i64>,
    bid: Option<f64>,
    offer: Option<f64>,
    last: Option<f64>,
    close: Option<f64>,
    change: Option<f64>,
}

/// The `records` of a `/quotes` answer.
fn records_of(body: &str) -> Result<Vec<Row>, ProviderError> {
    let value: Value = serde_json::from_str(body)
        .map_err(|error| ProviderError::malformed(DataSource::Bcs, error))?;
    let records = value
        .get("records")
        .and_then(Value::as_array)
        .ok_or_else(|| ProviderError::malformed(DataSource::Bcs, "no quote records"))?;
    Ok(records
        .iter()
        .filter_map(|record| {
            let ticker = record.get("ticker").and_then(Value::as_str)?.trim();
            if ticker.is_empty() {
                return None;
            }
            let class_code = record
                .get("classCode")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .trim()
                .to_owned();
            let number_of = |name: &str| number(record.get(name));
            Some(Row {
                ticker: ticker.to_owned(),
                class_code,
                date_time: record
                    .get("dateTime")
                    .and_then(Value::as_str)
                    .and_then(parse_iso8601),
                status: number_of("securityTradingStatus").map(|status| status.round() as i64),
                bid: number_of("bid"),
                offer: number_of("offer"),
                last: number_of("last"),
                close: number_of("close"),
                change: number_of("change"),
            })
        })
        .collect())
}

/// The record of `ticker` in `class_code`: BCS writes a ticker back as it was asked for, and a
/// share typed in another case is the same share. A FORTS code's case is the contract's, so the
/// exact spelling is tried first. A record of another class is another market of the same ticker
/// (a share and its quotation-list copy), and a record that names no class is taken for this one.
fn row_of<'a>(records: &'a [Row], ticker: &str, class_code: &str) -> Option<&'a Row> {
    let same_class =
        |row: &&Row| row.class_code.is_empty() || row.class_code.eq_ignore_ascii_case(class_code);
    records
        .iter()
        .filter(same_class)
        .find(|row| row.ticker == ticker)
        .or_else(|| {
            records
                .iter()
                .filter(same_class)
                .find(|row| row.ticker.eq_ignore_ascii_case(ticker))
        })
}

/// A quote from one record: the last trade, else the mid of the book, else the previous session's
/// close. A record with none of them, or with a price of nothing, has no price to show and is no
/// quote.
///
/// BCS writes a figure it has none of as `0.0` rather than leaving it out (a record before the
/// first trade reads `last: 0.0, bid: 0.0, offer: 0.0`), so every figure is read as "there when it
/// is above nothing": a zero never becomes a price, half a book or a reference.
fn quote_of(row: &Row) -> Option<SourceQuote> {
    let last = positive(row.last);
    let close = positive(row.close);
    let mid = positive(row.bid)
        .zip(positive(row.offer))
        .map(|(bid, offer)| (bid + offer) / 2.0);
    let price = last.or(mid).or(close)?;
    // `close` is the reference the day's change is from; a record without one falls back to what
    // the change says the last price was measured against, when the last price was real.
    let from_change = match (last, row.change) {
        (Some(last), Some(change)) => Some(last - change),
        _ => None,
    };
    let previous_day_price = close.or(from_change).filter(|previous| *previous > 0.0);
    Some(SourceQuote {
        price,
        previous_day_price,
        volume_24h: None,
        volume_kind: Some(volume_kind(&row.class_code)),
        timestamp_ms: row.date_time,
        // The quote is dated by its own answer; only an undated one has no trade time.
        trade_time_unknown: row.date_time.is_none(),
        extended: None,
        market_closed: row.status.is_some_and(is_closed),
        // BCS lists markets, never a series the user keeps: no leg of a formula is its own.
        own: Vec::new(),
    })
}

/// A figure BCS wrote, when it wrote one: zero is a field it has none of.
fn positive(figure: Option<f64>) -> Option<f64> {
    figure.filter(|figure| *figure > 0.0)
}

/// Whether `securityTradingStatus` says the market is shut: `18` closed, `100` closing, `103` the
/// closing auction and `2` suspended. `17` trading, `101` opening, `102` the opening auction and
/// `104` the discrete auction are a market one can watch.
fn is_closed(status: i64) -> bool {
    matches!(status, 2 | 18 | 100 | 103)
}

/// What a record's volume counts: shares of MOEX, contracts of FORTS.
fn volume_kind(class_code: &str) -> VolumeKind {
    if class_code.eq_ignore_ascii_case(catalog::FUTURES_CLASS) {
        VolumeKind::Contracts
    } else {
        VolumeKind::Shares
    }
}
