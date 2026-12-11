//! Watchlist prices from BCS's `market-data/ws` socket (`dataType` 3, quotes): one connection for
//! the whole watchlist, the token in the handshake ([`wire::session`]) and every `(ticker,
//! classCode)` pair named in one subscription. The message is a flat quote — the last trade, the
//! previous close, the book and the trading status — not a nested `quote` object.
//!
//! A connection carries 100 instruments. The trait opens one socket per call, so a watchlist of
//! more than 100 markets is subscribed only in its first 100 here; the rest keep their REST poll.
//! Subscriptions are not changed on an open connection ([`QuoteStream::change`] answers `None`):
//! BCS allows ten messages a second, and a reconnect that resends the one subscription leaves room
//! for a second source's.

use super::Bcs;
use super::catalog::FUTURES_CLASS;
use super::wire;
use crate::venue::socket::Session;
use crate::venue::streams::{QuoteStream, StreamTick, TickParser};
use degenview_market_core::calendar::parse_iso8601;
use degenview_market_core::exchange::Market;
use degenview_market_core::market::quote::{SourceQuote, VolumeKind};
use degenview_market_core::{DataSource, VenueSymbol};
use serde_json::{Value, json};

/// BCS's market data socket takes at most 100 instruments a connection.
const INSTRUMENTS_PER_SOCKET: usize = 100;

/// …and a message of at most 8 KB, a limit an unusually long ticker can reach before 100 of them
/// do.
const MAX_SUBSCRIPTION_BYTES: usize = 8 * 1024;

/// The trading statuses that mean the market is shut: `18` closed, `100` closing, `103` the
/// closing auction (`17` open, `101` opening, `102` and `104` auctions are live prices).
const SHUT_STATUSES: [i64; 3] = [18, 100, 103];

impl QuoteStream for Bcs {
    fn carries(&self, market: Market) -> bool {
        market == Market::Spot
    }

    fn open(&self, products: &[VenueSymbol]) -> (Session, TickParser) {
        // One socket, the first hundred: the trait hands back one connection and the watchlist's
        // coordinator sends every market it shows. Beyond that the rest keep their REST poll.
        let subscribe = if products.is_empty() {
            Vec::new()
        } else {
            vec![subscription(self, &products[..socket_len(self, products)])]
        };
        // Without a token the socket is refused (401) and the watchlist polls REST, which says the
        // key is missing.
        let token = self.token().ok();
        (wire::session(token.as_deref(), subscribe), parse_ticks)
    }
}

/// The one subscription of the socket: quotes (`dataType` 3) of `products`, each by its
/// `(ticker, classCode)` pair.
fn subscription(venue: &Bcs, products: &[VenueSymbol]) -> String {
    let instruments: Vec<Value> = products
        .iter()
        .map(|product| {
            json!({
                "ticker": product.as_str(),
                "classCode": venue.class_code(product.as_str()),
            })
        })
        .collect();
    json!({
        "subscribeType": 0,
        "dataType": 3,
        "instruments": instruments,
    })
    .to_string()
}

/// How many of `products` one message holds: 100, or fewer while their names make the message
/// outgrow BCS's 8 KB limit.
fn socket_len(venue: &Bcs, products: &[VenueSymbol]) -> usize {
    let mut end = products.len().min(INSTRUMENTS_PER_SOCKET);
    while end > 1 && subscription(venue, &products[..end]).len() > MAX_SUBSCRIPTION_BYTES {
        end /= 2;
    }
    end
}

/// `{"responseType":"Quotes","ticker":"SBER","classCode":"TQBR","bid":…,"offer":…,"last":…,
/// "close":…,"open":…,"change":…,"securityTradingStatus":17,"dateTime":"…Z","type":"refresh"}`:
/// the quote's price and the figures beside it. Every other topic and a message without a price
/// carry no tick.
fn parse_ticks(text: &str) -> Vec<StreamTick> {
    parse_quote(text).into_iter().collect()
}

