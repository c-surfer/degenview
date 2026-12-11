//! The forming candle of a chart's market, from BCS's `market-data/ws` socket (`dataType` 1,
//! `timeFrame`). A message carries the whole bar — open, high, low, close and the running volume —
//! and not the last trade alone, so it replaces the candle the chart holds
//! ([`CandleStream::partial`] is false).
//!
//! `dateTime` is documented neither as the bar's open nor as the moment the bar was updated, and
//! BCS sends an update of the forming bar as it changes. The bar is therefore floored to its own
//! length ([`bucket_start_ms`]): both readings land in the same bar, and the bar of a repeat is
//! the bar of the first message, so an update never opens a second candle.
//!
//! The socket takes at most 100 instruments and a message of at most 8 KB, so a chart's markets are
//! split over several connections ([`Bcs::class_code`] names each by its `(ticker, classCode)`
//! pair). The token rides in the handshake ([`wire::session`]), and the transport resends every
//! `subscribe` after a reconnect.

use super::Bcs;
use super::wire;
use crate::venue::socket::Session;
use crate::venue::streams::{CandleSockets, CandleStream};
use degenview_market_core::calendar::parse_iso8601;
use degenview_market_core::market::bucket::{bucket_start_ms, next_bucket_start_ms};
use degenview_market_core::{DataSource, Kline, Listing, TimeUnit, Timeframe, VenueSymbol};
use serde_json::{Value, json};

const LISTINGS: [Listing; 1] = [Listing::spot(DataSource::Bcs)];

/// BCS's market data socket takes at most 100 instruments a connection.
const INSTRUMENTS_PER_SOCKET: usize = 100;

/// …and a message of at most 8 KB, a limit an unusually long ticker can reach before 100 of them
/// do.
const MAX_SUBSCRIPTION_BYTES: usize = 8 * 1024;

impl CandleStream for Bcs {
    fn listings(&self) -> &'static [Listing] {
        &LISTINGS
    }

    fn partial(&self) -> bool {
        false
    }

    fn open(
        &self,
        listing: Listing,
        symbols: &[VenueSymbol],
        base: Timeframe,
    ) -> Option<CandleSockets> {
        if listing.source != DataSource::Bcs {
            return None;
        }
        // Every other length folds from one of these (`DataSource::natives`).
        let time_frame = time_frame(base)?;
        // Without a token the socket would be refused. No socket here leaves the chart to its REST
        // candles, which say the key is missing (`MissingKey`).
        let token = self.token().ok()?;
        let sessions: Vec<Session> = chunks(self, symbols, time_frame)
            .into_iter()
            .map(|chunk| wire::session(Some(&token), vec![subscription(self, chunk, time_frame)]))
            .collect();
        if sessions.is_empty() {
            return None;
        }
        Some(CandleSockets::text(sessions, move |text| {
            parse_candle(text, base)
        }))
    }
}

/// The `timeFrame` BCS names `base`: `M1`, `M5`, `M15`, `M30`, `H1`, `H4`, `D`, `W` and `MN`.
/// `None` for a length BCS has no candles of (`DataSource::natives`).
fn time_frame(base: Timeframe) -> Option<&'static str> {
    match (base.unit(), base.count()) {
        (TimeUnit::Minute, 1) => Some("M1"),
        (TimeUnit::Minute, 5) => Some("M5"),
        (TimeUnit::Minute, 15) => Some("M15"),
        (TimeUnit::Minute, 30) => Some("M30"),
        (TimeUnit::Hour, 1) => Some("H1"),
        (TimeUnit::Hour, 4) => Some("H4"),
        (TimeUnit::Day, 1) => Some("D"),
        (TimeUnit::Week, 1) => Some("W"),
        (TimeUnit::Month, 1) => Some("MN"),
        _ => None,
    }
}

/// The one subscription of a connection: `symbols` of `time_frame`, each named by the pair BCS
/// tells markets apart by.
fn subscription(venue: &Bcs, symbols: &[VenueSymbol], time_frame: &str) -> String {
    let instruments: Vec<Value> = symbols
        .iter()
        .map(|symbol| {
            json!({
                "ticker": symbol.as_str(),
                "classCode": venue.class_code(symbol.as_str()),
            })
        })
        .collect();
    json!({
        "subscribeType": 0,
        "dataType": 1,
        "timeFrame": time_frame,
        "instruments": instruments,
    })
    .to_string()
}

