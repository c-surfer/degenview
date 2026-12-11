//! What BCS answers to and in: the bearer token every request carries, the endpoints, and what
//! their statuses mean.
//!
//! BCS signs a request in with an OAuth2 access token (`Authorization: Bearer <access>`) in the
//! header — never in a query string, where it would end up in logs and proxy traces. The access
//! token lives 24 hours; the app turns the refresh token saved in Settings into a new one and
//! hands it over through [`Credentials::bcs`](crate::ports::credentials::Credentials::bcs).

use super::Bcs;
use crate::error::{ErrorKind, ProviderError, Statuses};
use crate::ports::http::{self, Http, Pace, Request, Retry};
use crate::venue::socket::{Keepalive, Session};
use degenview_market_core::DataSource;
use std::sync::Arc;
use std::time::Duration;

/// Market data: candles, quotes, the order book and the tape. One service, one prefix.
pub(super) const MARKET_DATA: &str = "https://be.broker.ru/trade-api-market-data-connector";
/// The instrument catalog and the trading schedule.
pub(super) const INFORMATION: &str = "https://be.broker.ru/trade-api-information-service";
/// The OAuth2 (Keycloak) sign-in that turns the saved refresh token into an access token. The app
/// does that in W4, not the market crate.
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
/// The oldest history BCS serves: five pages of a thousand bars.
pub(super) const MAX_BARS: usize = 5_000;

// BCS allows ten requests a second for the account and answers `429` (`RESOURCE_EXHAUSTED`) beyond
// it. Neither `Retry-After` nor any `X-RateLimit-*` header is documented or seen, so a refusal is
// left to the engine's exponential backoff: every request here is `Retry::Never`.

/// The server sends a ping every 30 seconds and closes a connection whose pongs stop: a minute and
/// a half of silence is no quiet market but a dead link.
const MAX_DATA_SILENCE: Duration = Duration::from_secs(180);

impl Bcs {
    /// The saved access token, once per answer: trimmed, and blank is none.
    pub(super) fn token(&self) -> Result<String, ProviderError> {
        self.credentials
            .bcs()
            .map(|token| token.trim().to_owned())
            .filter(|token| !token.is_empty())
            .ok_or(ProviderError::new(DataSource::Bcs, ErrorKind::MissingKey))
    }

    /// The `Authorization` header's value. The only place a token is written into a header.
    pub(super) fn authorization(token: &str) -> String {
        format!("Bearer {token}")
    }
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

    /// A GET of `url`, its statuses read by [`STATUSES`].
    pub(super) fn get(&self, token: &str, url: &str) -> Result<String, ProviderError> {
        let authorization = Bcs::authorization(token);
        self.http.fetch(
            DataSource::Bcs,
            &Request::get(url)
                .headers(&[("Authorization", authorization.as_str())])
                .retry(Retry::Never)
                .max_body_bytes(MAX_BODY_BYTES)
                .paced(Pace::Bcs)
                .statuses(STATUSES),
        )
    }

    /// A POST of the JSON `body` (BCS's quotes and instrument lookups are POSTed), its statuses
    /// read by [`STATUSES`]. `Http::post_json` hands back the answer whatever its status, so the
    /// reading is here.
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
            400.. => Err(ProviderError::http_with(
                DataSource::Bcs,
                STATUSES,
                http::Error::Status(answer.status),
            )),
            _ => Ok(answer.body),
        }
    }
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
        max_data_silence: MAX_DATA_SILENCE,
        keepalive: Keepalive::Frame,
    }
}