fn parse_quote(text: &str) -> Option<StreamTick> {
    let value: Value = serde_json::from_str(text).ok()?;
    if value.get("responseType")?.as_str()? != "Quotes" {
        return None;
    }
    // The quote is a flat object; a build of the socket that wraps it in `quote` is read too.
    let row = match value.get("quote") {
        Some(quote) if quote.is_object() => quote,
        _ => &value,
    };
    let product_id = row.get("ticker")?.as_str()?.trim();
    if product_id.is_empty() {
        return None;
    }
    let trade = |key: &str| number(row, key).filter(|price| *price > 0.0);
    let last = trade("last");
    let bid_offer = trade("bid").zip(trade("offer"));
    // The last trade, else the previous close, else the middle of the book.
    let price = last
        .or_else(|| trade("close"))
        .or_else(|| bid_offer.map(|(bid, offer)| (bid + offer) / 2.0))?;
    Some(StreamTick {
        source: DataSource::Bcs,
        product_id: product_id.to_owned(),
        quote: SourceQuote {
            price,
            // The change is measured from the previous close: the price it moved from is the last
            // trade less the change. A quote that sends no change says none.
            previous_day_price: last
                .zip(number(row, "change"))
                .map(|(last, change)| last - change)
                .filter(|previous| *previous > 0.0),
            // BCS's quotes carry no volume: the watchlist shows what its REST round read.
            volume_24h: None,
            volume_kind: Some(volume_kind(
                product_id,
                row.get("classCode").and_then(Value::as_str),
            )),
            timestamp_ms: row
                .get("dateTime")
                .and_then(Value::as_str)
                .and_then(parse_iso8601),
            extended: None,
            market_closed: row
                .get("securityTradingStatus")
                .and_then(integer)
                .is_some_and(|status| SHUT_STATUSES.contains(&status)),
            trade_time_unknown: false,
        },
    })
}

/// What a quote's volume counts: FORTS contracts on `SPBFUT`, shares of everything else. A message
/// that names no class is read by its ticker's shape, as every BCS request is
/// ([`Bcs::class_code`]).
fn volume_kind(ticker: &str, class_code: Option<&str>) -> VolumeKind {
    let class = class_code.map(str::trim).filter(|class| !class.is_empty());
    let contracts = match class {
        Some(class) => class.eq_ignore_ascii_case(FUTURES_CLASS),
        None => DataSource::Bcs.syminfo_kind(ticker) == "futures",
    };
    if contracts {
        VolumeKind::Contracts
    } else {
        VolumeKind::Shares
    }
}

