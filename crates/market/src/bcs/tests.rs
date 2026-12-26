//! What the BCS venue says and reads, on recorded answers: the token and the endpoints, the
//! candles of `/candles-chart`, the catalog's pages and the search over them, the quotes of a
//! round, and what each refusal means. No network, no disk.
//!
//! The fixtures follow the live answers measured with a read-only token on 2026-12-11: bars newest
//! first, 1,440 bars a request, Moscow stamps for days, weeks and months, `close` being the
//! previous session's close, and a 400 whose body names no `type`.

use super::Bcs;
use super::catalog::{FUTURES_CLASS, SHARES_CLASS};
use super::wire;
use crate::error::{ErrorKind, ProviderError};
use crate::ports::fakes::Rig;
use crate::ports::http::{Error as HttpError, Pace, Retry};
use crate::venue::Venue;
use crate::venue::candles::{Cancel, CandleRequest, CandleSource, Refresh};
use crate::venue::quotes::{QuoteRequest, QuoteSource};
use crate::venue::search::SymbolSearch;
use degenview_market_core::calendar::{iso8601, parse_iso8601};
use degenview_market_core::exchange::Market;
use degenview_market_core::market::quote::VolumeKind;
use degenview_market_core::{DataSource, Timeframe, VenueSymbol};
use serde_json::{Value, json};
use std::sync::atomic::{AtomicBool, Ordering};

const TOKEN: &str = "t0k3n";

fn venue(rig: &Rig) -> Bcs {
    rig.credentials.save_bcs(TOKEN);
    Bcs::new(&rig.context())
}

fn symbol(ticker: &str) -> VenueSymbol {
    VenueSymbol::new(DataSource::Bcs, ticker)
}

/// `count` bars of `base`, the newest opening at `newest_ms`, as `/candles-chart` answers them:
/// newest first.
fn bars_json(base: Timeframe, count: usize, newest_ms: i64) -> String {
    let frame = base.nominal_ms();
    let bars: Vec<Value> = (0..count)
        .map(|index| {
            let open_time = newest_ms - index as i64 * frame;
            json!({
                "time": iso8601(open_time),
                "open": 100.0,
                "close": 101.0,
                "high": 102.0,
                "low": 99.0,
                "volume": 10,
            })
        })
        .collect();
    json!({
        "ticker": "SBER",
        "classCode": "TQBR",
        "timeFrame": wire::time_frame(base),
        "bars": bars,
    })
    .to_string()
}

/// The answer `count` times, for a fetch that asks more than one page of the same fake.
fn answer_times(rig: &Rig, fragment: &str, body: &str, count: usize) {
    for _ in 0..count {
        rig.http.on(fragment, body);
    }
}

#[test]
fn without_a_saved_token_bcs_says_a_key_is_missing_asks_nothing_and_opens_no_socket() {
    let rig = Rig::new();
    let venue = Bcs::new(&rig.context());
    let error = venue.test_connection().unwrap_err();
    assert_eq!(error.kind, ErrorKind::MissingKey);
    assert_eq!(error.missing_key(), Some(DataSource::Bcs));
    // A blank token is no token, and neither is a socket.
    rig.credentials.save_bcs("   ");
    let venue = Bcs::new(&rig.context());
    assert_eq!(
        venue.test_connection().unwrap_err().kind,
        ErrorKind::MissingKey
    );
    assert!(venue.candle_stream().is_none(), "no token, no socket");
    assert!(venue.quote_stream().is_none(), "no token, no socket");
    assert!(rig.http.urls().is_empty(), "a key check asks nothing");
    // With one saved, both streams are offered.
    rig.credentials.save_bcs(TOKEN);
    let venue = Bcs::new(&rig.context());
    assert!(venue.candle_stream().is_some());
    assert!(venue.quote_stream().is_some());
}

#[test]
fn a_token_bcs_refuses_or_cannot_reach_is_not_a_missing_one() {
    for kind in [
        ErrorKind::Unauthorized,
        ErrorKind::RateLimited,
        ErrorKind::Transport(HttpError::Status(503)),
    ] {
        let rig = Rig::new();
        rig.credentials.save_bcs(TOKEN);
        rig.credentials.save_bcs_error(kind.clone());
        let venue = Bcs::new(&rig.context());
        let error = venue.test_connection().unwrap_err();
        assert_eq!(error.kind, kind, "the exchange's own reason is kept");
        assert_eq!(
            error.missing_key(),
            None,
            "the token is there; BCS refused it"
        );
        assert!(rig.http.urls().is_empty(), "nothing was asked");
        // A chart says the same, rather than asking the person for a token they saved.
        let error = venue
            .candles()
            .fetch(&CandleRequest::latest(
                &symbol("SBER"),
                Timeframe::HOUR_1,
                10,
            ))
            .unwrap_err();
        assert_eq!(error.kind, kind);
        assert!(rig.http.urls().is_empty());
    }
    // A blank token is still a missing one, error or no error.
    let rig = Rig::new();
    rig.credentials.save_bcs("   ");
    assert_eq!(
        Bcs::new(&rig.context()).test_connection().unwrap_err().kind,
        ErrorKind::MissingKey
    );
}

