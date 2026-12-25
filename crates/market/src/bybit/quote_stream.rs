//! Bybit's `tickers.<SYMBOL>` topics: the last trade, the price 24 hours ago, the volume and the
//! turnover of every market asked for. Each category is its own socket and topic path — spot on
//! `/v5/public/spot`, the perpetuals on `/v5/public/linear` and `/v5/public/inverse` — so a listing
//! is opened as one connection or two ([`QuoteSockets`]).
//!
//! Each topic is its own subscribe request (a request takes at most ten, and one unknown symbol
//! refuses the whole of it); the socket is kept alive with `{"op":"ping"}`. Spot sends the whole
//! ticker every time; the perpetuals send a snapshot and then only the fields that changed
//! (`"type":"delta"`), which is why a tick without `prevPrice24h` takes the price a day ago from
//! the 24-hour percentage it always carries.

use super::quotes::ticker;
use super::wire::Category;
use super::{Bybit, KEEPALIVE};
use crate::venue::socket::Session;
use crate::venue::streams::{QuoteSockets, QuoteStream, StreamTick, TickParser};
use crate::venue::ticker::number;
use degenview_market_core::exchange::Market;
use degenview_market_core::market::grammar::perpetual::{join_market, split_market};
use degenview_market_core::{DataSource, VenueSymbol};
use serde_json::{Value, json};
use std::time::Duration;

const HOST: &str = "stream.bybit.com";

/// One socket for each category the `products` fall into; they are all of `market`, as the app
/// names them.
fn sessions(market: Market, products: &[VenueSymbol]) -> Vec<Session> {
    let subscribe = |category: &Category| -> Vec<String> {
        products
            .iter()
            .map(|product| split_market(product.as_str()).0)
            .filter(|pair| Category::of(market, pair) == *category)
            .map(|pair| json!({"op": "subscribe", "args": [format!("tickers.{pair}")]}).to_string())
            .collect()
    };
    Category::all(market)
        .iter()
        .filter_map(|category| {
            let subscribe = subscribe(category);
            (!subscribe.is_empty()).then(|| Session {
                url: format!("wss://{HOST}/v5/public/{}", category.name()),
                host: HOST.to_owned(),
                port: 443,
                headers: Vec::new(),
                subscribe,
                // A thin market's ticker is quiet for minutes: the pong says the socket is alive,
                // and REST refreshes a product the socket stays quiet about.
                after: None,
                max_data_silence: Duration::from_secs(600),
                keepalive: KEEPALIVE,
            })
        })
        .collect()
}

/// `{"topic":"tickers.BTCUSDT","ts":1794913918523,"type":"snapshot","data":{"symbol":"BTCUSDT",
/// "lastPrice":"64303.3","prevPrice24h":"64675.6","volume24h":"…","turnover24h":"…",…}}`, from a
/// socket of `market`: the symbol is given as the app names it. A `delta` carries only what
/// changed, and the price a day ago it measures the change from is not among it: the 24-hour
/// percentage that comes with the price gives it back.
fn parse_tick(market: Market, text: &str) -> Option<StreamTick> {
    let value: Value = serde_json::from_str(text).ok()?;
    let pair = value
        .get("topic")?
        .as_str()?
        .strip_prefix("tickers.")?
        .to_uppercase();
    let data = value.get("data")?;
    let (product_id, mut quote) = ticker(Category::of(market, &pair), data)?;
    if quote.previous_day_price.is_none()
        && let Some(change) = number(data.get("price24hPcnt"))
        && 1.0 + change > 0.0
    {
        quote.previous_day_price = Some(quote.price / (1.0 + change));
    }
    quote.timestamp_ms = value.get("ts").and_then(Value::as_i64);
    Some(StreamTick {
        source: DataSource::Bybit,
        product_id: join_market(&product_id, market),
        quote,
    })
}

impl QuoteStream for Bybit {
    /// Spot and both perpetual categories stream, each on its own socket path.
    fn carries(&self, _: Market) -> bool {
        true
    }

