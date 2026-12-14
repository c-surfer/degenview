//! Binance's `@ticker` streams on the public spot socket: the last price, the open 24 hours ago,
//! the volume and the turnover of every market asked for. The symbols are in the URL, as the kline
//! socket's are (`candle_stream`): one combined stream, nothing sent.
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
use degenview_market_core::market::grammar::perpetual::{join_market, split_market};
use degenview_market_core::{DataSource, VenueSymbol};
use serde_json::Value;
use std::time::Duration;

/// The market whose socket is opened. Spot and the perpetuals cannot share one connection: they
/// are different hosts, and the watchlist opens one socket per source.
const CARRIED: Market = Market::Spot;

/// How many markets one connection subscribes to. Binance takes 1,024 streams on a connection, but
/// the list goes in the URL, so this keeps it to a few kilobytes that every proxy along the way
/// carries. A sidebar showing more is out of the ordinary: the rest keep their REST refresh.
const MAX_PRODUCTS: usize = 256;

fn session(products: &[VenueSymbol]) -> Session {
    let endpoints = endpoints(CARRIED);
    let streams = products
        .iter()
        .take(MAX_PRODUCTS)
        .map(|product| {
            let pair = split_market(product.as_str()).0.to_lowercase();
            format!("{}@ticker", encode_component(&pair))
        })
        .collect::<Vec<_>>()
        .join("/");
    Session {
        url: format!("{}?streams={streams}", endpoints.ticker_stream_url),
        host: endpoints.stream_host.to_owned(),
        port: 443,
        headers: Vec::new(),
        subscribe: Vec::new(),
        // A thin market's ticker is quiet for minutes: the pings say the socket is alive, and REST
        // refreshes a market the socket stays quiet about.
        max_data_silence: Duration::from_secs(600),
        keepalive: Keepalive::Frame,
    }
}

/// `{"stream":"btcusdt@ticker","data":{"e":"24hrTicker","E":…,"s":"BTCUSDT","o":"…","c":"…",
/// "v":"…","q":"…",…}}`, from `market`'s socket: the symbol is given as the app names it.
fn parse_tick(market: Market, text: &str) -> Option<StreamTick> {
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
        product_id: join_market(&pair, market),
        quote,
    })
}

impl QuoteStream for Binance {
    fn open(&self, products: &[VenueSymbol]) -> (Session, TickParser) {
        (session(products), |text| {
            parse_tick(CARRIED, text).into_iter().collect()
        })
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

    #[test]
    fn the_lower_cased_pairs_are_in_the_url() {
        let session = session(&symbols(&["BTCUSDT", "ETHUSDT"]));
        assert_eq!(
            session.url,
            "wss://stream.binance.com/stream?streams=btcusdt@ticker/ethusdt@ticker"
        );
        assert_eq!(session.host, "stream.binance.com");
        assert!(session.subscribe.is_empty());
    }

    #[test]
    fn the_socket_carries_spot_and_the_perpetuals_keep_their_poll() {
        let venue = venue();
        assert!(venue.carries(Market::Spot));
        assert!(!venue.carries(Market::Perpetual));
    }

    #[test]
    fn parses_a_ticker_with_the_price_a_day_ago_and_ignores_the_rest() {
        let text = r#"{"stream":"btcusdt@ticker","data":{"e":"24hrTicker","E":1700000000123,"s":"BTCUSDT","p":"150.5","P":"0.22","o":"64200.1","h":"64900.0","l":"63800.0","c":"64350.6","v":"12400.5","q":"801846107.8","O":1699913600000,"C":1700000000000}}"#;
        let tick = parse_tick(Market::Spot, text).expect("tick");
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
            assert!(parse_tick(Market::Spot, ignored).is_none(), "{ignored}");
        }
    }

    #[test]
    fn a_pair_that_is_not_dollar_quoted_reports_the_units_traded() {
        let text = r#"{"stream":"ethbtc@ticker","data":{"c":"0.05","o":"0.049","v":"2000","q":"100","E":1}}"#;
        let tick = parse_tick(Market::Spot, text).expect("tick");
        assert_eq!(
            (tick.quote.volume_24h, tick.quote.volume_kind),
            (Some(2_000.0), Some(VolumeKind::Base))
        );
    }

    #[test]
    fn a_perpetual_message_is_named_as_the_app_names_it() {
        let text = r#"{"stream":"btcusdt@ticker","data":{"c":"2","o":"1","v":"5","q":"10","E":1}}"#;
        let tick = parse_tick(Market::Perpetual, text).expect("tick");
        assert_eq!(tick.product_id, "BTCUSDT.P");
    }

    #[test]
    fn one_socket_takes_the_first_markets_and_the_rest_keep_their_refresh() {
        let products: Vec<VenueSymbol> = (0..MAX_PRODUCTS + 4)
            .map(|index| VenueSymbol::new(DataSource::Binance, &format!("S{index:03}USDT")))
            .collect();
        let session = session(&products);
        assert_eq!(session.url.matches("@ticker").count(), MAX_PRODUCTS);
        assert!(session.url.len() < 8 * 1024, "{}", session.url.len());
    }
}