#[test]
fn a_saved_token_is_trimmed_and_the_probe_asks_one_instrument() {
    let rig = Rig::new();
    rig.credentials.save_bcs("  t0k3n ");
    let venue = Bcs::new(&rig.context());
    assert_eq!(venue.token().unwrap(), TOKEN);
    assert_eq!(Bcs::authorization(TOKEN), "Bearer t0k3n");
    assert_eq!(
        wire::MARKET_DATA,
        "https://be.broker.ru/trade-api-market-data-connector"
    );
    assert_eq!(
        wire::INFORMATION,
        "https://be.broker.ru/trade-api-information-service"
    );
    assert_eq!(
        wire::MARKET_DATA_WS,
        "wss://ws.broker.ru/trade-api-market-data-connector/api/v1/market-data/ws"
    );
    assert_eq!(wire::MARKET_DATA_HOST, "ws.broker.ru");
    // The connection check is one read-only catalog request, one instrument wide.
    rig.http
        .on("type=STOCK&size=1", r#"{"items":[{"ticker":"SBER"}]}"#);
    venue.test_connection().unwrap();
    let sent = rig.http.sent();
    assert_eq!(sent.len(), 1);
    assert!(
        sent[0]
            .url
            .contains("instruments/by-type?type=STOCK&size=1&page=0"),
        "{}",
        sent[0].url
    );
    assert_eq!(
        sent[0].headers,
        [("Authorization".to_owned(), "Bearer t0k3n".to_owned())]
    );
    assert_eq!(sent[0].retry, Retry::Never);
    assert_eq!(sent[0].pace, Some(Pace::Bcs));
}

#[test]
fn a_refused_token_is_unauthorized_and_one_request_is_never_asked_again() {
    let rig = Rig::new();
    rig.http.on_raw("instruments/by-type", 401, "{}", &[]);
    let error = venue(&rig).test_connection().unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unauthorized);
    rig.http.on_raw("instruments/by-type", 403, "{}", &[]);
    assert_eq!(
        venue(&rig).test_connection().unwrap_err().kind,
        ErrorKind::Unauthorized
    );
    assert_eq!(rig.http.sent().len(), 2, "one request a check");
    assert!(
        rig.http
            .sent()
            .iter()
            .all(|sent| sent.retry == Retry::Never)
    );
}

#[test]
fn a_request_carries_the_token_in_its_header_not_its_query() {
    let rig = Rig::new();
    rig.http.on("candles-chart", "{}");
    let api = wire::Api::new(rig.http.clone());
    let url = format!(
        "{}/api/v1/candles-chart?ticker=SBER&classCode=TQBR",
        wire::MARKET_DATA
    );
    api.get(TOKEN, &url).unwrap();
    let sent = rig.http.sent();
    assert_eq!(
        sent[0].headers,
        [("Authorization".to_owned(), "Bearer t0k3n".to_owned())]
    );
    assert!(
        !sent[0].url.contains(TOKEN),
        "the token stays out of the URL"
    );
    assert_eq!(sent[0].retry, Retry::Never);
    assert_eq!(sent[0].pace, Some(Pace::Bcs));
}

