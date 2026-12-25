//! What BCS answers to and in: the bearer token every request carries, the endpoints, what their
//! statuses mean and what a refusal says of itself.
//!
//! BCS signs a request in with an OAuth2 access token (`Authorization: Bearer <access>`) in the
//! header — never in a query string, where it would end up in logs and proxy traces. The access
//! token lives 24 hours; the app turns the refresh token saved in Settings into a new one and
//! hands it over through [`Credentials::bcs`](crate::ports::credentials::Credentials::bcs).
//!
//! A refusal is an envelope of its own on top of its status: `{"type": "NOT_FOUND", "traceId": …,
//! "displayOptions": {"text": "…"}}`, sometimes with `errors: [{"code", "message"}]` beside it.
//! The `type` is the code ([`Refusal`]), so a 400 that names a ticker BCS does not list is read as
//! [`ErrorKind::UnknownSymbol`] and not as a bad request of ours. The envelope is only read for a
//! status the transport did not refuse outright, and a 5xx stays a transport failure whatever the
//! body says: it is the endpoint being down, not the request being wrong.

use super::Bcs;
use crate::error::{ErrorKind, ProviderError, Statuses};
use crate::ports::http::{self, Http, Pace, Request, Retry};
use crate::url::encode_component;
use crate::venue::socket::{Keepalive, Session};
use degenview_market_core::calendar::iso8601;
use degenview_market_core::{DataSource, TimeUnit, Timeframe};
use serde::Deserialize;
use serde_json::json;
use std::sync::Arc;
use std::time::Duration;

/// Market data: candles, quotes, the order book and the tape. One service, one prefix.
pub(super) const MARKET_DATA: &str = "https://be.broker.ru/trade-api-market-data-connector";
/// The instrument catalog and the trading schedule.
pub(super) const INFORMATION: &str = "https://be.broker.ru/trade-api-information-service";
/// The OAuth2 (Keycloak) sign-in that turns the saved refresh token into an access token. The app
/// does that in W4, not the market crate.
#[allow(dead_code)]
pub(super) const TOKEN: &str =
    "https://be.broker.ru/trade-api-keycloak/realms/tradeapi/protocol/openid-connect/token";
/// The market data socket: candles (`dataType` 1), quotes (`3`) and the order book (`0`).
pub(super) const MARKET_DATA_WS: &str =
    "wss://ws.broker.ru/trade-api-market-data-connector/api/v1/market-data/ws";
pub(super) const MARKET_DATA_HOST: &str = "ws.broker.ru";

/// A 401 or a 403 refuses the token or the account, not the request: neither is asked again. An
/// instrument BCS does not list is a flag in the answer's body (or a row that is missing), never a
/// status.
const STATUSES: Statuses = &[
    (401, ErrorKind::Unauthorized),
    (403, ErrorKind::Unauthorized),
];

/// A page of 1,000 candles or 100 quotes is a few hundred kilobytes; a catalog page is smaller.
const MAX_BODY_BYTES: u64 = 8 * 1024 * 1024;

/// `/api/v1/quotes` takes at most 100 instruments a request.
pub(super) const QUOTES_BATCH: usize = 100;
/// `/api/v1/instruments/by-type` pages 100 instruments at a time.
pub(super) const INSTRUMENTS_PAGE: usize = 100;
/// The most bars one `/candles-chart` answer holds. The documentation says 1,440 and a live token
/// confirms it (1,441 is a 400 that says "Вы запросили 1441 свечи при лимите 1440"); the "1,000
/// bars since 2026-03-02" that a third-party SDK claims is wrong.
pub(super) const BARS_PER_REQUEST: usize = 1_440;
/// What one fetch assembles: under four pages of 1,440 bars, and enough for a chart of 5,000
/// candles of any length.
pub(super) const MAX_BARS: usize = 5_000;

// BCS allows ten requests a second for the account and answers `429` (`RESOURCE_EXHAUSTED`) beyond
// it. Neither `Retry-After` nor any `X-RateLimit-*` header is documented or seen, so a refusal is
// left to the engine's exponential backoff: every request here is `Retry::Never`.

/// The server sends a ping every 30 seconds and closes a connection whose pongs stop: a minute and
/// a half of silence is no quiet market but a dead link.
const MAX_DATA_SILENCE: Duration = Duration::from_secs(180);

impl Bcs {
    /// The saved access token, once per answer: trimmed, and blank is none. A token the app could
    /// not exchange is handed back as the exchange said it (`Unauthorized`, `RateLimited`, a
    /// transport failure), never as a missing key.
    pub(super) fn token(&self) -> Result<String, ProviderError> {
        let token = self.credentials.bcs()?;
        let token = token.trim();
        if token.is_empty() {
            return Err(ProviderError::new(DataSource::Bcs, ErrorKind::MissingKey));
        }
        Ok(token.to_owned())
    }

    /// The `Authorization` header's value. The only place a token is written into a header.
    pub(super) fn authorization(token: &str) -> String {
        format!("Bearer {token}")
    }

