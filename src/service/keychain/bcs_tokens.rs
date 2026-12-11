//! BCS Trade API's access token: the refresh token the user pasted from their BCS account, as
//! Keycloak (`grant_type=refresh_token`) exchanges it, kept and rotated.
//!
//! The user issues a token in `lk.bcs.ru` (Профиль ▸ Счета и тарифы ▸ Токены API), of type
//! `trade-api-read` or `trade-api-write`, and pastes it in Settings. That is the **refresh** token:
//! the venue needs a **bearer** token, which lives 24 hours, so the app exchanges the refresh token
//! at `be.broker.ru` and hands the answer to
//! [`Credentials::bcs`](degenview_market::ports::credentials::Credentials::bcs). The exchange
//! answers a **new** refresh token (90 days, rotation): the old one may stop working as soon as it
//! is used, so the answer is written back to the same Keychain item — otherwise the user would have
//! to issue a new token in their account every 90 days.
//!
//! Three things keep that cheap and safe:
//!
//! * the item holds the access token too, as JSON (`{"v":1,"refresh":…,"access":…,
//!   "expires_at_ms":…,"client_id":…}`), so a restart charts at once and a token saved by hand —
//!   the raw refresh token — is still understood ([`SavedTokens::parse`]);
//! * one access token is held in memory for every caller, so six charts are one Keychain read and
//!   no request, and **one** refresh runs even when they all ask at once (the flight lock);
//! * the token request is a plain form POST, through the app's HTTP layer (proxy setting and the
//!   Russian roots), with the secret in the body only: never in a URL, a log or an error message.
//!
//! A refusal is what the user sees in Settings ▸ BCS ▸ Test Connection: a missing token, a token
//! BCS will not exchange (issue a new one), or a rate limit. The venue then says `MissingKey`, as
//! every venue does without its key.

use crate::service::keychain::api_keys::{ApiKeyStore, BCS_REFRESH_TOKEN_ENV};
use crate::service::net::http::{self, Raw};
use crate::service::net::rate_limit;
use degenview_market::error::{ErrorKind, ProviderError};
use degenview_market_core::DataSource;
use degenview_market_core::lock::lock;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

/// Where Keycloak exchanges the refresh token, from `trade-api.bcs.ru/http/authorization`.
pub const TOKEN_URL: &str =
    "https://be.broker.ru/trade-api-keycloak/realms/tradeapi/protocol/openid-connect/token";

/// The client a read-only token belongs to: every market-data request this app makes.
pub const CLIENT_ID_READ: &str = "trade-api-read";
/// The client a trading token belongs to. A token issued in the account as this one is refused to
/// the read client, so a failure is worth one attempt with it.
pub const CLIENT_ID_WRITE: &str = "trade-api-write";

/// How long before BCS's own expiry the access token stops being used, so a request is never sent
/// with one that expires on the way.
const RENEW_BEFORE_SECS: i64 = 5 * 60;

/// The version of the JSON item, which a later shape can change.
const FORMAT_VERSION: u8 = 1;

/// A token answer is a few hundred bytes; anything near this is not one.
const BODY_LIMIT: u64 = 64 * 1024;

const INVALID_GRANT: &str = "invalid_grant";
const UNAUTHORIZED_CLIENT: &str = "unauthorized_client";

// MARK: The item

/// What the Keychain item holds after the first exchange: the refresh token, the access token
/// fetched with it and when that stops being used, and the client it was granted to. Its `Debug`
/// leaves both tokens out.
#[derive(Clone, Deserialize, PartialEq, Serialize)]
struct SavedTokens {
    #[serde(default = "format_version")]
    v: u8,
    /// The refresh token to exchange: as pasted, then as the last exchange rotated it.
    refresh: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    access: Option<String>,
    /// When the access token stops being used, in milliseconds since the epoch, already
    /// [`RENEW_BEFORE_SECS`] before the expiry BCS gave. Missing until one is fetched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    expires_at_ms: Option<i64>,
    /// The client the saved token was issued for, learned from the exchange: a `trade-api-write`
    /// token is asked for as write from then on, without the read attempt first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    client_id: Option<String>,
}