#[test]
fn a_quote_post_carries_its_body_and_the_token_in_the_header() {
    let rig = Rig::new();
    rig.http.on("api/v1/quotes", r#"{"records":[]}"#);
    let api = wire::Api::new(rig.http.clone());
    let instruments = [("SBER".to_owned(), "TQBR".to_owned())];
    let answer = api.quotes(TOKEN, &instruments).expect("an empty answer");
    assert_eq!(answer, r#"{"records":[]}"#);
    let sent = rig.http.sent();
    let body: Value = serde_json::from_str(sent[0].body.as_deref().expect("a body")).unwrap();
    assert_eq!(
        body,
        json!({"instruments": [{"ticker": "SBER", "classCode": "TQBR"}]})
    );
    assert_eq!(
        sent[0].headers,
        [("Authorization".to_owned(), "Bearer t0k3n".to_owned())]
    );
    assert!(sent[0].url.ends_with("/api/v1/quotes"), "{}", sent[0].url);
}

#[test]
fn a_refusal_body_says_what_the_status_does_not() {
    let refusal = |status: u16, body: &str| {
        let rig = Rig::new();
        rig.http.on_raw("candles-chart", status, body, &[]);
        let error = wire::Api::new(rig.http.clone())
            .get(
                TOKEN,
                &format!("{}/api/v1/candles-chart", wire::MARKET_DATA),
            )
            .expect_err("a refusal");
        assert_eq!(rig.http.sent().len(), 1);
        error
    };
    // 401 and 429 are the status's own, whatever the body says.
    assert_eq!(
        refusal(401, r#"{"type":"UNAUTHORIZED"}"#).kind,
        ErrorKind::Unauthorized
    );
    assert_eq!(
        refusal(429, r#"{"type":"RESOURCE_EXHAUSTED"}"#).kind,
        ErrorKind::RateLimited
    );
    // A 400 that names a ticker BCS does not list is an unknown market, not a bad request.
    let error = refusal(
        400,
        r#"{"type":"NOT_FOUND","traceId":"x","displayOptions":{"text":"ticker not found"}}"#,
    );
    assert_eq!(error.kind, ErrorKind::UnknownSymbol);
    // A budget spent is a rate limit even when the status is not 429.
    let error = refusal(400, r#"{"type":"RESOURCE_EXHAUSTED"}"#);
    assert_eq!(error.kind, ErrorKind::RateLimited);
    assert!(error.is_rate_limited());
    // The bar limit's 400 names no `type` at all, only its words: still a refusal in them.
    let error = refusal(
        400,
        r#"{"displayOptions":{"text":"Вы запросили 1441 свечи при лимите 1440"}}"#,
    );
    assert_eq!(
        error.kind,
        ErrorKind::Refused(Some("Вы запросили 1441 свечи при лимите 1440".to_owned()))
    );
    let error = refusal(
        400,
        r#"{"type":"CANDLE_LIMIT_EXCEEDED","displayOptions":{"text":"too many bars asked"}}"#,
    );
    assert_eq!(
        error.kind,
        ErrorKind::Refused(Some("too many bars asked".to_owned()))
    );
    // The words may come as errors instead of displayOptions.
    let error = refusal(400, r#"{"type":"WEIRD","errors":[{"message":"nope"}]}"#);
    assert_eq!(error.kind, ErrorKind::Refused(Some("nope".to_owned())));
    // An endpoint that is down is a transport failure, whatever its body says.
    assert_eq!(
        refusal(503, r#"{"type":"UNAUTHORIZED"}"#).kind,
        ErrorKind::Transport(HttpError::Status(503))
    );
    // A 400 with neither code nor words says nothing of the market.
    assert_eq!(
        refusal(400, "{}").kind,
        ErrorKind::Transport(HttpError::Status(400))
    );
}

#[test]
fn a_forced_request_reads_past_the_candles_kept_on_disk() {
    let rig = Rig::new();
    let body = bars_json(Timeframe::MINUTE_1, 2, Rig::NOON);
    answer_times(&rig, "candles-chart", &body, 2);
    let venue = venue(&rig);
    let market = symbol("SBER");
    let ask = |refresh| {
        venue
            .fetch_candles(
                &CandleRequest::latest(&market, Timeframe::MINUTE_1, 2).refreshed(refresh),
            )
            .map(|candles| candles.len())
    };
    assert_eq!(ask(Refresh::Cached).unwrap(), 2);
    // The same series inside the twenty seconds: the disk answers, and nothing goes out.
    assert_eq!(ask(Refresh::Cached).unwrap(), 2);
    assert_eq!(rig.http.urls().len(), 1, "the second read is the disk's");
    // A bar just closed: the chart asks for its final figures, and the disk keeps out of it.
    assert_eq!(ask(Refresh::Forced).unwrap(), 2);
    assert_eq!(
        rig.http.urls().len(),
        2,
        "a forced request always reaches the venue"
    );
}

#[test]
fn a_candle_is_read_at_its_opening_and_closes_a_millisecond_before_the_next_bucket() {
    let rig = Rig::new();
    // Newest first, as a live answer is (07:53 down to 05:53), and one volume as a string.
    let body = r#"{
        "ticker": "SBER",
        "classCode": "TQBR",
        "timeFrame": "M5",
        "bars": [
            {"time": "2026-11-16T12:00:00.000Z", "open": 244.20, "close": 244.50, "high": 244.70, "low": 243.90, "volume": 3200},
            {"time": "2026-11-16T11:55:00.000Z", "open": 244.00, "close": 244.20, "high": 244.30, "low": 243.80, "volume": "1500"}
        ]
    }"#;
    rig.http.on("candles-chart", body);
    let venue = venue(&rig);
    let candles = venue
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MINUTE_5,
            2,
        ))
        .expect("two bars");
    assert_eq!(candles.len(), 2);
    let first = &candles[0];
    let opening = parse_iso8601("2026-11-16T11:55:00Z").unwrap();
    assert_eq!(
        first.open_time, opening,
        "oldest first, whatever the answer"
    );
    assert_eq!(first.close_time, opening + 5 * 60_000 - 1);
    assert_eq!(
        (first.open, first.high, first.low, first.close, first.volume),
        (244.00, 244.30, 243.80, 244.20, 1500.0)
    );
    assert_eq!(candles[1].open_time, opening + 5 * 60_000);
    assert_eq!(candles[1].volume, 3200.0);
    let sent = rig.http.sent();
    assert_eq!(sent.len(), 1);
    let url = &sent[0].url;
    for part in [
        "classCode=TQBR",
        "ticker=SBER",
        "timeFrame=M5",
        // The window is two slots of five minutes, up to the end of the bar forming now.
        "startDate=2026-11-16T11%3A55%3A00.000Z",
        "endDate=2026-11-16T12%3A05%3A00.000Z",
    ] {
        assert!(url.contains(part), "{part} in {url}");
    }
}

#[test]
fn a_day_a_week_and_a_month_open_at_utc_midnight_of_their_moscow_date() {
    let rig = Rig::new();
    // Live BCS stamps: a day at 21:00Z of the day before (00:00 MSK), a week on the Sunday and a
    // month on the last day of the month before.
    for (timeframe, stamp, open, close) in [
        (
            Timeframe::DAY_1,
            "2026-11-15T21:00:00.000Z",
            "2026-11-16T00:00:00Z",
            "2026-11-17T00:00:00Z",
        ),
        (
            Timeframe::WEEK_1,
            "2026-11-15T21:00:00.000Z",
            "2026-11-16T00:00:00Z",
            "2026-11-23T00:00:00Z",
        ),
        (
            Timeframe::MONTH_1,
            "2026-10-31T21:00:00.000Z",
            "2026-11-01T00:00:00Z",
            "2026-12-01T00:00:00Z",
        ),
    ] {
        rig.http.on(
            "candles-chart",
            &json!({
                "bars": [{
                    "time": stamp,
                    "open": 300.0,
                    "close": 301.0,
                    "high": 302.0,
                    "low": 299.0,
                    "volume": 1_000,
                }],
            })
            .to_string(),
        );
        let venue = venue(&rig);
        let candles = venue
            .fetch_candles(&CandleRequest::latest(&symbol("SBER"), timeframe, 1))
            .expect("one bar");
        assert_eq!(candles.len(), 1, "{timeframe}");
        let candle = &candles[0];
        assert_eq!(
            candle.open_time,
            parse_iso8601(open).unwrap(),
            "{timeframe}"
        );
        assert_eq!(
            candle.close_time,
            parse_iso8601(close).unwrap() - 1,
            "{timeframe}"
        );
    }
}

#[test]
fn a_sunday_finds_fridays_day_bar() {
    // Sunday 2026-12-13 12:00Z: the newest day bar is Friday the 11th's, and BCS stamps it on the
    // 10th at 21:00Z. The four-day floor reaches it and the window moves the three hours back, so
    // the server does not cut it on its own stamp.
    let rig = Rig::new();
    rig.clock
        .advance(std::time::Duration::from_secs(27 * 86_400));
    let body = json!({
        "bars": [{
            "time": "2026-12-10T21:00:00.000Z",
            "open": 300.0,
            "close": 301.0,
            "high": 302.0,
            "low": 299.0,
            "volume": 1_000,
        }],
    })
    .to_string();
    answer_times(&rig, "candles-chart", &body, 2);
    let venue = venue(&rig);
    let candles = venue
        .fetch_candles(&CandleRequest::latest(&symbol("SBER"), Timeframe::DAY_1, 1))
        .expect("Friday's bar");
    assert_eq!(candles.len(), 1);
    assert_eq!(
        candles[0].open_time,
        parse_iso8601("2026-12-11T00:00:00Z").unwrap()
    );
    assert_eq!(
        candles[0].close_time,
        parse_iso8601("2026-12-12T00:00:00Z").unwrap() - 1
    );
}

#[test]
fn a_day_range_is_asked_in_moscow_time_so_its_first_bar_is_not_lost() {
    let rig = Rig::new();
    // Monday the 16th of November, 00:00 MSK, written by BCS as the 15th at 21:00Z.
    rig.http.on(
        "candles-chart",
        &json!({
            "bars": [{
                "time": "2026-11-15T21:00:00.000Z",
                "open": 300.0,
                "close": 301.0,
                "high": 302.0,
                "low": 299.0,
                "volume": 1_000,
            }],
        })
        .to_string(),
    );
    let venue = venue(&rig);
    let candles = venue
        .fetch_candles(&CandleRequest::between(
            &symbol("SBER"),
            Timeframe::DAY_1,
            parse_iso8601("2026-11-16T00:00:00Z").unwrap(),
            parse_iso8601("2026-11-17T00:00:00Z").unwrap(),
            10,
        ))
        .expect("the day");
    assert_eq!(candles.len(), 1);
    assert_eq!(
        candles[0].open_time,
        parse_iso8601("2026-11-16T00:00:00Z").unwrap()
    );
    let url = &rig.http.sent()[0].url;
    assert!(
        url.contains("startDate=2026-11-15T20%3A59%3A59.000Z"),
        "{url}"
    );
    assert!(
        url.contains("endDate=2026-11-16T21%3A00%3A01.000Z"),
        "{url}"
    );
}

#[test]
fn a_month_of_thirty_one_days_keeps_its_bar() {
    // 2026-12-15 12:00Z: the December bar is stamped on the 30th of November at 21:00Z, and the
    // nominal month is 30 days while December is 31.
    let rig = Rig::new();
    rig.clock
        .advance(std::time::Duration::from_secs(29 * 86_400));
    rig.http.on(
        "candles-chart",
        &json!({
            "bars": [{
                "time": "2026-11-30T21:00:00.000Z",
                "open": 300.0,
                "close": 301.0,
                "high": 302.0,
                "low": 299.0,
                "volume": 1_000,
            }],
        })
        .to_string(),
    );
    let venue = venue(&rig);
    let candles = venue
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MONTH_1,
            1,
        ))
        .expect("December's bar");
    assert_eq!(candles.len(), 1);
    assert_eq!(
        candles[0].open_time,
        parse_iso8601("2026-12-01T00:00:00Z").unwrap()
    );
    assert_eq!(
        candles[0].close_time,
        parse_iso8601("2027-01-01T00:00:00Z").unwrap() - 1
    );
}

#[test]
fn a_cancelled_fetch_asks_no_window_and_stops_between_windows() {
    // Cancelled before start: no window is asked.
    let rig = Rig::new();
    let cancelled = AtomicBool::new(true);
    let check = || cancelled.load(Ordering::Acquire);
    let cancel = Cancel::new(&check);
    let sber = symbol("SBER");
    let request =
        CandleRequest::latest(&sber, Timeframe::MINUTE_1, 1_500).with_cancel(Some(cancel));
    let error = venue(&rig).fetch_candles(&request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert!(rig.http.sent().is_empty());

    // One window is answered; the next is not asked once the request is abandoned.
    let rig = Rig::new();
    let body = bars_json(Timeframe::MINUTE_1, 10, Rig::NOON);
    rig.http.on("candles-chart", &body);
    let http = rig.http.clone();
    let check = move || !http.urls().is_empty();
    let cancel = Cancel::new(&check);
    let request =
        CandleRequest::latest(&sber, Timeframe::MINUTE_1, 1_500).with_cancel(Some(cancel));
    let error = venue(&rig).fetch_candles(&request).unwrap_err();
    assert_eq!(error.kind, ErrorKind::Interrupted);
    assert_eq!(rig.http.sent().len(), 1);
}

#[test]
fn a_long_request_pages_a_request_at_a_time_and_glues_the_answers() {
    let rig = Rig::new();
    // A request holds 1,440 bars, as a live token enforces.
    assert_eq!(wire::BARS_PER_REQUEST, 1_440);
    let body = bars_json(Timeframe::MINUTE_1, 1_500, Rig::NOON);
    // Each page asks its own window of the same history: the same answer serves them all.
    answer_times(&rig, "candles-chart", &body, 2);
    let venue = venue(&rig);
    let candles = venue
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            1_500,
        ))
        .expect("1500 bars");
    assert_eq!(candles.len(), 1_500);
    assert_eq!(rig.http.sent().len(), 2);
    assert_eq!(
        candles.first().unwrap().open_time,
        Rig::NOON - 1_499 * 60_000
    );
    assert_eq!(candles.last().unwrap().open_time, Rig::NOON);
    assert!(
        candles
            .windows(2)
            .all(|pair| pair[0].open_time < pair[1].open_time),
        "one row per opening, oldest first"
    );
}

#[test]
fn the_history_is_capped_at_five_thousand_bars_and_a_request_reaches_a_thousand_four_hundred_forty()
{
    let rig = Rig::new();
    let body = bars_json(Timeframe::MINUTE_1, wire::MAX_BARS, Rig::NOON);
    answer_times(&rig, "candles-chart", &body, 4);
    let venue = venue(&rig);
    assert_eq!(venue.request_reach(), Some(wire::BARS_PER_REQUEST));
    // Six thousand asked for, five thousand served: 1,440 + 1,440 + 1,440 + 680.
    let candles = venue
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            6_000,
        ))
        .expect("five thousand bars");
    assert_eq!(candles.len(), wire::MAX_BARS);
    assert_eq!(rig.http.sent().len(), 4);
    assert_eq!(candles.last().unwrap().open_time, Rig::NOON);
}

