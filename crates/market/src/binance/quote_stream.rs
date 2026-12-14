//! Binance's `@ticker` streams on the public spot socket: the last price, the open 24 hours ago,
//! the volume and the turnover of every market asked for. The streams are named in the
//! subscription, as OKX's are: the watched set changes with every highlight of the symbol picker,
//! and an address may open only so many connections a minute, so the open socket subscribes and
//! unsubscribes instead of being dialled again.
//!
//! Only spot is carried: the USDⓈ-M perpetuals are served by another host (`fstream.binance.com`),
//! and the watchlist keeps one socket per source, so perpetuals are polled instead
//! (`QuoteStream::carries`).

use super::quotes::source_quote;
use super::{Binance, endpoints};
use crate::url::encode_component;
use crate::venue::socket::{Keepalive, Session};
use crate::venue::streams::{QuoteStream, StreamTick, TickParser};
use crate::venue::ticker::number;
use degenview_market_core::exchange::Market;
use degenview_market_core::market::grammar::perpetual::split_market;
use degenview_market_core::{DataSource, VenueSymbol};
use serde_json::{Value, json};
use std::collections::HashSet;
use std::time::Duration;

/// The market whose socket is opened. Spot and the perpetuals cannot share one connection: they
/// are different hosts, and the watchlist opens one socket per source.
const CARRIED: Market = Market::Spot;

/// How many markets one connection subscribes to. Binance takes 1,024 streams on a connection, but
/// the subscription frame is a message like any other, so this keeps it to a few kilobytes that
/// every proxy along the way carries. The rest are beyond the socket still: the engine holds them
/// as streamed, so each gets one REST fill after the fallback delay and then the 30 s refresh of a
/// quiet market (a follow-up opens several connections a listing).
const MAX_PRODUCTS: usize = 256;

/// The markets the connection has room for: the first of those asked for.
fn carried(products: &[VenueSymbol]) -> &[VenueSymbol] {
    &products[..products.len().min(MAX_PRODUCTS)]
}

/// The stream a market's ticker is: Binance names the pair in lower case.
fn stream(product: &VenueSymbol) -> String {
    let pair = split_market(product.as_str()).0.to_lowercase();
    format!("{}@ticker", encode_component(&pair))
}

fn session(products: &[VenueSymbol]) -> Session {
    let endpoints = endpoints(CARRIED);
    let streams: Vec<String> = carried(products).iter().map(stream).collect();
    let subscribe = if streams.is_empty() {
        Vec::new()
    } else {
        vec![json!({"method": "SUBSCRIBE", "params": streams, "id": 1}).to_string()]
    };
    Session {
        url: endpoints.ticker_stream_url.to_owned(),
        host: endpoints.stream_host.to_owned(),
        port: 443,
        headers: Vec::new(),
        subscribe,
        // `@ticker` pushes about once a second, and the transport pings a link that has said
        // nothing for 15 s and drops one that does not answer within 10 s: this is only a backstop,
        // so a market that stops trading does not cost a reconnect.
        max_data_silence: Duration::from_secs(600),
        keepalive: Keepalive::Frame,
    }
}

/// What the open connection is told to leave and take up. Binance answers each frame with
/// `{"result":null,"id":…}`, which is no stream's message and is ignored. Leaving first, so the
/// connection never holds more than it may; the ids only pair an answer with its request, and the
/// answers are not read.
fn resubscribe(from: &[VenueSymbol], to: &[VenueSymbol]) -> Vec<String> {
    let (from, to) = (carried(from), carried(to));
    let frame = |products: &[VenueSymbol], method: &str, leave: &[VenueSymbol], id: u8| {
        let leave: HashSet<&str> = leave.iter().map(VenueSymbol::as_str).collect();
        let mut named = HashSet::new();
        let params: Vec<String> = products
            .iter()
            .filter(|product| !leave.contains(product.as_str()))
            .map(stream)
            .filter(|stream| named.insert(stream.clone()))
            .collect();
        (!params.is_empty())
            .then(|| json!({"method": method, "params": params, "id": id}).to_string())
    };
    [
        frame(from, "UNSUBSCRIBE", to, 1),
        frame(to, "SUBSCRIBE", from, 2),
    ]
    .into_iter()
    .flatten()
    .collect()
}

/// `{"stream":"btcusdt@ticker","data":{"e":"24hrTicker","E":…,"s":"BTCUSDT","o":"…","c":"…",
/// "v":"…","q":"…",…}}`, from the spot socket: the symbol is given as the app names it.
fn parse_tick(text: &str) -> Option<StreamTick> {
    let value: Value = serde_json::from_str(text).ok()?;
    let pair = value
        .get("stream")?
        .as_str()?
        .strip_suffix("@ticker")?
        .to_uppercase();
    let ticker = value.get("data")?;
    let price = number(ticker.get("c")).filter(|price| *price > 0.0)?;
    let mut quote = source_quote(
        &pair,
        price,
        number(ticker.get("o")),
        number(ticker.get("v")),
        number(ticker.get("q")),
    );
    quote.timestamp_ms = ticker.get("E").and_then(Value::as_i64);
    Some(StreamTick {
        source: DataSource::Binance,
        product_id: pair,
        quote,
    })
}