/// `symbols` in the groups of one connection each: at most 100 instruments and a message under
/// BCS's 8 KB limit. A group of long tickers is halved until its message fits, so the chart keeps
/// its candle at the price of another connection rather than a refused one.
fn chunks<'a>(venue: &Bcs, symbols: &'a [VenueSymbol], time_frame: &str) -> Vec<&'a [VenueSymbol]> {
    let mut chunks = Vec::new();
    let mut start = 0;
    while start < symbols.len() {
        let mut end = (start + INSTRUMENTS_PER_SOCKET).min(symbols.len());
        while end > start + 1
            && subscription(venue, &symbols[start..end], time_frame).len() > MAX_SUBSCRIPTION_BYTES
        {
            end = start + (end - start) / 2;
        }
        chunks.push(&symbols[start..end]);
        start = end;
    }
    chunks
}

/// `{"responseType":"CandleStick","ticker":"SBER","classCode":"TQBR","timeFrame":"M1","open":…,
/// "close":…,"high":…,"low":…,"volume":…,"dateTime":"…Z"}`: the bar the message updates. The
/// acknowledgement of a subscription (`CandleStickSuccess`), an error and every other topic carry
/// no candle.
fn parse_candle(text: &str, base: Timeframe) -> Option<(String, Kline)> {
    let value: Value = serde_json::from_str(text).ok()?;
    if value.get("responseType")?.as_str()? != "CandleStick" {
        return None;
    }
    let ticker = value.get("ticker")?.as_str()?.trim();
    if ticker.is_empty() {
        return None;
    }
    let at = value.get("dateTime")?.as_str().and_then(parse_iso8601)?;
    Some((
        ticker.to_owned(),
        Kline {
            open_time: bucket_start_ms(base, at),
            close_time: next_bucket_start_ms(base, at) - 1,
            open: number(&value, "open")?,
            high: number(&value, "high")?,
            low: number(&value, "low")?,
            close: number(&value, "close")?,
            volume: number(&value, "volume")?,
        },
    ))
}