#[test]
fn a_folded_chart_is_capped_by_base_bars_before_it_is_folded() {
    let rig = Rig::new();
    let body = bars_json(Timeframe::MINUTE_1, wire::MAX_BARS, Rig::NOON);
    answer_times(&rig, "candles-chart", &body, 4);
    let venue = venue(&rig);
    // Five thousand minute bars are 1,667 three-minute candles, not five thousand: the cap counts
    // base bars, the fragment the request's start cuts goes, and the forming bucket stays.
    let candles = venue
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::parse("3m").unwrap(),
            5_000,
        ))
        .expect("the minute bars it reaches");
    assert_eq!(candles.len(), 1_667);
    assert_eq!(rig.http.sent().len(), 4);
}

#[test]
fn a_length_bcs_has_no_bar_of_folds_from_the_finer_one_it_does() {
    let rig = Rig::new();
    // Nine one-minute bars make two whole three-minute candles once the fragment is dropped.
    let body = bars_json(Timeframe::MINUTE_1, 9, Rig::NOON);
    rig.http.on("candles-chart", &body);
    let venue = venue(&rig);
    let candles = venue
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::parse("3m").unwrap(),
            2,
        ))
        .expect("two bars of three minutes");
    assert_eq!(candles.len(), 2);
    assert_eq!(rig.http.sent().len(), 1);
    assert!(
        rig.http.sent()[0].url.contains("timeFrame=M1"),
        "a 3m chart asks BCS for its minute bars"
    );
    let frame = 3 * 60_000;
    assert_eq!(candles[0].open_time, Rig::NOON - 3 * 60_000);
    assert_eq!(candles[1].open_time, Rig::NOON);
    assert_eq!(candles[0].close_time, candles[0].open_time + frame - 1);
    // The 11:57 bucket holds the minute bars of 11:57, 11:58 and 11:59.
    assert_eq!(candles[0].volume, 30.0);
}