impl QuoteStream for Binance {
    fn open(&self, products: &[VenueSymbol]) -> (Session, TickParser) {
        (session(products), |text| {
            parse_tick(text).into_iter().collect()
        })
    }

    fn change(&self, from: &[VenueSymbol], to: &[VenueSymbol]) -> Option<Vec<String>> {
        Some(resubscribe(from, to))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::fakes::Rig;
    use degenview_market_core::market::quote::VolumeKind;

    fn symbols(texts: &[&str]) -> Vec<VenueSymbol> {
        texts
            .iter()
            .map(|text| VenueSymbol::new(DataSource::Binance, text))
            .collect()
    }

    fn venue() -> Binance {
        Binance::new(&Rig::new().context())
    }

    fn messages(session: &Session) -> Vec<Value> {
        session
            .subscribe
            .iter()
            .map(|message| serde_json::from_str(message).unwrap())
            .collect()
    }

    #[test]
    fn the_lower_cased_pairs_are_subscribed_on_the_ticker_stream() {
        let session = session(&symbols(&["BTCUSDT", "ETHUSDT"]));
        assert_eq!(session.url, "wss://stream.binance.com/stream");
        assert_eq!(session.host, "stream.binance.com");
        assert_eq!(
            messages(&session),
            [json!({
                "method": "SUBSCRIBE",
                "params": ["btcusdt@ticker", "ethusdt@ticker"],
                "id": 1,
            })]
        );
    }

    #[test]
    fn the_socket_carries_spot_and_the_perpetuals_keep_their_poll() {
        let venue = venue();
        assert!(venue.carries(Market::Spot));
        assert!(!venue.carries(Market::Perpetual));
    }

    #[test]
    fn a_changed_set_leaves_and_joins_on_the_open_connection() {
        let from = symbols(&["BTCUSDT", "ETHUSDT"]);
        let to = symbols(&["BTCUSDT", "XRPUSDT", "xrpusdt"]);
        let frames: Vec<Value> = resubscribe(&from, &to)
            .iter()
            .map(|frame| serde_json::from_str(frame).unwrap())
            .collect();
        assert_eq!(
            frames,
            [
                json!({"method": "UNSUBSCRIBE", "params": ["ethusdt@ticker"], "id": 1}),
                json!({"method": "SUBSCRIBE", "params": ["xrpusdt@ticker"], "id": 2}),
            ],
            "a market both sets show is left alone, and a pair named twice is one stream"
        );
        assert!(resubscribe(&from, &from).is_empty());
        assert_eq!(resubscribe(&[], &to).len(), 1, "nothing to leave");
        assert_eq!(resubscribe(&from, &[]).len(), 1, "nothing to join");
    }

    #[test]
    fn parses_a_ticker_with_the_price_a_day_ago_and_ignores_the_rest() {
        let text = r#"{"stream":"btcusdt@ticker","data":{"e":"24hrTicker","E":1700000000123,"s":"BTCUSDT","p":"150.5","P":"0.22","o":"64200.1","h":"64900.0","l":"63800.0","c":"64350.6","v":"12400.5","q":"801846107.8","O":1699913600000,"C":1700000000000}}"#;
        let tick = parse_tick(text).expect("tick");
        assert_eq!(tick.source, DataSource::Binance);
        assert_eq!(tick.product_id, "BTCUSDT");
        assert_eq!(tick.quote.price, 64_350.6);
        assert_eq!(tick.quote.previous_day_price, Some(64_200.1));
        assert_eq!(tick.quote.timestamp_ms, Some(1_700_000_000_123));
        assert_eq!(
            (tick.quote.volume_24h, tick.quote.volume_kind),
            (Some(801_846_107.8), Some(VolumeKind::QuoteCurrency))
        );

        for ignored in [
            r#"{"result":null,"id":1}"#,
            r#"{"stream":"btcusdt@kline_1m","data":{"k":{"c":"1"}}}"#,
            r#"{"stream":"btcusdt@ticker","data":{"c":"0","o":"1"}}"#,
            r#"{"stream":"btcusdt@ticker","data":{"o":"1"}}"#,
            r#"{"stream":"btcusdt@ticker","data":[]}"#,
            "not json",
        ] {
            assert!(parse_tick(ignored).is_none(), "{ignored}");
        }
    }

    #[test]
    fn a_pair_that_is_not_dollar_quoted_reports_the_units_traded() {
        let text = r#"{"stream":"ethbtc@ticker","data":{"c":"0.05","o":"0.049","v":"2000","q":"100","E":1}}"#;
        let tick = parse_tick(text).expect("tick");
        assert_eq!(
            (tick.quote.volume_24h, tick.quote.volume_kind),
            (Some(2_000.0), Some(VolumeKind::Base))
        );
    }

    #[test]
    fn one_socket_takes_the_first_markets_and_the_rest_keep_their_refresh() {
        let products: Vec<VenueSymbol> = (0..MAX_PRODUCTS + 4)
            .map(|index| VenueSymbol::new(DataSource::Binance, &format!("S{index:03}USDT")))
            .collect();
        let session = session(&products);
        let [subscribe] = &messages(&session)[..] else {
            panic!("one subscription");
        };
        assert_eq!(subscribe["params"].as_array().unwrap().len(), MAX_PRODUCTS);
        assert!(
            session.subscribe[0].len() < 8 * 1024,
            "{}",
            session.subscribe[0].len()
        );
    }
}
