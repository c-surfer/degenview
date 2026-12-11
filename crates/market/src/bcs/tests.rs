//! What the BCS venue says before it asks anything: the token, the endpoints and the headers.

use super::Bcs;
use super::catalog::{FUTURES_CLASS, SHARES_CLASS};
use super::wire;
use crate::error::ErrorKind;
use crate::ports::fakes::Rig;
use crate::ports::http::{Pace, Retry};
use degenview_market_core::DataSource;

#[test]
fn without_a_saved_token_bcs_says_a_key_is_missing_and_asks_nothing() {
    let rig = Rig::new();
    let venue = Bcs::new(&rig.context());
    let error = venue.test_connection().unwrap_err();
    assert_eq!(error.kind, ErrorKind::MissingKey);
    assert_eq!(error.missing_key(), Some(DataSource::Bcs));
    // A blank token is no token.
    rig.credentials.save_bcs("   ");
    assert_eq!(
        Bcs::new(&rig.context()).test_connection().unwrap_err().kind,
        ErrorKind::MissingKey
    );
    assert!(rig.http.urls().is_empty(), "a key check asks nothing");
}

#[test]
fn a_saved_token_is_trimmed_and_the_endpoints_are_the_documented_ones() {
    let rig = Rig::new();
    rig.credentials.save_bcs("  t0k3n ");
    let venue = Bcs::new(&rig.context());
    assert_eq!(venue.token().unwrap(), "t0k3n");
    assert_eq!(Bcs::authorization("t0k3n"), "Bearer t0k3n");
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
    // The placeholder connection check answers, and still asks nothing.
    venue.test_connection().unwrap();
    assert!(rig.http.urls().is_empty());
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
    api.get("t0k3n", &url).unwrap();
    let sent = rig.http.sent();
    assert_eq!(
        sent[0].headers,
        [("Authorization".to_owned(), "Bearer t0k3n".to_owned())]
    );
    assert!(
        !sent[0].url.contains("t0k3n"),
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
    let body = r#"{"instruments":[{"ticker":"SBER","classCode":"TQBR"}]}"#;
    let answer = api
        .post(
            "t0k3n",
            &format!("{}/api/v1/quotes", wire::MARKET_DATA),
            body,
        )
        .unwrap();
    assert_eq!(answer, r#"{"records":[]}"#);
    let sent = rig.http.sent();
    assert_eq!(sent[0].body.as_deref(), Some(body));
    assert_eq!(
        sent[0].headers,
        [("Authorization".to_owned(), "Bearer t0k3n".to_owned())]
    );
}

#[test]
fn a_refused_token_is_unauthorized_and_an_unknown_ticker_takes_its_class_from_its_shape() {
    let rig = Rig::new();
    rig.http.on_raw("candles-chart", 401, "{}", &[]);
    let api = wire::Api::new(rig.http.clone());
    let error = api
        .get(
            "t0k3n",
            &format!("{}/api/v1/candles-chart", wire::MARKET_DATA),
        )
        .unwrap_err();
    assert_eq!(error.kind, ErrorKind::Unauthorized);
    // Before the catalog is downloaded, a FORTS-shaped ticker is a future and every other a share.
    let venue = Bcs::new(&rig.context());
    assert_eq!(venue.class_code("SBER"), SHARES_CLASS);
    assert_eq!(venue.class_code(" sber "), SHARES_CLASS);
    assert_eq!(venue.class_code("SRZ5"), FUTURES_CLASS);
    assert_eq!(venue.class_code("SiZ6"), FUTURES_CLASS);
}
