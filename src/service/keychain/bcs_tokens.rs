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

/// The lifetime taken when the answer names none (or names a nonsense one): an hour, the shortest
/// lifetime BCS is documented to give, so a missing `expires_in` never means "exchange on every
/// request".
const DEFAULT_LIFETIME_SECS: i64 = 60 * 60;

/// The shortest span an access token is used for, even when the answer says it lives under
/// [`RENEW_BEFORE_SECS`]: the answer is still worth keeping for a moment rather than exchanged
/// again on the next request.
const SHORTEST_USE_SECS: i64 = 60;

/// How long a dead refresh token is remembered as dead: a chart's refresh and six charts' first
/// requests then cost one exchange, not one each. A token saved in Settings changes the item's
/// revision, which drops it at once.
const REFUSED_FOR_MS: i64 = 30 * 1000;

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
    /// Seconds the access token lives (86400 at BCS). Some answers write it as a string, and a
    /// missing one is no reason to throw the rotation away.
    #[serde(default, deserialize_with = "number_or_string")]
    expires_in: i64,
    /// The rotated refresh token: the one to keep.
    #[serde(default)]
    refresh_token: Option<String>,
}

/// `expires_in` as a number, or as a number written in quotes (`"86400"`, which Keycloak has been
/// seen to answer). Anything else is zero, and the token then gets [`DEFAULT_LIFETIME_SECS`].
fn number_or_string<'de, D>(deserializer: D) -> Result<i64, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum NumberOrString {
        Number(i64),
        Text(String),
    }
    Ok(match Option::<NumberOrString>::deserialize(deserializer)? {
        Some(NumberOrString::Number(seconds)) => seconds,
        Some(NumberOrString::Text(text)) => text.trim().parse().unwrap_or(0),
        None => 0,
    })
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

/// Forgets the access token held in memory (not the item), so the next request reads the item
/// again and, if that has to be exchanged, asks BCS: what Settings does after the token is
/// replaced or removed, and what Test Connection does so it always asks rather than repeating a
/// refusal remembered from a moment ago. The item itself is untouched.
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
    held: Mutex<Held>,
    /// Held across the whole exchange: six charts that ask at once wait for one network round and
    /// then find the answer, instead of sending six exchanges (of which five would rotate the
    /// refresh token the others are using).
    flight: Mutex<()>,
}

#[derive(Default)]
struct Held {
    /// The access token last handed out.
    access: Option<Cached>,
    /// The rotation an exchange answered but the item could not take (a locked Keychain): it is
    /// the only copy of a refresh token that replaced the one the item still holds, so it is kept
    /// here and written again before the next exchange — losing it would cost the user a new
    /// token in their account.
    pending: Option<Pending>,
    /// A refusal that will not change by asking again at once (a dead refresh token), so a
    /// chart's retry and six charts' first requests cost one exchange, not one each.
    refused: Option<Refused>,
}

struct Cached {
    access: String,
    expires_at_ms: i64,
    /// The store's revision when this was minted: a save or a removal since then means the token
    /// behind it is another one, so this must not be handed out.
    revision: u64,
}

/// A rotated refresh token the item did not take, with the item's revision when it was answered:
/// a save or a removal since then means the item holds another token, and this one is stale.
struct Pending {
    tokens: SavedTokens,
    revision: u64,
}

struct Refused {
    error: ProviderError,
    until_ms: i64,
    revision: u64,
}

impl<'a> Tokens<'a> {
    fn over(store: &'a ApiKeyStore) -> Self {
        Self {
            store,
            held: Mutex::new(Held::default()),
            flight: Mutex::new(()),
        }
    }