#[test]
fn a_latest_series_is_kept_for_twenty_seconds_and_a_range_is_not_kept_at_all() {
    let rig = Rig::new();
    let body = bars_json(Timeframe::MINUTE_1, 10, Rig::NOON);
    // Two for the newest series (the kept one and the one asked again after twenty seconds) and
    // one for each of the two range pages that are asked again.
    answer_times(&rig, "candles-chart", &body, 4);
    let venue = venue(&rig);
    let sber = symbol("SBER");
    let latest = CandleRequest::latest(&sber, Timeframe::MINUTE_1, 10);
    venue.fetch_candles(&latest).expect("bars");
    venue.fetch_candles(&latest).expect("the kept bars");
    assert_eq!(rig.http.sent().len(), 1, "a second look costs no request");
    // Twenty seconds later the series is asked again.
    rig.clock.advance(std::time::Duration::from_secs(21));
    venue.fetch_candles(&latest).expect("bars");
    assert_eq!(rig.http.sent().len(), 2);
    // A range is never kept: the same page is asked every time.
    let between = CandleRequest::between(
        &sber,
        Timeframe::MINUTE_1,
        Rig::NOON - 10 * 60_000,
        Rig::NOON,
        10,
    );
    venue.fetch_candles(&between).expect("a page");
    venue.fetch_candles(&between).expect("the same page");
    assert_eq!(rig.http.sent().len(), 4);
}

#[test]
fn a_market_with_no_bar_is_no_data_and_a_range_that_holds_none_is_an_empty_page() {
    let rig = Rig::new();
    // The walk looks back over four days for the bars, one window at a time, and a range stops
    // where it was asked to.
    answer_times(&rig, "candles-chart", r#"{"bars":[]}"#, 12);
    let venue = venue(&rig);
    let error = venue
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            2,
        ))
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::NoData);
    // A page of history is a page of history: nothing there is not an error.
    let page = venue
        .fetch_candles(&CandleRequest::between(
            &symbol("SBER"),
            Timeframe::MINUTE_1,
            Rig::NOON - 3_600_000,
            Rig::NOON,
            10,
        ))
        .expect("a page");
    assert!(page.is_empty());
}

#[test]
fn a_timeframe_bcs_does_not_serve_is_refused_before_a_token_is_read() {
    let rig = Rig::new();
    let error = Bcs::new(&rig.context())
        .fetch_candles(&CandleRequest::latest(
            &symbol("SBER"),
            Timeframe::SECOND_1,
            10,
        ))
        .unwrap_err();
    assert_eq!(
        error,
        ProviderError::unsupported(DataSource::Bcs, Timeframe::SECOND_1)
    );
    assert!(rig.http.urls().is_empty());
}