/// A field a message may write as a JSON number or as text (`"244.20"`).
fn number(value: &Value, key: &str) -> Option<f64> {
    match value.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

/// A whole number a message may write as a JSON number or as text (`"18"`).
fn integer(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::fakes::Rig;

    /// SBER on TQBR, trading: the last trade, the previous close and the change from it.
    const SHARE: &str = r#"{"responseType":"Quotes","ticker":"SBER","classCode":"TQBR",
        "bid":244.30,"offer":244.35,"last":244.40,"close":243.90,"open":243.95,"high":244.60,
        "low":243.80,"change":0.50,"changeRate":0.21,"securityTradingStatus":17,
        "dateTime":"2025-11-14T10:00:00.123Z","type":"refresh"}"#;

    /// SRZ5 on SPBFUT, shut, with no trade: the middle of its book is its price.
    const FUTURE: &str = r#"{"responseType":"Quotes","ticker":"SRZ5","classCode":"SPBFUT",
        "bid":60000,"offer":60010,"open":59960,"securityTradingStatus":18,
        "dateTime":"2025-11-14T18:45:00.000Z","type":"refresh"}"#;

    fn venue() -> Bcs {
        let rig = Rig::new();
        rig.credentials.save_bcs("t0k3n");
        Bcs::new(&rig.context())
    }

    fn products(count: usize) -> Vec<VenueSymbol> {
        (0..count)
            .map(|index| VenueSymbol::new(DataSource::Bcs, &format!("SEC{index}")))
            .collect()
    }

    fn parse_one(text: &str) -> StreamTick {
        let [tick] = &parse_ticks(text)[..] else {
            panic!("one tick: {text}");
        };
        tick.clone()
    }

    #[test]
    fn a_share_quote_is_its_last_trade_with_the_change_from_the_previous_close() {
        let quote = parse_one(SHARE);
        assert_eq!(quote.source, DataSource::Bcs);
        assert_eq!(quote.product_id, "SBER");
        assert_eq!(quote.quote.price, 244.40);
        assert_eq!(quote.quote.previous_day_price, Some(243.90));
        assert_eq!(quote.quote.volume_24h, None);
        assert_eq!(quote.quote.volume_kind, Some(VolumeKind::Shares));
        assert_eq!(quote.quote.timestamp_ms, Some(1_763_114_400_123));
        assert!(!quote.quote.market_closed);
        assert!(!quote.quote.trade_time_unknown);
    }

    #[test]
    fn a_future_quote_counts_contracts_and_a_shut_auction_price_is_its_book() {
        let quote = parse_one(FUTURE);
        assert_eq!(quote.product_id, "SRZ5");
        assert_eq!(quote.quote.price, 60_005.0);
        assert_eq!(quote.quote.previous_day_price, None);
        assert_eq!(quote.quote.volume_kind, Some(VolumeKind::Contracts));
        assert!(quote.quote.market_closed);

        for status in [100, 103] {
            let text = FUTURE.replace(
                "\"securityTradingStatus\":18",
                &format!("\"securityTradingStatus\":{status}"),
            );
            assert!(parse_one(&text).quote.market_closed, "{status}");
        }
        // 17 is open, 101 opening and 102 and 104 auctions: the market trades.
        for status in [17, 101, 102, 104] {
            let text = FUTURE.replace(
                "\"securityTradingStatus\":18",
                &format!("\"securityTradingStatus\":{status}"),
            );
            assert!(!parse_one(&text).quote.market_closed, "{status}");
        }
    }

    #[test]
    fn numbers_and_statuses_written_as_text_are_read_as_well() {
        let text = SHARE
            .replace("\"last\":244.40", "\"last\":\"244.40\"")
            .replace("\"bid\":244.30", "\"bid\":\"244.30\"")
            .replace(
                "\"securityTradingStatus\":17",
                "\"securityTradingStatus\":\"18\"",
            );
        let quote = parse_one(&text);
        assert_eq!(quote.quote.price, 244.40);
        assert!(quote.quote.market_closed);
    }

    #[test]
    fn the_previous_close_prices_a_quote_without_a_trade_and_a_quote_without_a_price_is_none() {
        let close_only =
            r#"{"responseType":"Quotes","ticker":"SBER","classCode":"TQBR","close":243.90}"#;
        let quote = parse_one(close_only);
        assert_eq!(quote.quote.price, 243.90);
        assert_eq!(quote.quote.previous_day_price, None);
        assert_eq!(quote.quote.timestamp_ms, None);

        // A quote wrapped in `quote` is read where the flat one would be.
        let wrapped = format!(r#"{{"responseType":"Quotes","quote":{}}}"#, SHARE.trim());
        assert_eq!(parse_one(&wrapped).quote.price, 244.40);

        for ignored in [
            r#"{"responseType":"Quotes","ticker":"SBER"}"#,
            r#"{"responseType":"Quotes"}"#,
            r#"{"responseType":"Quotes","quote":[]}"#,
        ] {
            assert!(parse_ticks(ignored).is_empty(), "{ignored}");
        }
    }

    #[test]
    fn other_topics_and_broken_text_are_no_tick() {
        for ignored in [
            r#"{"responseType":"CandleStickSuccess","ticker":"SBER","classCode":"TQBR"}"#,
            r#"{"responseType":"CandleStick","ticker":"SBER","open":244.20,"close":244.50,"high":244.70,"low":243.90,"volume":3200,"dateTime":"2025-11-14T10:00:00.000Z"}"#,
            r#"{"responseType":"LastTrades","ticker":"SBER","price":244.50,"quantity":2}"#,
            r#"{"responseType":"Quotes","errors":[{"message":"Input JSON structure does not match structure","code":"INCORRECT_JSON"}]}"#,
            "not json",
            "",
        ] {
            assert!(parse_ticks(ignored).is_empty(), "{ignored}");
        }
    }

    #[test]
    fn one_socket_subscribes_the_first_hundred_markets_and_carries_the_token() {
        let venue = venue();
        let products = products(150);
        let (session, parse) = QuoteStream::open(&venue, &products);
        let [subscribe] = &session.subscribe[..] else {
            panic!("one subscription");
        };
        assert_eq!(session.url, wire::MARKET_DATA_WS);
        let [(name, value)] = &session.headers[..] else {
            panic!("one header");
        };
        assert_eq!(name, "Authorization");
        assert!(value.starts_with("Bearer "));
        let message: Value = serde_json::from_str(subscribe).unwrap();
        assert_eq!(message["subscribeType"], 0);
        assert_eq!(message["dataType"], 3);
        let instruments = message["instruments"].as_array().unwrap();
        assert_eq!(instruments.len(), 100);
        assert_eq!(
            instruments[0],
            json!({"ticker": "SEC0", "classCode": "TQBR"})
        );
        assert_eq!(
            instruments[99],
            json!({"ticker": "SEC99", "classCode": "TQBR"})
        );
        assert!(subscribe.len() <= MAX_SUBSCRIPTION_BYTES);

        // A socket whose connection is open keeps its one subscription: no message a change.
        assert!(QuoteStream::change(&venue, &products[..1], &products[..2]).is_none());
        assert!(QuoteStream::finisher(&venue).is_none());

        // The parser is the same whichever socket read the message.
        assert_eq!(parse(SHARE)[0].product_id, "SBER");
    }

    #[test]
    fn without_markets_no_subscription_is_sent() {
        let (session, _) = QuoteStream::open(&venue(), &[]);
        assert!(session.subscribe.is_empty());
    }
}