/// A field a message may write as a JSON number or as text (`"244.20"`): the order book's volumes
/// are strings, and a number is read either way without a second parser.
fn number(value: &Value, key: &str) -> Option<f64> {
    match value.get(key)? {
        Value::Number(number) => number.as_f64(),
        Value::String(text) => text.trim().parse().ok(),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ports::fakes::Rig;
    use crate::venue::socket::Frame;

    /// A minute bar of SBER, as the socket sends it while the bar forms.
    const MINUTE: &str = r#"{"responseType":"CandleStick","ticker":"SBER","classCode":"TQBR",
        "timeFrame":"M1","open":244.20,"close":244.50,"high":244.70,"low":243.90,"volume":3200,
        "dateTime":"2024-11-10T10:30:00.000Z"}"#;

    fn venue() -> Bcs {
        let rig = Rig::new();
        rig.credentials.save_bcs("t0k3n");
        Bcs::new(&rig.context())
    }

    fn symbols(count: usize) -> Vec<VenueSymbol> {
        (0..count)
            .map(|index| VenueSymbol::new(DataSource::Bcs, &format!("SEC{index}")))
            .collect()
    }

    fn sockets(symbols: &[VenueSymbol], base: Timeframe) -> CandleSockets {
        CandleStream::open(&venue(), LISTINGS[0], symbols, base).expect("a candle socket")
    }

    #[test]
    fn a_minute_bar_is_floored_to_its_minute_and_an_update_is_the_same_bar() {
        let sockets = sockets(&symbols(1), Timeframe::MINUTE_1);
        let [(ticker, first)] = &(sockets.parse)(Frame::Text(MINUTE))[..] else {
            panic!("one candle");
        };
        assert_eq!(ticker, "SBER");
        assert_eq!(
            (first.open_time, first.close_time),
            (1_731_234_600_000, 1_731_234_659_999)
        );
        assert_eq!(
            (first.open, first.high, first.low, first.close, first.volume),
            (244.20, 244.70, 243.90, 244.50, 3200.0)
        );

        // An update of the same bar names a moment inside it: the same open and close, a moved last.
        let later = MINUTE
            .replace("10:30:00.000Z", "10:30:37.250Z")
            .replace("244.50", "244.55");
        let [(_, update)] = &(sockets.parse)(Frame::Text(&later))[..] else {
            panic!("one candle");
        };
        assert_eq!(update.open_time, first.open_time);
        assert_eq!(update.close_time, first.close_time);
        assert_eq!(update.close, 244.55);
    }

    #[test]
    fn an_hour_bar_is_cut_on_the_hour() {
        let sockets = sockets(&symbols(1), Timeframe::HOUR_1);
        let [(_, kline)] = &(sockets.parse)(Frame::Text(MINUTE))[..] else {
            panic!("one candle");
        };
        assert_eq!(
            (kline.open_time, kline.close_time),
            (1_731_232_800_000, 1_731_236_399_999)
        );
    }

    #[test]
    fn a_clock_and_other_topics_are_not_candles() {
        let sockets = sockets(&symbols(1), Timeframe::MINUTE_1);
        for ignored in [
            r#"{"responseType":"CandleStickSuccess","ticker":"SBER","classCode":"TQBR"}"#,
            r#"{"responseType":"OrderBook","ticker":"SBER","errors":[{"message":"Input JSON structure does not match structure","code":"INCORRECT_JSON"}]}"#,
            r#"{"responseType":"Quotes","ticker":"SBER","last":244.5}"#,
            r#"{"responseType":"LastTrades","ticker":"SBER","price":244.5}"#,
            r#"{"responseType":"CandleStick","ticker":"SBER"}"#,
            "not json",
            "",
        ] {
            assert!(
                (sockets.parse)(Frame::Text(ignored)).is_empty(),
                "{ignored}"
            );
        }
    }

    #[test]
    fn a_subscription_names_the_markets_and_the_handshake_carries_the_token() {
        let sockets = sockets(&symbols(2), Timeframe::MINUTE_1);
        let [session] = &sockets.sessions[..] else {
            panic!("one connection");
        };
        assert_eq!(session.url, wire::MARKET_DATA_WS);
        assert_eq!(session.host, wire::MARKET_DATA_HOST);
        // The token is a secret: its value is never printed, only that it is the bearer header.
        let [(name, value)] = &session.headers[..] else {
            panic!("one header");
        };
        assert_eq!(name, "Authorization");
        assert!(value.starts_with("Bearer "));
        let message: Value = serde_json::from_str(&session.subscribe[0]).unwrap();
        assert_eq!(
            message,
            json!({
                "subscribeType": 0,
                "dataType": 1,
                "timeFrame": "M1",
                "instruments": [
                    {"ticker": "SEC0", "classCode": "TQBR"},
                    {"ticker": "SEC1", "classCode": "TQBR"},
                ],
            })
        );
    }

    #[test]
    fn a_chart_of_more_than_a_hundred_markets_opens_a_connection_each_hundred() {
        let sockets = sockets(&symbols(260), Timeframe::HOUR_1);
        let sizes: Vec<usize> = sockets
            .sessions
            .iter()
            .map(|session| {
                let message: Value = serde_json::from_str(&session.subscribe[0]).unwrap();
                assert_eq!(message["timeFrame"], "H1");
                assert!(session.subscribe[0].len() <= MAX_SUBSCRIPTION_BYTES);
                message["instruments"].as_array().unwrap().len()
            })
            .collect();
        assert_eq!(sizes, [100, 100, 60]);
    }

    #[test]
    fn long_tickers_are_split_before_the_message_outgrows_the_limit() {
        let long = "A".repeat(59) + "1";
        let symbols: Vec<VenueSymbol> = (0..100)
            .map(|index| VenueSymbol::new(DataSource::Bcs, &format!("{index}{long}")))
            .collect();
        let sockets = sockets(&symbols, Timeframe::MINUTE_1);
        assert!(sockets.sessions.len() > 1);
        for session in &sockets.sessions {
            assert!(session.subscribe[0].len() <= MAX_SUBSCRIPTION_BYTES);
        }
        // Every market is still subscribed once, across the connections.
        let subscribed: usize = sockets
            .sessions
            .iter()
            .map(|session| {
                let message: Value = serde_json::from_str(&session.subscribe[0]).unwrap();
                message["instruments"].as_array().unwrap().len()
            })
            .sum();
        assert_eq!(subscribed, 100);
    }

    #[test]
    fn without_a_token_a_length_bcs_lacks_or_another_venue_no_socket_opens() {
        let rig = Rig::new();
        let untokened = Bcs::new(&rig.context());
        assert!(
            CandleStream::open(&untokened, LISTINGS[0], &symbols(1), Timeframe::MINUTE_1).is_none(),
            "no token, no socket"
        );

        let venue = venue();
        // Two hours are not a BCS length: they fold from the hour.
        let two_hours = Timeframe::parse("2h").unwrap();
        assert!(
            CandleStream::open(&venue, LISTINGS[0], &symbols(1), two_hours).is_none(),
            "BCS has no two-hour candles"
        );
        assert!(
            CandleStream::open(
                &venue,
                Listing::spot(DataSource::Moex),
                &symbols(1),
                Timeframe::MINUTE_1
            )
            .is_none(),
            "not BCS's listing"
        );
    }
}