#[test]
fn the_nine_frames_of_bcs_and_nothing_else() {
    let natives = [
        ("1m", "M1"),
        ("5m", "M5"),
        ("15m", "M15"),
        ("30m", "M30"),
        ("1h", "H1"),
        ("4h", "H4"),
        ("1D", "D"),
        ("1W", "W"),
        ("1M", "MN"),
    ];
    for (text, token) in natives {
        let timeframe = Timeframe::parse(text).unwrap();
        assert_eq!(wire::time_frame(timeframe), Some(token), "{text}");
    }
    for text in [
        "1s", "30s", "2m", "3m", "10m", "2h", "8h", "12h", "2D", "3M", "1Y",
    ] {
        let timeframe = Timeframe::parse(text).unwrap();
        assert_eq!(wire::time_frame(timeframe), None, "{text}");
    }
}

#[test]
fn a_round_prices_what_bcs_answers_and_rejects_the_rest() {
    let rig = Rig::new();
    // Live SBER: last 277.49, close (the previous session's) 279.99, change −2.50.
    rig.http.on(
        "api/v1/quotes",
        r#"{"records": [
            {"ticker": "SBER", "classCode": "TQBR", "dateTime": "2026-11-16T11:59:58.250Z",
             "securityTradingStatus": 17, "currency": "RUB",
             "bid": 277.40, "offer": 277.46, "open": 279.20, "close": 279.99,
             "high": 280.10, "low": 276.90, "last": 277.49, "change": -2.50, "changeRate": -0.89},
            {"ticker": "SiZ6", "classCode": "SPBFUT", "dateTime": "2026-11-16T11:59:59Z",
             "securityTradingStatus": 18, "bid": 65000, "offer": 65010}
        ]}"#,
    );
    let venue = venue(&rig);
    let requests = [
        QuoteRequest::plain(DataSource::Bcs, "SBER"),
        QuoteRequest::plain(DataSource::Bcs, "SiZ6"),
        QuoteRequest::plain(DataSource::Bcs, "GAZP"),
    ];
    let fetched = venue
        .fetch_quotes(Market::Spot, &requests)
        .expect("a round");
    let sent = rig.http.sent();
    assert_eq!(sent.len(), 1);
    let body: Value = serde_json::from_str(sent[0].body.as_deref().expect("a body")).unwrap();
    assert_eq!(
        body,
        json!({"instruments": [
            {"ticker": "SBER", "classCode": "TQBR"},
            {"ticker": "SiZ6", "classCode": "SPBFUT"},
            {"ticker": "GAZP", "classCode": "TQBR"},
        ]}),
        "the class is the catalog's or the ticker's shape"
    );
    let outcome = fetched.outcome;
    assert!(outcome.complete);
    assert_eq!(
        outcome.rejected.iter().cloned().collect::<Vec<_>>(),
        ["GAZP"],
        "a ticker with no record is a market BCS does not list"
    );
    assert!(outcome.failed.is_empty());

    let sber = &outcome.quotes["SBER"];
    assert_eq!(sber.price, 277.49);
    // `close` is the previous session's close, which is what the change is from.
    assert_eq!(sber.previous_day_price, Some(279.99));
    assert_eq!(
        sber.timestamp_ms,
        Some(parse_iso8601("2026-11-16T11:59:58.250Z").unwrap())
    );
    assert_eq!(sber.volume_24h, None, "/quotes carries no volume");
    assert_eq!(sber.volume_kind, Some(VolumeKind::Shares));
    assert!(!sber.market_closed);
    assert!(!sber.trade_time_unknown);

    // No last trade and no close: the mid of the book, and a shut market.
    let future = &outcome.quotes["SiZ6"];
    assert_eq!(future.price, 65_005.0);
    assert_eq!(future.previous_day_price, None);
    assert_eq!(future.volume_kind, Some(VolumeKind::Contracts));
    assert!(future.market_closed);
}

#[test]
fn a_zero_is_no_figure_in_a_quote() {
    let rig = Rig::new();
    // Before the first trade BCS writes a zero rather than leaving the field out.
    rig.http.on(
        "api/v1/quotes",
        r#"{"records": [
            {"ticker": "SBER", "classCode": "TQBR", "dateTime": "2026-11-16T11:59:00Z",
             "securityTradingStatus": 18, "last": 0.0, "bid": 0, "offer": 0.0,
             "close": 243.9, "change": 0.0}
        ]}"#,
    );
    let venue = venue(&rig);
    let outcome = venue
        .fetch_quotes(
            Market::Spot,
            &[QuoteRequest::plain(DataSource::Bcs, "SBER")],
        )
        .expect("a round")
        .outcome;
    let sber = &outcome.quotes["SBER"];
    assert_eq!(
        sber.price, 243.9,
        "a zero last is no trade and a zero book is no book"
    );
    assert_eq!(sber.previous_day_price, Some(243.9));
    assert!(sber.market_closed);
}

#[test]
fn a_watchlist_over_a_hundred_is_asked_in_chunks_and_a_failed_chunk_costs_only_itself() {
    let rig = Rig::new();
    let records: Vec<Value> = (0..101)
        .map(|index| {
            json!({
                "ticker": format!("T{index:03}"),
                "classCode": "TQBR",
                "dateTime": "2026-11-16T11:59:00Z",
                "securityTradingStatus": 17,
                "last": 100.0 + index as f64,
            })
        })
        .collect();
    let body = json!({ "records": records }).to_string();
    rig.http.on("api/v1/quotes", &body);
    rig.http.on_raw("api/v1/quotes", 500, "{}", &[]);
    let venue = venue(&rig);
    let requests: Vec<QuoteRequest> = (0..101)
        .map(|index| QuoteRequest::plain(DataSource::Bcs, &format!("T{index:03}")))
        .collect();
    let fetched = venue
        .fetch_quotes(Market::Spot, &requests)
        .expect("a round");
    let outcome = fetched.outcome;
    // The first chunk is priced, the second failed as a whole: the round is not complete and a
    // price that did arrive is kept.
    assert!(!outcome.complete);
    assert_eq!(outcome.quotes.len(), 100);
    assert_eq!(outcome.failed.len(), 1);
    assert_eq!(outcome.failed[0].0, ["T100"]);
    assert!(outcome.rejected.is_empty());
    let sent = rig.http.sent();
    assert_eq!(sent.len(), 2);
    let first: Value = serde_json::from_str(sent[0].body.as_deref().expect("a body")).unwrap();
    let second: Value = serde_json::from_str(sent[1].body.as_deref().expect("a body")).unwrap();
    assert_eq!(first["instruments"].as_array().unwrap().len(), 100);
    assert_eq!(second["instruments"].as_array().unwrap().len(), 1);
}