fn format_version() -> u8 {
    FORMAT_VERSION
}

impl SavedTokens {
    /// What the user pasted, before any exchange: the raw token, which is no JSON.
    fn raw(refresh: &str) -> Self {
        Self {
            v: FORMAT_VERSION,
            refresh: refresh.to_owned(),
            access: None,
            expires_at_ms: None,
            client_id: None,
        }
    }

    /// The secret as the item holds it: the JSON written by an exchange, or — before the first
    /// one — the raw refresh token the user pasted.
    fn parse(secret: &str) -> Option<Self> {
        let secret = secret.trim();
        if secret.is_empty() {
            return None;
        }
        match serde_json::from_str::<Self>(secret) {
            Ok(saved) if !saved.refresh.trim().is_empty() => Some(saved),
            _ => Some(Self::raw(secret)),
        }
    }

    /// The item as JSON. A record of strings and numbers only, so this cannot fail.
    fn encode(&self) -> String {
        serde_json::to_string(self).expect("a token record of strings and numbers is JSON")
    }

    /// The access token while it is worth sending: one that expires within
    /// [`RENEW_BEFORE_SECS`] is renewed instead, because a request may take that long to arrive.
    fn access_for(&self, now_ms: i64) -> Option<&str> {
        let access = self
            .access
            .as_deref()
            .filter(|access| !access.trim().is_empty())?;
        (self.expires_at_ms? > now_ms).then_some(access)
    }
}

impl std::fmt::Debug for SavedTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SavedTokens")
            .field("v", &self.v)
            .field("refresh", &"<redacted>")
            .field("access", &self.access.as_ref().map(|_| "<redacted>"))
            .field("expires_at_ms", &self.expires_at_ms)
            .field("client_id", &self.client_id)
            .finish()
    }
}

/// The answer of a successful exchange.
#[derive(Deserialize)]
struct Answer {
    #[serde(default)]
    access_token: String,
    /// Seconds the access token lives (86400 at BCS).
    #[serde(default)]
    expires_in: i64,
    /// The rotated refresh token: the one to keep.
    #[serde(default)]
    refresh_token: Option<String>,
}

/// A refusal's body: Keycloak names why.
#[derive(Deserialize)]
struct Refusal {
    #[serde(default)]
    error: String,
}

// MARK: The exchange

/// Sends the form and answers what came back whatever the status; `net_exchange` in the app, a
/// canned answer in a test.
type Exchange<'a> = dyn Fn(&str) -> Result<Raw, http::Error> + Sync + 'a;

/// Reads an environment variable: the app's own environment, or a test's.
type Env<'a> = dyn Fn(&str) -> Option<String> + Sync + 'a;

/// Why an attempt failed, and whether the other client is worth one more.
struct Failure {
    error: ProviderError,
    another_client: bool,
}

impl Failure {
    fn new(error: ProviderError, another_client: bool) -> Self {
        Self {
            error,
            another_client,
        }
    }
}

/// The access token to send as `Authorization: Bearer`. Reads what the last exchange saved; when
/// it has expired or is about to, exchanges the refresh token and saves the answer. One refresh at
/// a time, whoever asks.
pub fn access_token() -> Result<String, ProviderError> {
    shared().access_at(now_ms(), &|name| std::env::var(name).ok(), &net_exchange)
}

/// Forgets the access token held in memory, so the next request reads the item again: what
/// Settings does after the token is replaced or removed, and so never charts with the old one.
pub fn forget_cached_access() {
    shared().forget();
}

fn shared() -> &'static Tokens<'static> {
    static SHARED: OnceLock<Tokens<'static>> = OnceLock::new();
    SHARED.get_or_init(|| Tokens::over(ApiKeyStore::bcs()))
}

/// One Keychain item, one access token in memory, one refresh at a time.
struct Tokens<'a> {
    store: &'a ApiKeyStore,
    cached: Mutex<Option<Cached>>,
    /// Held across the whole exchange: six charts that ask at once wait for one network round and
    /// then find the answer, instead of sending six exchanges (of which five would rotate the
    /// refresh token the others are using).
    flight: Mutex<()>,
}

