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
//!
//! The token is taken once, when the socket opens: a rotation after the 24 hours of an access token
//! reaches the REST rounds but not an open socket, which keeps the handshake it was opened with
//! until it drops and reconnects. Reopening a feed on a token change is a later iteration.

use super::Bcs;
use super::catalog::FUTURES_CLASS;
use super::wire;
use crate::venue::streams::{QuoteSockets, QuoteStream, StreamTick};
use crate::venue::ticker::number;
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

impl QuoteStream for Bcs {
    fn carries(&self, market: Market) -> bool {
        market == Market::Spot
    }

    fn open(&self, _: Market, products: &[VenueSymbol]) -> QuoteSockets {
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
        QuoteSockets::one(wire::session(token.as_deref(), subscribe), parse_ticks)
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
    let price_of = |key: &str| number(row.get(key)).filter(|price| *price > 0.0);
    let last = price_of("last");
    // The last trade, else the middle of the book, else the previous session's close: the order
    // the REST quotes are read in.
    let mid = price_of("bid")
        .zip(price_of("offer"))
        .map(|(bid, offer)| (bid + offer) / 2.0);
    let close = price_of("close");
    let price = last.or(mid).or(close)?;
    let timestamp_ms = row
        .get("dateTime")
        .and_then(Value::as_str)
        .and_then(parse_iso8601);
    // `close` is the reference the day's change is measured from; where BCS does not say one, the
    // change says what the last price was measured against.
    let from_change = last
        .zip(number(row.get("change")))
        .map(|(last, change)| last - change);
    Some(StreamTick {
        source: DataSource::Bcs,
        product_id: product_id.to_owned(),
        quote: SourceQuote {
            price,
            previous_day_price: close.or(from_change).filter(|previous| *previous > 0.0),
            // BCS's quotes carry no volume: the watchlist shows what its REST round read.
            volume_24h: None,
            volume_kind: Some(volume_kind(
                product_id,
                row.get("classCode").and_then(Value::as_str),
            )),
            timestamp_ms,
            extended: None,
            market_closed: number(row.get("securityTradingStatus"))
                .map(|status| status.round() as i64)
                .is_some_and(is_closed),
            // The quote is dated by its own answer; only an undated one has no trade time.
            trade_time_unknown: timestamp_ms.is_none(),
            // BCS lists markets, never a series the user keeps: no leg of a formula is its own.
            own: Vec::new(),
        },
    })
}

/// Whether `securityTradingStatus` says the market is shut: `18` closed, `100` closing, `103` the
/// closing auction and `2` suspended. `17` trading, `101` opening, `102` the opening auction and
/// `104` the discrete auction are a market one can watch.
fn is_closed(status: i64) -> bool {
    matches!(status, 2 | 18 | 100 | 103)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::fakes::Rig;

    /// SBER on TQBR, trading: the last trade, the previous close and a change that is not simply
    /// `last - close` — so the close is what the reference must be read from.
    const SHARE: &str = r#"{"responseType":"Quotes","ticker":"SBER","classCode":"TQBR",
        "bid":244.30,"offer":244.35,"last":244.40,"close":243.90,"open":243.95,"high":244.60,
        "low":243.80,"change":0.10,"changeRate":0.21,"securityTradingStatus":17,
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
    fn a_share_quote_is_its_last_trade_with_the_previous_close_as_its_reference() {
        let quote = parse_one(SHARE);
        assert_eq!(quote.source, DataSource::Bcs);
        assert_eq!(quote.product_id, "SBER");
        assert_eq!(quote.quote.price, 244.40);
        // The close, not `last - change` (244.30), is the reference.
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

        // `2` suspended, `18` closed, `100` closing and `103` the closing auction.
        for status in [2, 18, 100, 103] {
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
    fn a_quote_without_a_trade_prices_its_book_and_its_close_is_the_reference() {
        // Neither a trade nor a book: the previous close is the price and its own reference.
        let close_only =
            r#"{"responseType":"Quotes","ticker":"SBER","classCode":"TQBR","close":243.90}"#;
        let quote = parse_one(close_only);
        assert_eq!(quote.quote.price, 243.90);
        assert_eq!(quote.quote.previous_day_price, Some(243.90));
        assert_eq!(quote.quote.timestamp_ms, None);
        assert!(
            quote.quote.trade_time_unknown,
            "an undated quote has no trade time"
        );

        // A book is the price between a last trade and a close; the close stays the reference.
        let book = r#"{"responseType":"Quotes","ticker":"SBER","classCode":"TQBR","bid":244.30,"offer":244.40,"close":243.90}"#;
        let quote = parse_one(book);
        assert!(
            (quote.quote.price - 244.35).abs() < 1e-9,
            "{}",
            quote.quote.price
        );
        assert_eq!(quote.quote.previous_day_price, Some(243.90));

        // Without a close, the change says what the last price was measured against.
        let changed = r#"{"responseType":"Quotes","ticker":"SBER","last":244.40,"change":-2.50}"#;
        assert_eq!(parse_one(changed).quote.previous_day_price, Some(246.90));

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
        let sockets = QuoteStream::open(&venue, Market::Spot, &products);
        let (session, parse) = (&sockets.sessions[0], sockets.parse);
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
        let sockets = QuoteStream::open(&venue(), Market::Spot, &[]);
        let session = &sockets.sessions[0];
        assert!(session.subscribe.is_empty());
    }
}