/// One card of the catalog.
fn card(ticker: &str, short: &str, extra: Value) -> Value {
    let mut card = json!({
        "ticker": ticker,
        "type": "STOCK",
        "shortName": short,
        "boards": [{"classCode": "TQBR", "exchange": "MOEX"}],
    });
    for (name, value) in extra.as_object().into_iter().flatten() {
        card[name] = value.clone();
    }
    card
}

/// A page of cards, padded out with filler tickers to `size`.
fn page(mut cards: Vec<Value>, size: usize) -> String {
    while cards.len() < size {
        let index = cards.len();
        cards.push(card(
            &format!("T{index:03}"),
            &format!("Бумага {index}"),
            json!({}),
        ));
    }
    json!({ "items": cards }).to_string()
}

#[test]
fn the_catalog_keeps_moex_boards_one_card_a_ticker_and_the_search_finds_tickers_and_names() {
    let rig = Rig::new();
    // A share whose board list puts a board of another market first: TQBR is kept for it.
    let sber = card(
        "SBER",
        "Сбербанк",
        json!({
            "displayName": "Сбербанк России",
            "boards": [
                {"classCode": "SPEQ", "exchange": "SPB"},
                {"classCode": "TQBR", "exchange": "MOEX"},
            ],
        }),
    );
    // A foreign stock: its board is another exchange's, and BCS serves no data of it.
    let foreign = card(
        "FGN",
        "Foreign plc",
        json!({"boards": [{"classCode": "XNAS", "exchange": "NASDAQ"}]}),
    );
    let mut stocks = vec![sber, foreign];
    rig.http
        .on("type=STOCK&size=100&page=0", &page(stocks.clone(), 100));
    stocks.clear();
    // A short second page: ABRD trades only on SMAL (and an OTC MOEX copy is another market),
    // and TQLB's better board arrives after its first.
    rig.http.on(
        "type=STOCK&size=100&page=1",
        &page(
            vec![
                card(
                    "ABRD",
                    "Абрау-Дюрсо",
                    json!({
                        "boards": [
                            {"classCode": "TQBR", "exchange": "OTC MOEX"},
                            {"classCode": "SMAL", "exchange": "MOEX"},
                        ],
                    }),
                ),
                card(
                    "TQLB",
                    "ТКС",
                    json!({"boards": [{"classCode": "SMAL", "exchange": "MOEX"}]}),
                ),
                card(
                    "TQLB",
                    "ТКС",
                    json!({"boards": [{"classCode": "TQBR", "exchange": "MOEX"}]}),
                ),
            ],
            3,
        ),
    );
    rig.http.on(
        "type=ETF&size=100&page=0",
        &page(
            vec![card(
                "AKMM",
                "АКММ",
                json!({
                    "type": "ETF",
                    "displayName": "БПИФ Альфа Денежный рынок",
                    "boards": [{"classCode": "TQBR", "exchange": "MOEX"}],
                }),
            )],
            1,
        ),
    );
    rig.http.on(
        "type=MUTUAL_FUNDS&size=100&page=0",
        &page(
            vec![card(
                "SBMX",
                "Сбер Фонд",
                json!({"type": "MUTUAL_FUNDS", "displayName": "БПИФ Сбер Медицина"}),
            )],
            1,
        ),
    );
    rig.http.on(
        "type=FUTURES&size=100&page=0",
        &page(
            vec![
                card(
                    "SiZ6",
                    "Si-12.26",
                    json!({
                        "type": "FUTURES",
                        "boards": [{"classCode": "SPBFUT", "exchange": "MOEX"}],
                        "expireDate": "2026-12-18T00:00:00Z",
                    }),
                ),
                // The class may be a card's primary board rather than a board list.
                card(
                    "GZZ6",
                    "GZ-12.26",
                    json!({
                        "type": "FUTURES",
                        "primaryBoard": {"classCode": "SPBFUT", "exchange": "MOEX"},
                        "boards": [],
                        "maturityDate": "2026-12-24",
                    }),
                ),
                // An expired contract and a blocked one are no chart.
                card(
                    "OLD6",
                    "old",
                    json!({
                        "type": "FUTURES",
                        "boards": [{"classCode": "SPBFUT", "exchange": "MOEX"}],
                        "expireDate": "2026-09-18T00:00:00Z",
                    }),
                ),
                card(
                    "BLK6",
                    "blocked",
                    json!({
                        "type": "FUTURES",
                        "boards": [{"classCode": "SPBFUT", "exchange": "MOEX"}],
                        "expireDate": "2027-03-18T00:00:00Z",
                        "isBlocked": true,
                    }),
                ),
            ],
            4,
        ),
    );
    let venue = venue(&rig);

    let hit = |query: &str| venue.search_tickers(query).expect("a search").hits;
    let sber_hit = &hit("sber")[0];
    assert_eq!(sber_hit.symbol, "SBER — Сбербанк");
    assert_eq!(sber_hit.full_symbol, "SBER");
    assert_eq!(sber_hit.source, DataSource::Bcs);
    assert!(!sber_hit.etf);
    assert_eq!(hit("сбербанк")[0].full_symbol, "SBER");
    let fund = &hit("денежный")[0];
    assert_eq!(fund.full_symbol, "AKMM");
    assert!(fund.etf, "a fund is a fund on the picker's ETF tab");
    assert_eq!(hit("sbmx")[0].full_symbol, "SBMX");
    // A FORTS ticker is found whatever its case, and kept as BCS writes it.
    assert_eq!(hit("siz6")[0].full_symbol, "SiZ6");
    assert_eq!(hit("gzz6")[0].full_symbol, "GZZ6");
    // A foreign stock, an expired contract and a blocked one are not in the list at all.
    for gone in ["fgn", "old6", "blk6"] {
        assert!(hit(gone).is_empty(), "{gone}");
    }
    // An empty query asks for nothing.
    assert!(venue.search_tickers("  ").unwrap().hits.is_empty());

    // The classes come from the catalog: TQBR, SMAL for a small-cap share, SPBFUT for futures.
    assert_eq!(venue.class_code("SBER"), SHARES_CLASS);
    assert_eq!(venue.class_code("ABRD"), "SMAL");
    assert_eq!(
        venue.class_code("TQLB"),
        SHARES_CLASS,
        "the better board wins"
    );
    assert_eq!(venue.class_code("AKMM"), SHARES_CLASS);
    assert_eq!(venue.class_code("SiZ6"), FUTURES_CLASS);
    assert_eq!(venue.class_code_of("siz6").as_deref(), Some(FUTURES_CLASS));
    assert_eq!(venue.class_code_of("SBER").as_deref(), Some(SHARES_CLASS));
    assert_eq!(venue.class_code_of("nope"), None);
    // One download for the whole session: the list is hundreds of kilobytes.
    let asked = rig.http.sent().len();
    assert_eq!(
        asked, 5,
        "one page of each of four types, one a second page"
    );
    hit("gazp");
    assert_eq!(rig.http.sent().len(), asked, "a search is not a download");
    // 100 stock rows less the foreign one, then ABRD and TQLB, then one, one, two.
    assert_eq!(venue.catalog.peek().unwrap().len(), 105);
}