    /// Whether a token is set at all, without exchanging it: a socket opened without one hands
    /// back a 401 and the feed reconnects for ever, so the venue offers none until the app has a
    /// token. The question is the credentials' cheap one, never a refresh or a network round.
    pub(super) fn signed_in(&self) -> bool {
        self.credentials.has_bcs()
    }
}

/// BCS's `timeFrame` for a length it serves itself (`M1`, `M5`, `M15`, `M30`, `H1`, `H4`, `D`,
/// `W`, `MN`), and `None` for one it has no bar of: every other length folds from these
/// (`degenview_market_core::market::natives`), and the planner refuses what cannot fold.
pub(super) fn time_frame(timeframe: Timeframe) -> Option<&'static str> {
    if !DataSource::Bcs.natives().contains(&timeframe) {
        return None;
    }
    Some(match (timeframe.unit(), timeframe.count()) {
        (TimeUnit::Minute, 1) => "M1",
        (TimeUnit::Minute, 5) => "M5",
        (TimeUnit::Minute, 15) => "M15",
        (TimeUnit::Minute, 30) => "M30",
        (TimeUnit::Hour, 1) => "H1",
        (TimeUnit::Hour, 4) => "H4",
        (TimeUnit::Day, 1) => "D",
        (TimeUnit::Week, 1) => "W",
        (TimeUnit::Month, 1) => "MN",
        _ => return None,
    })
}

/// BCS's REST API over the venue's `Http`. Every request carries the bearer token in its header
/// and keeps BCS's ten-a-second pace; none is asked again on failure (the engine owns backoff).
pub(super) struct Api {
    http: Arc<dyn Http>,
}

impl Api {
    pub(super) fn new(http: Arc<dyn Http>) -> Self {
        Self { http }
    }

    /// A GET of `url`, its statuses read by [`STATUSES`] and its body by [`failure`]. The answer is
    /// taken whatever its status (`get_raw`): a refusal's own code is in its body, and a plain GET
    /// would have dropped it.
    pub(super) fn get(&self, token: &str, url: &str) -> Result<String, ProviderError> {
        let authorization = Bcs::authorization(token);
        let headers = [("Authorization", authorization.as_str())];
        let request = Request::get(url)
            .headers(&headers)
            .retry(Retry::Never)
            .max_body_bytes(MAX_BODY_BYTES)
            .paced(Pace::Bcs)
            .statuses(STATUSES);
        let answer = self
            .http
            .get_raw(&request)
            .map_err(|error| ProviderError::http_with(DataSource::Bcs, STATUSES, error))?;
        match answer.status {
            200..=299 => Ok(answer.body),
            status => Err(failure(status, &answer.body)),
        }
    }

    /// A POST of the JSON `body` (BCS's quotes and instrument lookups are POSTed), its statuses
    /// read by [`STATUSES`] and its body by [`failure`]. `Http::post_json` hands back the answer
    /// whatever its status, so the reading is here.
    pub(super) fn post(&self, token: &str, url: &str, body: &str) -> Result<String, ProviderError> {
        let authorization = Bcs::authorization(token);
        let headers = [("Authorization", authorization.as_str())];
        let request = Request::get(url)
            .headers(&headers)
            .retry(Retry::Never)
            .max_body_bytes(MAX_BODY_BYTES)
            .paced(Pace::Bcs)
            .statuses(STATUSES);
        let answer = self
            .http
            .post_json(&request, body)
            .map_err(|error| ProviderError::http_with(DataSource::Bcs, STATUSES, error))?;
        match answer.status {
            200..=299 => Ok(answer.body),
            status => Err(failure(status, &answer.body)),
        }
    }

    /// `POST /api/v1/quotes`: one snapshot of up to [`QUOTES_BATCH`] `(ticker, classCode)` pairs.
    pub(super) fn quotes(
        &self,
        token: &str,
        instruments: &[(String, String)],
    ) -> Result<String, ProviderError> {
        let instruments: Vec<_> = instruments
            .iter()
            .map(|(ticker, class_code)| json!({"ticker": ticker, "classCode": class_code}))
            .collect();
        let body = json!({ "instruments": instruments }).to_string();
        self.post(token, &format!("{MARKET_DATA}/api/v1/quotes"), &body)
    }

    /// `GET /api/v1/candles-chart`: at most [`BARS_PER_REQUEST`] bars of `timeframe` that open in
    /// `[start_ms, end_ms)`, as ISO-8601 UTC instants.
    pub(super) fn candles(
        &self,
        token: &str,
        class_code: &str,
        ticker: &str,
        start_ms: i64,
        end_ms: i64,
        timeframe: &str,
    ) -> Result<String, ProviderError> {
        let start = encode_component(&iso8601(start_ms));
        let end = encode_component(&iso8601(end_ms));
        let url = format!(
            "{MARKET_DATA}/api/v1/candles-chart?classCode={}&ticker={}&startDate={start}&endDate={end}&timeFrame={timeframe}",
            encode_component(class_code),
            encode_component(ticker),
        );
        self.get(token, &url)
    }