struct Cached {
    access: String,
    expires_at_ms: i64,
    /// The store's revision when this was minted: a save or a removal since then means the token
    /// behind it is another one, so this must not be handed out.
    revision: u64,
}

impl<'a> Tokens<'a> {
    fn over(store: &'a ApiKeyStore) -> Self {
        Self {
            store,
            cached: Mutex::new(None),
            flight: Mutex::new(()),
        }
    }

    fn forget(&self) {
        *lock(&self.cached) = None;
    }

    fn access_at(
        &self,
        now_ms: i64,
        env: &Env<'_>,
        exchange: &Exchange<'_>,
    ) -> Result<String, ProviderError> {
        if let Some(access) = self.cached_access(now_ms) {
            return Ok(access);
        }
        let _flight = lock(&self.flight);
        // The one that held the lock may have just refreshed: its answer is this one's.
        if let Some(access) = self.cached_access(now_ms) {
            return Ok(access);
        }
        let (saved, secret, from_keychain) = self.secret(env)?;
        if let Some(access) = saved.access_for(now_ms) {
            let access = access.to_owned();
            self.remember(&access, saved.expires_at_ms.unwrap_or(now_ms));
            return Ok(access);
        }
        let (refreshed, access) = refresh(&saved, now_ms, exchange)?;
        if from_keychain {
            // A token the user saved while this exchange ran is theirs: it is not overwritten
            // with an answer about the one they replaced. It is handed out, and not kept, so the
            // next request reads what they saved.
            if self.store.api_key().as_deref() == Some(secret.as_str()) {
                let expires_at_ms = refreshed.expires_at_ms.unwrap_or(now_ms);
                // A Keychain that refuses the write (locked) must not stop this chart: the access
                // token works, and the next exchange tries to save the rotation again.
                let _ = self.store.save(&refreshed.encode());
                self.remember(&access, expires_at_ms);
            }
        } else {
            // A token from the environment is not the user's to have written down for them.
            self.remember(&access, refreshed.expires_at_ms.unwrap_or(now_ms));
        }
        Ok(access)
    }

    /// The item, or the environment, and the secret as it was read (to know whether it changed).
    fn secret(&self, env: &Env<'_>) -> Result<(SavedTokens, String, bool), ProviderError> {
        if let Some(secret) = self.store.api_key()
            && let Some(saved) = SavedTokens::parse(&secret)
        {
            return Ok((saved, secret, true));
        }
        if let Some(secret) = env(BCS_REFRESH_TOKEN_ENV)
            .map(|value| value.trim().to_owned())
            .filter(|value| !value.is_empty())
            && let Some(saved) = SavedTokens::parse(&secret)
        {
            return Ok((saved, secret, false));
        }
        Err(missing_key())
    }

    fn cached_access(&self, now_ms: i64) -> Option<String> {
        let revision = self.store.stamp().revision;
        let mut cached = lock(&self.cached);
        match cached.as_ref() {
            Some(cached) if cached.revision == revision && cached.expires_at_ms > now_ms => {
                Some(cached.access.clone())
            }
            Some(_) => {
                *cached = None;
                None
            }
            None => None,
        }
    }

    fn remember(&self, access: &str, expires_at_ms: i64) {
        *lock(&self.cached) = Some(Cached {
            access: access.to_owned(),
            expires_at_ms,
            revision: self.store.stamp().revision,
        });
    }
}

/// Exchanges `saved.refresh` for an access token, one client at a time: the client the saved
/// token belongs to when an exchange has said which that is, else read, and — when read is
/// refused as the wrong type for the token — write, once.
fn refresh(
    saved: &SavedTokens,
    now_ms: i64,
    exchange: &Exchange<'_>,
) -> Result<(SavedTokens, String), ProviderError> {
    let first = match saved.client_id.as_deref() {
        Some(CLIENT_ID_WRITE) => CLIENT_ID_WRITE,
        _ => CLIENT_ID_READ,
    };
    match ask(first, &saved.refresh, now_ms, exchange) {
        Ok(refreshed) => Ok(access_of(refreshed)),
        // The token was issued as write and read is not its client, or the other way round: the
        // account holds one type, and the token itself is the same one.
        Err(failure) if failure.another_client && first == CLIENT_ID_READ => {
            ask(CLIENT_ID_WRITE, &saved.refresh, now_ms, exchange)
                .map(access_of)
                .map_err(|failure| failure.error)
        }
        Err(failure) => Err(failure.error),
    }
}