/// The live ABRD card, in the live envelope (a bare array), plus three types that list nothing.
fn abrd_and_empty_types(rig: &Rig) {
    rig.http.on(
        "type=STOCK&size=100&page=0",
        &json!([{
            "ticker": "ABRD",
            "type": "STOCK",
            "shortName": "Абрау-Дюрсо",
            "primaryBoard": "TQBR",
            "boards": [{"classCode": "SMAL", "exchange": "MOEX"}],
        }])
        .to_string(),
    );
    for kind in ["ETF", "MUTUAL_FUNDS", "FUTURES"] {
        rig.http
            .on(&format!("type={kind}&size=100&page=0"), r#"{"items":[]}"#);
    }
}

#[test]
fn a_bare_primary_board_does_not_outrank_the_board_that_names_moex() {
    let rig = Rig::new();
    abrd_and_empty_types(&rig);
    let venue = venue(&rig);
    let hits = venue.search_tickers("абрау").expect("a search").hits;
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0].full_symbol, "ABRD");
    // The live card carries `primaryBoard: "TQBR"` beside a `boards` entry of SMAL on MOEX, and
    // ABRD trades on SMAL: the board that names its exchange wins.
    assert_eq!(venue.class_code("ABRD"), "SMAL");
    assert_eq!(venue.class_code_of("abrd").as_deref(), Some("SMAL"));
    // A type that lists nothing is skipped, not an error: one page each, three of them empty.
    assert_eq!(rig.http.sent().len(), 4);
}

#[test]
fn a_record_of_another_class_does_not_price_the_market() {
    let rig = Rig::new();
    abrd_and_empty_types(&rig);
    rig.http.on(
        "api/v1/quotes",
        r#"{"records": [
            {"ticker": "ABRD", "classCode": "TQBR", "dateTime": "2026-11-16T11:59:00Z",
             "securityTradingStatus": 17, "last": 1.0},
            {"ticker": "ABRD", "classCode": "SMAL", "dateTime": "2026-11-16T11:59:00Z",
             "securityTradingStatus": 17, "last": 2.0}
        ]}"#,
    );
    let venue = venue(&rig);
    // The list is read first, so that the quote is asked for the class the market trades in.
    venue.search_tickers("abrd").expect("the list");
    let outcome = venue
        .fetch_quotes(
            Market::Spot,
            &[QuoteRequest::plain(DataSource::Bcs, "ABRD")],
        )
        .expect("a round")
        .outcome;
    assert_eq!(
        outcome.quotes["ABRD"].price, 2.0,
        "the SMAL record, not TQBR's"
    );
    let sent = rig.http.sent();
    let body: Value = serde_json::from_str(sent.last().unwrap().body.as_deref().unwrap()).unwrap();
    assert_eq!(
        body,
        json!({"instruments": [{"ticker": "ABRD", "classCode": "SMAL"}]})
    );
}

#[test]
fn a_list_with_no_instrument_at_all_is_no_list() {
    let rig = Rig::new();
    for kind in ["STOCK", "ETF", "MUTUAL_FUNDS", "FUTURES"] {
        rig.http
            .on(&format!("type={kind}&size=100&page=0"), r#"{"items":[]}"#);
    }
    let error = venue(&rig).search_tickers("sber").unwrap_err();
    assert!(
        matches!(error.kind, ErrorKind::Malformed(_)),
        "a market of no instruments is no answer: {:?}",
        error.kind
    );
    // Nothing was kept for the day.
    assert!(venue(&rig).catalog.peek().is_none());
}