    /// `GET /api/v1/instruments/by-type`: one page (`size` at most [`INSTRUMENTS_PAGE`]) of one
    /// `type`'s instruments.
    pub(super) fn instruments_page(
        &self,
        token: &str,
        kind: &str,
        page: usize,
        size: usize,
    ) -> Result<String, ProviderError> {
        let url =
            format!("{INFORMATION}/api/v1/instruments/by-type?type={kind}&size={size}&page={page}");
        self.get(token, &url)
    }

    /// `POST /api/v1/instruments/by-tickers`: the cards of the tickers named. The venue's search
    /// reads `by-type` only; a caller that knows the tickers (the watchlist import) asks here.
    #[allow(dead_code)]
    pub(super) fn instruments_by_tickers(
        &self,
        token: &str,
        tickers: &[&str],
    ) -> Result<String, ProviderError> {
        let body = json!({ "tickers": tickers }).to_string();
        self.post(
            token,
            &format!("{INFORMATION}/api/v1/instruments/by-tickers"),
            &body,
        )
    }

    /// The cheapest read-only request that proves a token works: one stock of the catalog, one
    /// instrument a request. Nothing else is asked, and a 401 or 403 is the token's own.
    pub(super) fn probe(&self, token: &str) -> Result<String, ProviderError> {
        self.instruments_page(token, "STOCK", 0, 1)
    }
}

/// A refusal of BCS, as every one of its services writes it: a `type` that is the code (present on
/// a 401), words for a person under `displayOptions` — and sometimes `errors` of its own beside
/// them. A 400 does not always name a `type` (the bar limit's says only "Вы запросили 1441 свечи
/// при лимите 1440"), so the words alone are a refusal too.
#[derive(Deserialize)]
struct Refusal {
    #[serde(rename = "type", default)]
    kind: Option<String>,
    #[serde(rename = "displayOptions", default)]
    display: Option<RefusalText>,
    #[serde(default)]
    errors: Vec<RefusalError>,
}

#[derive(Deserialize)]
struct RefusalText {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Deserialize)]
struct RefusalError {
    #[serde(default)]
    message: Option<String>,
}

impl Refusal {
    /// The words the refusal gave, if any: the envelope's own, else the first error's.
    fn words(&self) -> Option<&str> {
        self.display
            .as_ref()
            .and_then(|display| display.text.as_deref())
            .or_else(|| {
                self.errors
                    .iter()
                    .find_map(|error| error.message.as_deref())
            })
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }
}

/// A failed request to BCS read as what it means. The status comes first — an expired token and a
/// spent budget mean the same at every endpoint — then the envelope's own code: a `NOT_FOUND` is a
/// ticker BCS does not list, whatever status carried it, and a `RESOURCE_EXHAUSTED` is the budget
/// the status may not have named. A code of no special meaning (a request of ours that broke a
/// rule: too many bars, a field it does not take) and any code not known here are the venue's
/// refusal in its own words. An answer that names no code and gives no words is a transport
/// failure, so the engine's backoff decides.
fn failure(status: u16, body: &str) -> ProviderError {
    if let 401 | 403 = status {
        return ProviderError::new(DataSource::Bcs, ErrorKind::Unauthorized);
    }
    if status == 429 {
        return ProviderError::new(DataSource::Bcs, ErrorKind::RateLimited);
    }
    if (500..=599).contains(&status) {
        return ProviderError::http_with(DataSource::Bcs, STATUSES, http::Error::Status(status));
    }
    let refusal: Option<Refusal> = serde_json::from_str(body).ok();
    let words = refusal.as_ref().and_then(Refusal::words).map(str::to_owned);
    let kind = match refusal
        .as_ref()
        .and_then(|refusal| refusal.kind.as_deref())
        .map(str::trim)
    {
        Some("UNAUTHORIZED" | "FORBIDDEN") => ErrorKind::Unauthorized,
        Some("NOT_FOUND") => ErrorKind::UnknownSymbol,
        Some("RESOURCE_EXHAUSTED") => ErrorKind::RateLimited,
        Some(_) => ErrorKind::Refused(words),
        None => match words {
            Some(words) => ErrorKind::Refused(Some(words)),
            None => {
                return ProviderError::http_with(
                    DataSource::Bcs,
                    STATUSES,
                    http::Error::Status(status),
                );
            }
        },
    };
    ProviderError::new(DataSource::Bcs, kind)
}

/// The market data socket following `subscriptions`, signed in with `token` in the HTTP
/// handshake. BCS authenticates the connection, not the subscription message, so the header is the
/// only way in; `None` opens it unsigned (BCS answers 401), which is what a missing token means.
pub(super) fn session(token: Option<&str>, subscriptions: Vec<String>) -> Session {
    Session {
        url: MARKET_DATA_WS.to_owned(),
        host: MARKET_DATA_HOST.to_owned(),
        port: 443,
        headers: token
            .map(|token| vec![("Authorization".to_owned(), Bcs::authorization(token))])
            .unwrap_or_default(),
        subscribe: subscriptions,
        after: None,
        max_data_silence: MAX_DATA_SILENCE,
        keepalive: Keepalive::Frame,
    }
}