fn access_of(refreshed: SavedTokens) -> (SavedTokens, String) {
    let access = refreshed
        .access
        .clone()
        .expect("a successful exchange holds an access token");
    (refreshed, access)
}

/// One exchange with `client_id`, its answer kept as the new item.
fn ask(
    client_id: &str,
    refresh_token: &str,
    now_ms: i64,
    exchange: &Exchange<'_>,
) -> Result<SavedTokens, Failure> {
    let answer = exchange(&form(client_id, refresh_token))
        .map_err(|error| Failure::new(transport(error), false))?;
    match answer.status {
        200..=299 => {
            let answered: Answer = serde_json::from_str(&answer.body).map_err(|_| {
                Failure::new(
                    ProviderError::malformed(DataSource::Bcs, "the token answer is not JSON"),
                    false,
                )
            })?;
            let access = answered.access_token.trim();
            if access.is_empty() {
                return Err(Failure::new(
                    ProviderError::malformed(
                        DataSource::Bcs,
                        "the token answer holds no access token",
                    ),
                    false,
                ));
            }
            let refresh = answered
                .refresh_token
                .as_deref()
                .map(str::trim)
                .filter(|token| !token.is_empty())
                .unwrap_or(refresh_token)
                .to_owned();
            let expires_at_ms = now_ms.saturating_add(
                answered
                    .expires_in
                    .max(0)
                    .saturating_sub(RENEW_BEFORE_SECS)
                    .saturating_mul(1000),
            );
            Ok(SavedTokens {
                v: FORMAT_VERSION,
                refresh,
                access: Some(access.to_owned()),
                expires_at_ms: Some(expires_at_ms),
                client_id: Some(client_id.to_owned()),
            })
        }
        400 => {
            let refusal = serde_json::from_str::<Refusal>(&answer.body)
                .map(|refusal| refusal.error)
                .unwrap_or_default();
            // Keycloak names the two a token of the other type gets; an answer that names none is
            // worth the other client once too.
            let another_client =
                matches!(refusal.as_str(), "" | INVALID_GRANT | UNAUTHORIZED_CLIENT);
            Err(Failure::new(unauthorized(), another_client))
        }
        401 => Err(Failure::new(unauthorized(), false)),
        429 => Err(Failure::new(
            ProviderError::new(DataSource::Bcs, ErrorKind::RateLimited),
            false,
        )),
        status => Err(Failure::new(transport(http::Error::Status(status)), false)),
    }
}

/// The app's transport: the proxy in force, the Russian roots, the usual timeout.
fn net_exchange(form: &str) -> Result<Raw, http::Error> {
    // The token endpoint is part of the account's ten requests a second.
    rate_limit::bcs().count();
    http::post_form_raw(
        TOKEN_URL,
        &[("Accept", "application/json")],
        form,
        BODY_LIMIT,
    )
}

/// The `application/x-www-form-urlencoded` body of an exchange.
fn form(client_id: &str, refresh_token: &str) -> String {
    format!(
        "grant_type=refresh_token&client_id={}&refresh_token={}",
        form_value(client_id),
        form_value(refresh_token)
    )
}

/// `value` as a form field: the unreserved characters go as they are, a space is `+`, everything
/// else is `%XX`.
fn form_value(value: &str) -> String {
    let mut encoded = String::with_capacity(value.len());
    for byte in value.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                encoded.push(char::from(byte));
            }
            b' ' => encoded.push('+'),
            byte => {
                let _ = write!(encoded, "%{byte:02X}");
            }
        }
    }
    encoded
}