    fn forget(&self) {
        let mut held = lock(&self.held);
        held.access = None;
        held.refused = None;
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
        if let Some(error) = self.refusal(now_ms) {
            return Err(error);
        }
        let _flight = lock(&self.flight);
        // The one that held the lock may have just refreshed or been refused: its answer is this
        // one's.
        if let Some(access) = self.cached_access(now_ms) {
            return Ok(access);
        }
        if let Some(error) = self.refusal(now_ms) {
            return Err(error);
        }
        let (saved, mut secret, from_keychain) = self.secret(env)?;
        let mut saved = saved;
        if from_keychain
            && let Some(pending) = self.take_pending()
            && self.store.api_key().as_deref() == Some(secret.as_str())
        {
            // The rotation the item could not take when it was answered: write it now, and
            // exchange it rather than the token it replaced — which the exchange may already have
            // invalidated. A token the user saved since is theirs, and none of this applies.
            match self.store.save(&pending.encode()) {
                Ok(()) => {
                    secret = pending.encode();
                    self.drop_pending();
                }
                Err(_) => self.keep_pending(&pending),
            }
            saved = pending;
        }
        if let Some(access) = saved.access_for(now_ms) {
            let access = access.to_owned();
            self.remember(&access, saved.expires_at_ms.unwrap_or(now_ms));
            return Ok(access);
        }
        let (refreshed, access) = match refresh(&saved, now_ms, exchange) {
            Ok(answer) => answer,
            Err(error) => {
                if error.kind == ErrorKind::Unauthorized {
                    self.refuse(&error, now_ms);
                }
                return Err(error);
            }
        };
        if from_keychain {
            // A token the user saved while this exchange ran is theirs: it is not overwritten
            // with an answer about the one they replaced. It is handed out, and not kept, so the
            // next request reads what they saved.
            if self.store.api_key().as_deref() == Some(secret.as_str()) {
                let expires_at_ms = refreshed.expires_at_ms.unwrap_or(now_ms);
                // A Keychain that refuses the write (locked) must not stop this chart: the access
                // token works, and the rotation waits in memory to be written before the next
                // exchange.
                match self.store.save(&refreshed.encode()) {
                    Ok(()) => self.drop_pending(),
                    Err(_) => self.keep_pending(&refreshed),
                }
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
        let mut held = lock(&self.held);
        match held.access.as_ref() {
            Some(cached) if cached.revision == revision && cached.expires_at_ms > now_ms => {
                Some(cached.access.clone())
            }
            Some(_) => {
                held.access = None;
                None
            }
            None => None,
        }
    }

    fn remember(&self, access: &str, expires_at_ms: i64) {
        lock(&self.held).access = Some(Cached {
            access: access.to_owned(),
            expires_at_ms,
            revision: self.store.stamp().revision,
        });
    }

    /// The refusal of this item's exchange, while it is still worth repeating without asking:
    /// another token saved since then (another revision) is one nobody has asked about.
    fn refusal(&self, now_ms: i64) -> Option<ProviderError> {
        let revision = self.store.stamp().revision;
        let mut held = lock(&self.held);
        match held.refused.as_ref() {
            Some(refused) if refused.revision == revision && refused.until_ms > now_ms => {
                Some(refused.error.clone())
            }
            Some(_) => {
                held.refused = None;
                None
            }
            None => None,
        }
    }

    fn refuse(&self, error: &ProviderError, now_ms: i64) {
        lock(&self.held).refused = Some(Refused {
            error: error.clone(),
            until_ms: now_ms.saturating_add(REFUSED_FOR_MS),
            revision: self.store.stamp().revision,
        });
    }

    /// The rotation kept from an exchange the item could not take, while it belongs to the item's
    /// present token.
    fn take_pending(&self) -> Option<SavedTokens> {
        let revision = self.store.stamp().revision;
        let mut held = lock(&self.held);
        match held.pending.as_ref() {
            Some(pending) if pending.revision == revision => Some(pending.tokens.clone()),
            Some(_) => {
                held.pending = None;
                None
            }
            None => None,
        }
    }

    fn keep_pending(&self, tokens: &SavedTokens) {
        lock(&self.held).pending = Some(Pending {
            tokens: tokens.clone(),
            revision: self.store.stamp().revision,
        });
    }

    fn drop_pending(&self) {
        lock(&self.held).pending = None;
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
                lifetime_secs(answered.expires_in)
                    .saturating_sub(RENEW_BEFORE_SECS)
                    .max(SHORTEST_USE_SECS)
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
            // Only a refusal that names the token's type being wrong is worth the other client:
            // Keycloak names `invalid_grant` or `unauthorized_client` for that. An empty or other
            // answer is the token itself being refused, and a second exchange would only rotate it
            // again for nothing.
            let another_client = matches!(refusal.as_str(), INVALID_GRANT | UNAUTHORIZED_CLIENT);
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
    rate_limit::bcs().count(1);
    http::post_form_raw(
        TOKEN_URL,
        &[("Accept", "application/json")],
        form,
        BODY_LIMIT,
    )
}

/// The number of seconds an access token is taken to live: what the answer said, or
/// [`DEFAULT_LIFETIME_SECS`] when it said nothing usable.
fn lifetime_secs(expires_in: i64) -> i64 {
    if expires_in > 0 {
        expires_in
    } else {
        DEFAULT_LIFETIME_SECS
    }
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
        granted_json(access, refresh, &expires_in.to_string())
    }

    /// An answer whose `expires_in` is written as given, so a test can send a string or none.
    fn granted_json(access: &str, refresh: &str, expires_in: &str) -> Raw {
        answer(
            200,
            &format!(
                r#"{{"access_token":"{access}","expires_in":{expires_in},"refresh_expires_in":7776000,"refresh_token":"{refresh}","token_type":"bearer"}}"#
            ),
        )
    }

    /// A Keychain backend that can be told to refuse writes, as a locked one does: the item keeps
    /// what it held.
    struct Flaky {
        memory: std::sync::Arc<MemoryBackend>,
        refuse: std::sync::Arc<std::sync::atomic::AtomicBool>,
    }

    impl crate::service::keychain::api_keys::KeyBackend for Flaky {
        fn read(
            &self,
            scope: crate::service::keychain::webhook_secrets::Scope,
            account: &str,
        ) -> Option<String> {
            self.memory.read(scope, account)
        }

        fn exists(
            &self,
            scope: crate::service::keychain::webhook_secrets::Scope,
            account: &str,
        ) -> bool {
            self.memory.exists(scope, account)
        }

        fn write(
            &self,
            scope: crate::service::keychain::webhook_secrets::Scope,
            account: &str,
            value: &str,
        ) -> Result<(), crate::service::webhook::delivery::SecretStoreError> {
            if self.refuse.load(Ordering::SeqCst) {
                return Err(crate::service::webhook::delivery::SecretStoreError(
                    "locked".to_owned(),
                ));
            }
            self.memory.write(scope, account, value)
        }

        fn delete(
            &self,
            scope: crate::service::keychain::webhook_secrets::Scope,
            account: &str,
        ) -> Result<(), crate::service::webhook::delivery::SecretStoreError> {
            self.memory.delete(scope, account)
        }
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

    #[test]
    fn an_answer_without_a_usable_expiry_is_still_kept_for_a_while() {
        for (expires, expected_lifetime_ms) in [("0", 3_300_000), ("null", 3_300_000)] {
            let store = store();
            store.save("raw").unwrap();
            let tokens = Tokens::over(&store);
            let calls = AtomicUsize::new(0);
            let exchange = |_: &str| {
                calls.fetch_add(1, Ordering::SeqCst);
                Ok(granted_json("access", "refresh", expires))
            };
            assert_eq!(
                tokens
                    .access_at(T0, &nothing_in_the_environment, &exchange)
                    .unwrap(),
                "access"
            );
            // A second call a second later is the held token, not another exchange: an answer
            // that names no lifetime must not mean "exchange on every request".
            assert_eq!(
                tokens
                    .access_at(T0 + 1_000, &nothing_in_the_environment, &exchange)
                    .unwrap(),
                "access"
            );
            assert_eq!(calls.load(Ordering::SeqCst), 1, "{expires}");
            let saved = SavedTokens::parse(&store.api_key().unwrap()).unwrap();
            assert_eq!(
                saved.expires_at_ms,
                Some(T0 + expected_lifetime_ms),
                "{expires}"
            );
        }
    }

    #[test]
    fn an_expiry_written_as_a_string_is_read() {
        let store = store();
        store.save("raw").unwrap();
        let tokens = Tokens::over(&store);
        let exchange = |_: &str| Ok(granted_json("access-s", "refresh-s", "\"86400\""));
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &exchange)
                .unwrap(),
            "access-s"
        );
        let saved = SavedTokens::parse(&store.api_key().unwrap()).unwrap();
        assert_eq!(saved.expires_at_ms, Some(T0 + 86_100_000));
        assert_eq!(
            saved.refresh, "refresh-s",
            "the rotation is not thrown away"
        );
    }

    #[test]
    fn a_refusal_that_names_nothing_is_taken_as_the_token_s_own() {
        let store = store();
        store.save("raw").unwrap();
        let tokens = Tokens::over(&store);
        let calls = AtomicUsize::new(0);
        let bare = |_: &str| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(answer(400, ""))
        };
        let error = tokens
            .access_at(T0, &nothing_in_the_environment, &bare)
            .unwrap_err();
        assert_eq!(error.kind, ErrorKind::Unauthorized);
        assert_eq!(
            calls.load(Ordering::SeqCst),
            1,
            "no second exchange for an answer that names no other client"
        );
    }

