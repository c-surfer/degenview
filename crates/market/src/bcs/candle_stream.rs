//! The forming candle of a chart's market, from BCS's `market-data/ws` socket (`dataType` 1,
//! `timeFrame`). A message carries the whole bar — open, high, low, close and the running volume —
//! and not the last trade alone, so it replaces the candle the chart holds
//! ([`CandleStream::partial`] is false).
//!
//! `dateTime` is documented neither as the bar's open nor as the moment the bar was updated, and
//! BCS sends an update of the forming bar as it changes. The bar is therefore floored to its own
//! length ([`bar_open`]): both readings land in the same bar, and the bar of a repeat is the bar of
//! the first message, so an update never opens a second candle. A day, a week and a month are
//! stamped at 00:00 Moscow, as the REST candles are ([`super::klines`]), so a live bar meets the
//! series it extends instead of opening a second one before it.
//!
//! The socket takes at most 100 instruments and a message of at most 8 KB, so a chart's markets are
//! split over several connections ([`Bcs::class_code`] names each by its `(ticker, classCode)`
//! pair). The token rides in the handshake ([`wire::session`]), and the transport resends every
//! `subscribe` after a reconnect.
//!
//! The token is taken once, when the feed opens: a rotation after the 24 hours of an access token
//! reach the REST calls but not an open socket, which keeps the handshake it was opened with until
//! it drops and reconnects. Reopening a feed on a token change is a later iteration.

use super::Bcs;
use super::wire;
use crate::venue::socket::Session;
use crate::venue::streams::{CandleSockets, CandleStream};
use crate::venue::ticker::number;
use degenview_market_core::calendar::parse_iso8601;
use degenview_market_core::market::bucket::{bucket_start_ms, next_bucket_start_ms};
use degenview_market_core::{DataSource, Kline, Listing, TimeUnit, Timeframe, VenueSymbol};
use serde_json::{Value, json};

const LISTINGS: [Listing; 1] = [Listing::spot(DataSource::Bcs)];

/// Moscow is UTC+3 all year, no daylight saving since 2014: a day, a week and a month open at
/// 00:00 MSK, which is 21:00 UTC the evening before ([`super::klines::stamp`]).
const MSK_OFFSET_MS: i64 = 3 * 3_600_000;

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
        let time_frame = wire::time_frame(base)?;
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
    let open_time = bar_open(base, at);
    // A four-hour bar opens off the UTC grid, so its next UTC bucket is not its close; the other
    // lengths sit on the grid (a day and longer are calendar buckets).
    let close_time = if base == Timeframe::HOUR_4 {
        open_time + base.nominal_ms() - 1
    } else {
        next_bucket_start_ms(base, open_time) - 1
    };
    Some((
        ticker.to_owned(),
        Kline {
            open_time,
            close_time,
            open: number(value.get("open"))?,
            high: number(value.get("high"))?,
            low: number(value.get("low"))?,
            close: number(value.get("close"))?,
            // A bar BCS knows without a volume is a bar without trades, as in its REST answer.
            volume: number(value.get("volume")).unwrap_or(0.0),
        },
    ))
}

/// Where the bar a message names opens on this app's grid. A day, a week and a month are stamped at
/// 00:00 Moscow and open at 00:00 UTC of that MSK calendar date ([`super::klines`]); so does a
/// four-hour bar, which BCS opens every four hours from Moscow midnight (01:00, 05:00, 09:00 UTC).
/// The other intraday bars close on the UTC clock and are floored to their own length, so a repeat
/// and an update are one bar.
fn bar_open(base: Timeframe, instant: i64) -> i64 {
    match base.unit() {
        TimeUnit::Day | TimeUnit::Week | TimeUnit::Month => {
            bucket_start_ms(base, instant + MSK_OFFSET_MS)
        }
        TimeUnit::Hour if base == Timeframe::HOUR_4 => {
            bucket_start_ms(base, instant + MSK_OFFSET_MS) - MSK_OFFSET_MS
        }
        _ => bucket_start_ms(base, instant),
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

    /// A day bar as BCS stamps it: 21:00 UTC the evening before, which is 00:00 Moscow.
    const DAILY: &str = r#"{"responseType":"CandleStick","ticker":"SBER","classCode":"TQBR",
        "timeFrame":"D","open":244.20,"close":244.50,"high":244.70,"low":243.90,"volume":3200,
        "dateTime":"2026-12-10T21:00:00.000Z"}"#;

    #[test]
    fn a_day_week_and_month_bar_opens_at_midnight_moscow_as_the_rest_candles_do() {
        // 2026-12-10T21:00Z is Friday 00:00 MSK, in the week of Monday 7 December and the month
        // of December.
        for (base, open, close) in [
            (
                Timeframe::DAY_1,
                "2026-12-11T00:00:00Z",
                "2026-12-11T23:59:59.999Z",
            ),
            (
                Timeframe::WEEK_1,
                "2026-12-07T00:00:00Z",
                "2026-12-13T23:59:59.999Z",
            ),
            (
                Timeframe::MONTH_1,
                "2026-12-01T00:00:00Z",
                "2026-12-31T23:59:59.999Z",
            ),
        ] {
            let sockets = sockets(&symbols(1), base);
            let [(_, kline)] = &(sockets.parse)(Frame::Text(DAILY))[..] else {
                panic!("one candle of {base}");
            };
            let at = |text: &str| parse_iso8601(text).unwrap();
            assert_eq!(kline.open_time, at(open), "{base}");
            assert_eq!(kline.close_time, at(close), "{base}");
        }
    }

    #[test]
    fn a_four_hour_bar_opens_from_moscow_midnight_not_the_utc_grid() {
        // 13:00Z is 16:00 MSK: BCS's four-hour bars start at 00:00 MSK and every four hours.
        let text = r#"{"responseType":"CandleStick","ticker":"SBER","classCode":"TQBR",
            "timeFrame":"H4","open":244.20,"close":244.50,"high":244.70,"low":243.90,
            "volume":3200,"dateTime":"2026-12-11T13:00:00.000Z"}"#;
        let sockets = sockets(&symbols(1), Timeframe::HOUR_4);
        let [(_, kline)] = &(sockets.parse)(Frame::Text(text))[..] else {
            panic!("one candle");
        };
        assert_eq!(
            kline.open_time,
            parse_iso8601("2026-12-11T13:00:00Z").unwrap()
        );
        assert_eq!(
            kline.close_time,
            parse_iso8601("2026-12-11T16:59:59.999Z").unwrap()
        );
    }

    #[test]
    fn a_bar_without_a_volume_is_a_bar_without_trades() {
        let sockets = sockets(&symbols(1), Timeframe::MINUTE_1);
        let text = MINUTE.replace(",\"volume\":3200", "");
        let [(_, kline)] = &(sockets.parse)(Frame::Text(&text))[..] else {
            panic!("one candle");
        };
        assert_eq!(kline.volume, 0.0);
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