    fn open(&self, market: Market, products: &[VenueSymbol]) -> QuoteSockets {
        // A parser is a bare function: one for each market's sockets.
        let parse: TickParser = match market {
            Market::Spot => |text| parse_tick(Market::Spot, text).into_iter().collect(),
            Market::Perpetual => |text| parse_tick(Market::Perpetual, text).into_iter().collect(),
        };
        QuoteSockets {
            sessions: sessions(market, products),
            parse,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use degenview_market_core::market::quote::VolumeKind;

    fn symbols(texts: &[&str]) -> Vec<VenueSymbol> {
        texts
            .iter()
            .map(|text| VenueSymbol::new(DataSource::Bybit, text))
            .collect()
    }

    /// The one session of `market`'s products.
    fn session(market: Market, products: &[VenueSymbol]) -> Session {
        let mut sessions = sessions(market, products);
        assert_eq!(sessions.len(), 1, "one category");
        sessions.pop().expect("a session")
    }

    fn messages(session: &Session) -> Vec<Value> {
        session
            .subscribe
            .iter()
            .map(|message| serde_json::from_str(message).unwrap())
            .collect()
    }

    #[test]
    fn every_product_is_its_own_subscribe_request() {
        let session = session(Market::Spot, &symbols(&["BTCUSDT", "ETHUSDC"]));
        assert_eq!(session.url, "wss://stream.bybit.com/v5/public/spot");
        assert_eq!(
            messages(&session),
            [
                json!({"op": "subscribe", "args": ["tickers.BTCUSDT"]}),
                json!({"op": "subscribe", "args": ["tickers.ETHUSDC"]}),
            ]
        );
    }

    #[test]
    fn the_perpetuals_stream_from_their_categories_without_the_apps_suffix() {
        let session = session(Market::Perpetual, &symbols(&["BTCUSDT.P"]));
        assert_eq!(session.url, "wss://stream.bybit.com/v5/public/linear");
        assert_eq!(
            messages(&session),
            [json!({"op": "subscribe", "args": ["tickers.BTCUSDT"]})]
        );

        let sockets = sessions(
            Market::Perpetual,
            &symbols(&["BTCUSD.P", "BTCUSDT.P", "ETHUSD.P"]),
        );
        let urls: Vec<&str> = sockets.iter().map(|session| session.url.as_str()).collect();
        assert_eq!(
            urls,
            [
                "wss://stream.bybit.com/v5/public/linear",
                "wss://stream.bybit.com/v5/public/inverse"
            ]
        );
        assert_eq!(sockets[0].subscribe.len(), 1);
        assert_eq!(sockets[1].subscribe.len(), 2);
        assert!(sockets[1].subscribe[0].contains(r#""tickers.BTCUSD""#));
    }

    #[test]
    fn parses_a_ticker_with_the_price_a_day_ago_and_ignores_the_rest() {
        let text = r#"{"topic":"tickers.BTCUSDT","ts":1794913918523,"type":"snapshot","cs":1,"data":{"symbol":"BTCUSDT","lastPrice":"64303.3","highPrice24h":"65691.2","lowPrice24h":"63906.1","prevPrice24h":"64675.6","volume24h":"12400.5","turnover24h":"801846107.8","price24hPcnt":"-0.0058","usdIndexPrice":"64231.4"}}"#;
        let tick = parse_tick(Market::Spot, text).expect("tick");
        assert_eq!(tick.source, DataSource::Bybit);
        assert_eq!(tick.product_id, "BTCUSDT");
        assert_eq!(tick.quote.price, 64_303.3);
        assert_eq!(tick.quote.previous_day_price, Some(64_675.6));
        assert_eq!(tick.quote.timestamp_ms, Some(1_794_913_918_523));
        assert_eq!(
            (tick.quote.volume_24h, tick.quote.volume_kind),
            (Some(801_846_107.8), Some(VolumeKind::QuoteCurrency))
        );

        for ignored in [
            r#"{"success":true,"ret_msg":"subscribe","op":"subscribe"}"#,
            r#"{"success":true,"ret_msg":"pong","op":"ping"}"#,
            r#"{"topic":"kline.1.BTCUSDT","data":[]}"#,
            r#"{"topic":"tickers.BTCUSDT","data":{"symbol":"BTCUSDT","lastPrice":"0"}}"#,
            r#"{"topic":"tickers.BTCUSDT","data":[]}"#,
            "not json",
        ] {
            assert!(parse_tick(Market::Spot, ignored).is_none(), "{ignored}");
        }
    }

    #[test]
    fn a_perpetual_tick_is_named_as_the_app_names_it() {
        let text = r#"{"topic":"tickers.BTCUSDT","ts":1794913918523,"type":"snapshot","data":{"symbol":"BTCUSDT","lastPrice":"64303.3","prevPrice24h":"64675.6","volume24h":"12400.5","turnover24h":"801846107.8","price24hPcnt":"-0.0058"}}"#;
        let tick = parse_tick(Market::Perpetual, text).expect("tick");
        assert_eq!(tick.product_id, "BTCUSDT.P");
        assert_eq!(tick.quote.previous_day_price, Some(64_675.6));
        let text = r#"{"topic":"tickers.BTCUSD","ts":1,"type":"snapshot","data":{"symbol":"BTCUSD","lastPrice":"64303.3","prevPrice24h":"64675.6","volume24h":"5000000","turnover24h":"77.5","price24hPcnt":"-0.0058"}}"#;
        let tick = parse_tick(Market::Perpetual, text).expect("tick");
        assert_eq!(tick.product_id, "BTCUSD.P");
        assert_eq!(
            (tick.quote.volume_24h, tick.quote.volume_kind),
            (Some(5_000_000.0), Some(VolumeKind::QuoteCurrency)),
            "an inverse contract's volume is the dollars"
        );
    }

    #[test]
    fn a_delta_takes_the_change_from_the_24_hour_percentage_it_carries() {
        // A perpetual's delta carries the price and the percentage, never `prevPrice24h`.
        let text = r#"{"topic":"tickers.BTCUSDT","ts":1797244765659,"type":"delta","cs":870810397821,"data":{"symbol":"BTCUSDT","lastPrice":"46864.90","price24hPcnt":"-0.017587","turnover24h":"2711356027.3516","volume24h":"57782.42"}}"#;
        let tick = parse_tick(Market::Perpetual, text).expect("tick");
        assert_eq!(tick.product_id, "BTCUSDT.P");
        let previous = tick.quote.previous_day_price.expect("a price a day ago");
        // The percentage comes rounded to six places: the price it measures from is that close.
        assert!(
            (previous - 47_703.9).abs() < 0.1,
            "the percentage measures the change from {previous}"
        );
    }
}