    #[test]
    fn a_dead_token_is_remembered_for_a_moment_so_a_burst_is_one_exchange() {
        let store = store();
        store.save("dead").unwrap();
        let tokens = Tokens::over(&store);
        let calls = AtomicUsize::new(0);
        let dead = |_: &str| {
            calls.fetch_add(1, Ordering::SeqCst);
            Ok(refused(INVALID_GRANT))
        };
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &dead)
                .unwrap_err()
                .kind,
            ErrorKind::Unauthorized
        );
        assert_eq!(calls.load(Ordering::SeqCst), 2, "read, then write");
        // The charts that ask next get the same answer without another exchange.
        for offset in [1_000, 2_000, 29_000] {
            assert_eq!(
                tokens
                    .access_at(T0 + offset, &nothing_in_the_environment, &dead)
                    .unwrap_err()
                    .kind,
                ErrorKind::Unauthorized
            );
        }
        assert_eq!(
            calls.load(Ordering::SeqCst),
            2,
            "a burst costs one exchange"
        );
        // Test Connection forgets it, so it asks BCS rather than repeating an answer.
        tokens.forget();
        assert_eq!(
            tokens
                .access_at(T0 + 30_000, &nothing_in_the_environment, &dead)
                .unwrap_err()
                .kind,
            ErrorKind::Unauthorized
        );
        assert_eq!(calls.load(Ordering::SeqCst), 4, "asked again");
        // And a minute later, the remembered refusal has run out.
        assert_eq!(
            tokens
                .access_at(T0 + 61_000, &nothing_in_the_environment, &dead)
                .unwrap_err()
                .kind,
            ErrorKind::Unauthorized
        );
        assert_eq!(calls.load(Ordering::SeqCst), 6);
    }

    #[test]
    fn a_rotation_the_keychain_could_not_take_is_written_before_the_next_exchange() {
        let memory = std::sync::Arc::new(MemoryBackend::default());
        let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let store = ApiKeyStore::with_backend(
            BCS_KEY,
            Box::new(Flaky {
                memory,
                refuse: refuse.clone(),
            }),
        );
        store.save("old-refresh").unwrap();
        let tokens = Tokens::over(&store);
        let seen = Mutex::new(Vec::new());
        let first = |body: &str| {
            seen.lock().unwrap().push(body.to_owned());
            Ok(granted("access-1", "rotated-1", 86_400))
        };
        // The Keychain is locked when the rotation would be written.
        refuse.store(true, Ordering::SeqCst);
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &first)
                .unwrap(),
            "access-1"
        );
        assert_eq!(
            store.api_key().as_deref(),
            Some("old-refresh"),
            "nothing was written"
        );

        // The Keychain is open again. The item still holds the token whose exchange rotated: the
        // rotation is written first, and then exchanged — never the old one, which may be dead.
        refuse.store(false, Ordering::SeqCst);
        tokens.forget();
        let second = |body: &str| {
            seen.lock().unwrap().push(body.to_owned());
            Ok(granted("access-2", "rotated-2", 86_400))
        };
        let later = T0 + 86_200_000;
        assert_eq!(
            tokens
                .access_at(later, &nothing_in_the_environment, &second)
                .unwrap(),
            "access-2"
        );
        let forms = seen.lock().unwrap();
        assert_eq!(forms.len(), 2);
        assert!(
            forms[1].ends_with("refresh_token=rotated-1"),
            "the kept rotation is the one exchanged: {}",
            forms[1]
        );
        assert!(!forms[1].contains("old-refresh"));
        let saved = SavedTokens::parse(&store.api_key().unwrap()).unwrap();
        assert_eq!(saved.refresh, "rotated-2");
        assert_eq!(saved.access.as_deref(), Some("access-2"));
    }

    #[test]
    fn a_kept_rotation_is_not_used_for_a_token_the_user_saved_since() {
        let memory = std::sync::Arc::new(MemoryBackend::default());
        let refuse = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let store = ApiKeyStore::with_backend(
            BCS_KEY,
            Box::new(Flaky {
                memory,
                refuse: refuse.clone(),
            }),
        );
        store.save("old-refresh").unwrap();
        let tokens = Tokens::over(&store);
        refuse.store(true, Ordering::SeqCst);
        assert_eq!(
            tokens
                .access_at(T0, &nothing_in_the_environment, &|_: &str| Ok(granted(
                    "access-1",
                    "rotated-1",
                    86_400
                )))
                .unwrap(),
            "access-1"
        );
        // The user pastes a new token in Settings while the old rotation waits.
        refuse.store(false, Ordering::SeqCst);
        store.save("user-new").unwrap();
        tokens.forget();
        let seen = Mutex::new(Vec::new());
        let next = |body: &str| {
            seen.lock().unwrap().push(body.to_owned());
            Ok(granted("access-2", "rotated-2", 86_400))
        };
        assert_eq!(
            tokens
                .access_at(T0 + 86_200_000, &nothing_in_the_environment, &next)
                .unwrap(),
            "access-2"
        );
        let forms = seen.lock().unwrap();
        assert!(forms[0].ends_with("refresh_token=user-new"), "{}", forms[0]);
        assert!(!forms[0].contains("rotated-1"));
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