fn missing_key() -> ProviderError {
    ProviderError::new(DataSource::Bcs, ErrorKind::MissingKey)
}

fn unauthorized() -> ProviderError {
    ProviderError::new(DataSource::Bcs, ErrorKind::Unauthorized)
}

fn transport(error: http::Error) -> ProviderError {
    ProviderError::new(DataSource::Bcs, ErrorKind::Transport(port_error(error)))
}

fn port_error(error: http::Error) -> degenview_market::ports::http::Error {
    use degenview_market::ports::http::Error as PortError;
    match error {
        http::Error::Status(code) => PortError::Status(code),
        http::Error::BodyTooLarge(limit) => PortError::BodyTooLarge(limit),
        http::Error::Network(detail) => PortError::Network(detail),
    }
}

fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as i64)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::keychain::api_keys::{BCS_KEY, MemoryBackend};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::Duration;

    /// An instant, in milliseconds: a Thursday in 2026.
    const T0: i64 = 1_790_000_000_000;

    fn store() -> ApiKeyStore {
        ApiKeyStore::with_backend(BCS_KEY, Box::new(MemoryBackend::default()))
    }

    fn answer(status: u16, body: &str) -> Raw {
        Raw {
            status,
            body: body.to_owned(),
            set_cookies: Vec::new(),
        }
    }

    fn granted(access: &str, refresh: &str, expires_in: i64) -> Raw {
        answer(
            200,
            &format!(
                r#"{{"access_token":"{access}","expires_in":{expires_in},"refresh_expires_in":7776000,"refresh_token":"{refresh}","token_type":"bearer"}}"#
            ),
        )
    }

    fn refused(what: &str) -> Raw {
        answer(
            400,
            &format!(r#"{{"error":"{what}","error_description":"test"}}"#),
        )
    }

    fn no_requests() -> impl Fn(&str) -> Result<Raw, http::Error> + Sync {
        |_: &str| panic!("no request was expected")
    }

    fn nothing_in_the_environment(_: &str) -> Option<String> {
        None
    }

    #[test]
    fn the_endpoint_and_form_are_the_documented_ones() {
        assert_eq!(
            TOKEN_URL,
            "https://be.broker.ru/trade-api-keycloak/realms/tradeapi/protocol/openid-connect/token"
        );
        assert_eq!(
            form(CLIENT_ID_READ, "eyJhbGciOi.eyJzdWIiOi.S1_gnat~ure"),
            "grant_type=refresh_token&client_id=trade-api-read&refresh_token=eyJhbGciOi.eyJzdWIiOi.S1_gnat~ure"
        );
        // A token with characters a form cannot take as they are is encoded: the secret never
        // changes the shape of the body.
        assert_eq!(
            form("c l&d", "a+b%c=d"),
            "grant_type=refresh_token&client_id=c+l%26d&refresh_token=a%2Bb%25c%3Dd"
        );
    }

    #[test]
    fn a_saved_secret_is_the_raw_token_or_the_json_the_first_exchange_made() {
        let raw = SavedTokens::parse("  raw-refresh-token \n").expect("a token");
        assert_eq!(raw.refresh, "raw-refresh-token");
        assert_eq!(raw.access_for(T0), None);
        assert_eq!(
            raw.encode(),
            r#"{"v":1,"refresh":"raw-refresh-token"}"#,
            "nothing fetched yet"
        );
        assert_eq!(
            SavedTokens::parse(&raw.encode())
                .expect("its own JSON")
                .refresh,
            "raw-refresh-token"
        );

        let full = SavedTokens {
            v: FORMAT_VERSION,
            refresh: "refresh-1".to_owned(),
            access: Some("access-1".to_owned()),
            expires_at_ms: Some(T0 + 60_000),
            client_id: Some(CLIENT_ID_READ.to_owned()),
        };
        assert_eq!(
            full.encode(),
            r#"{"v":1,"refresh":"refresh-1","access":"access-1","expires_at_ms":1790000060000,"client_id":"trade-api-read"}"#
        );
        assert_eq!(
            SavedTokens::parse(&full.encode()).expect("its own JSON"),
            full
        );

        // A secret that is JSON but not this record is still the token the user pasted.
        assert_eq!(
            SavedTokens::parse(r#"{"other":1}"#)
                .expect("a token")
                .refresh,
            r#"{"other":1}"#
        );
        assert!(SavedTokens::parse("   ").is_none());
    }

    #[test]
    fn an_access_token_is_used_while_it_has_five_minutes_left() {
        let saved = SavedTokens {
            v: FORMAT_VERSION,
            refresh: "refresh".to_owned(),
            access: Some("access".to_owned()),
            expires_at_ms: Some(T0),
            client_id: None,
        };
        assert_eq!(saved.access_for(T0 - 1), Some("access"));
        assert_eq!(saved.access_for(T0), None, "time to fetch another");
        let no_access = SavedTokens {
            access: None,
            ..saved.clone()
        };
        assert_eq!(no_access.access_for(T0 - 1), None);
        let blank = SavedTokens {
            access: Some("  ".to_owned()),
            ..saved
        };
        assert_eq!(blank.access_for(T0 - 1), None);
    }

    #[test]
    fn a_printed_token_record_holds_no_token() {
        let saved = SavedTokens {
            v: FORMAT_VERSION,
            refresh: "s3cr3t-refresh".to_owned(),
            access: Some("s3cr3t-access".to_owned()),
            expires_at_ms: Some(T0),
            client_id: Some(CLIENT_ID_READ.to_owned()),
        };
        let printed = format!("{saved:?} {saved:#?}");
        assert!(!printed.contains("s3cr3t"), "{printed}");
    }

    #[test]
    fn no_token_anywhere_is_a_missing_key_and_asks_nothing() {
        let store = store();
        let tokens = Tokens::over(&store);
        let error = tokens
            .access_at(T0, &nothing_in_the_environment, &no_requests())
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::MissingKey);
        assert_eq!(error.missing_key(), Some(DataSource::Bcs));
        assert!(!store.is_configured());
    }

    #[test]
    fn a_raw_token_is_exchanged_and_the_rotation_is_saved() {
        let store = store();
        store.save("raw-refresh").unwrap();
        let tokens = Tokens::over(&store);
        let seen = Mutex::new(Vec::new());
        let exchange = |body: &str| {
            seen.lock().unwrap().push(body.to_owned());
            Ok(granted("access-1", "refresh-1", 86_400))
        };
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &exchange)
                .unwrap(),
            "access-1"
        );
        assert_eq!(
            *seen.lock().unwrap(),
            ["grant_type=refresh_token&client_id=trade-api-read&refresh_token=raw-refresh"]
        );
        let saved = SavedTokens::parse(&store.api_key().unwrap()).unwrap();
        assert_eq!(saved.refresh, "refresh-1", "the rotated token is kept");
        assert_eq!(saved.access.as_deref(), Some("access-1"));
        assert_eq!(
            saved.expires_at_ms,
            Some(T0 + 86_100_000),
            "five minutes before the hour BCS gave"
        );
        assert_eq!(saved.client_id.as_deref(), Some(CLIENT_ID_READ));

        // A minute later, and in another chart: the held access token, no request.
        assert_eq!(
            tokens
                .access_at(T0 + 60_000, &nothing_in_the_environment, &exchange)
                .unwrap(),
            "access-1"
        );
        assert_eq!(seen.lock().unwrap().len(), 1);

        // Forgetting the held access token is not forgetting the saved one: the item holds a good
        // one still, so nothing is asked.
        tokens.forget();
        let before = seen.lock().unwrap().len();
        assert_eq!(
            tokens
                .access_at(T0 + 120_000, &nothing_in_the_environment, &exchange)
                .unwrap(),
            "access-1"
        );
        assert_eq!(seen.lock().unwrap().len(), before);

        // Removed in Settings: what is held stops being handed out, though it has not expired.
        store.remove().unwrap();
        assert_eq!(
            tokens
                .access_at(T0 + 180_000, &nothing_in_the_environment, &no_requests())
                .unwrap_err()
                .kind,
            ErrorKind::MissingKey
        );
    }

    #[test]
    fn a_saved_access_token_is_kept_across_a_restart_without_a_request() {
        let store = store();
        let saved = SavedTokens {
            v: FORMAT_VERSION,
            refresh: "refresh-1".to_owned(),
            access: Some("access-1".to_owned()),
            expires_at_ms: Some(T0 + 3_600_000),
            client_id: Some(CLIENT_ID_READ.to_owned()),
        };
        store.save(&saved.encode()).unwrap();
        let tokens = Tokens::over(&store);
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &no_requests())
                .unwrap(),
            "access-1"
        );
    }

    #[test]
    fn a_token_of_the_write_client_is_tried_once_when_read_is_refused() {
        let store = store();
        store.save("raw-refresh").unwrap();
        let tokens = Tokens::over(&store);
        let seen = Mutex::new(Vec::new());
        let exchange = |body: &str| {
            seen.lock().unwrap().push(body.to_owned());
            if body.contains("client_id=trade-api-read") {
                Ok(refused(INVALID_GRANT))
            } else {
                Ok(granted("access-w", "refresh-w", 86_400))
            }
        };
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &exchange)
                .unwrap(),
            "access-w"
        );
        let forms = seen.lock().unwrap();
        assert_eq!(forms.len(), 2, "one attempt for each client");
        assert!(forms[0].contains("client_id=trade-api-read"));
        assert!(forms[1].contains("client_id=trade-api-write"));
        assert!(forms[1].ends_with("refresh_token=raw-refresh"));
        let saved = SavedTokens::parse(&store.api_key().unwrap()).unwrap();
        assert_eq!(saved.client_id.as_deref(), Some(CLIENT_ID_WRITE));
        assert_eq!(
            saved.refresh, "refresh-w",
            "the rotation is the write one's"
        );
    }

    #[test]
    fn a_token_already_known_to_be_write_is_not_tried_as_read() {
        let store = store();
        let saved = SavedTokens {
            v: FORMAT_VERSION,
            refresh: "refresh-w".to_owned(),
            access: None,
            expires_at_ms: None,
            client_id: Some(CLIENT_ID_WRITE.to_owned()),
        };
        store.save(&saved.encode()).unwrap();
        let tokens = Tokens::over(&store);
        let seen = Mutex::new(Vec::new());
        let exchange = |body: &str| {
            seen.lock().unwrap().push(body.to_owned());
            Ok(refused(UNAUTHORIZED_CLIENT))
        };
        let error = tokens
            .access_at(T0, &nothing_in_the_environment, &exchange)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unauthorized);
        assert_eq!(seen.lock().unwrap().len(), 1);
        assert_eq!(
            store.api_key().as_deref(),
            Some(saved.encode().as_str()),
            "a refused token is not rewritten"
        );
    }

    #[test]
    fn a_refused_token_says_unauthorized_and_changes_nothing() {
        let store = store();
        store.save("rawn").unwrap();
        let tokens = Tokens::over(&store);
        let exchange = |_: &str| Ok(refused(INVALID_GRANT));
        let error = tokens
            .access_at(T0, &nothing_in_the_environment, &exchange)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unauthorized);
        assert_eq!(store.api_key().as_deref(), Some("rawn"));
    }

    #[test]
    fn a_busy_host_a_failed_connection_and_a_bad_answer_each_say_what_happened() {
        let store = store();
        store.save("raw").unwrap();
        let tokens = Tokens::over(&store);
        let busy = |_: &str| Ok(answer(429, ""));
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &busy)
                .unwrap_err()
                .kind,
            ErrorKind::RateLimited
        );
        let offline = |_: &str| Err(http::Error::Network("timed out".to_owned()));
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &offline)
                .unwrap_err()
                .kind,
            ErrorKind::Transport(degenview_market::ports::http::Error::Network(
                "timed out".to_owned()
            ))
        );
        let broken = |_: &str| Ok(answer(503, ""));
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &broken)
                .unwrap_err()
                .kind,
            ErrorKind::Transport(degenview_market::ports::http::Error::Status(503))
        );
        let unreadable = |_: &str| Ok(answer(200, "not json"));
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &unreadable)
                .unwrap_err()
                .kind,
            ErrorKind::Malformed("the token answer is not JSON".to_owned())
        );
        let no_access = |_: &str| Ok(answer(200, r#"{"expires_in":86400}"#));
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &no_access)
                .unwrap_err()
                .kind,
            ErrorKind::Malformed("the token answer holds no access token".to_owned())
        );
    }

    #[test]
    fn a_token_from_the_environment_is_used_and_not_written_down() {
        let store = store();
        let tokens = Tokens::over(&store);
        let env = |name: &str| (name == BCS_REFRESH_TOKEN_ENV).then(|| " env-refresh ".to_owned());
        let seen = Mutex::new(Vec::new());
        let exchange = |body: &str| {
            seen.lock().unwrap().push(body.to_owned());
            Ok(granted("access-e", "refresh-e", 86_400))
        };
        assert_eq!(tokens.access_at(T0, &env, &exchange).unwrap(), "access-e");
        assert_eq!(
            *seen.lock().unwrap(),
            ["grant_type=refresh_token&client_id=trade-api-read&refresh_token=env-refresh"]
        );
        assert!(!store.is_configured(), "the environment is not the item");
        assert_eq!(store.api_key(), None);
    }

    #[test]
    fn six_charts_asking_at_once_are_one_exchange() {
        let store = store();
        store.save("raw").unwrap();
        let tokens = Tokens::over(&store);
        let calls = AtomicUsize::new(0);
        let exchange = |_: &str| {
            calls.fetch_add(1, Ordering::SeqCst);
            std::thread::sleep(Duration::from_millis(30));
            Ok(granted("access", "refresh", 86_400))
        };
        std::thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    assert_eq!(
                        tokens
                            .access_at(T0, &nothing_in_the_environment, &exchange)
                            .unwrap(),
                        "access"
                    );
                });
            }
        });
        assert_eq!(calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn a_token_saved_while_the_exchange_ran_is_not_overwritten() {
        let store = store();
        store.save("old-refresh").unwrap();
        let tokens = Tokens::over(&store);
        // The user pastes a new token in Settings while the exchange of the old one is in flight.
        let exchange = |_: &str| {
            store.save("new-refresh").unwrap();
            Ok(granted("old-access", "old-rotated", 86_400))
        };
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &exchange)
                .unwrap(),
            "old-access"
        );
        assert_eq!(
            store.api_key().as_deref(),
            Some("new-refresh"),
            "the token the user saved is the one kept"
        );
        // And it is the one the next request uses: the old answer was not held.
        let seen = Mutex::new(Vec::new());
        let fresh = |body: &str| {
            seen.lock().unwrap().push(body.to_owned());
            Ok(granted("new-access", "new-rotated", 86_400))
        };
        assert_eq!(
            tokens
                .access_at(T0 + 1_000, &nothing_in_the_environment, &fresh)
                .unwrap(),
            "new-access"
        );
        assert!(
            seen.lock().unwrap()[0].ends_with("refresh_token=new-refresh"),
            "the new token was exchanged"
        );
    }

    /// The live exchange, off unless asked for: it needs a token in `DEGENVIEW_BCS_REFRESH_TOKEN`
    /// and asks BCS for an access token (read-only: a token exchange only).
    #[test]
    #[ignore = "a live request to BCS; needs DEGENVIEW_BCS_REFRESH_TOKEN"]
    fn a_live_refresh_answers_an_access_token() {
        let Ok(raw) = std::env::var(BCS_REFRESH_TOKEN_ENV) else {
            return;
        };
        let store = store();
        store.save(&raw).unwrap();
        let tokens = Tokens::over(&store);
        let access = tokens
            .access_at(now_ms(), &nothing_in_the_environment, &net_exchange)
            .expect("the token was exchanged");
        assert!(!access.is_empty());
        // The rotation stays in this test's memory: whatever the environment holds is unchanged.
        let saved = SavedTokens::parse(&store.api_key().unwrap()).unwrap();
        assert!(saved.expires_at_ms.is_some());
    }
}
