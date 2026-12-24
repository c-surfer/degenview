//! The keys a venue signs its requests with: the ones the user saved in Settings, else the
//! environment, as `service::keychain::api_keys` decides. A venue asks once per answer and passes
//! what it was given down, so the pages of one history are all signed by one login.

use crate::error::{ErrorKind, ProviderError};
use degenview_market_core::DataSource;
use degenview_market_core::market::oanda::OandaCredentials;

/// How a request to Alpaca proves whose account it is: the key id and secret the user pasted in
/// Settings, or the token Alpaca's sign-in gave DegenView. Alpaca takes either on every API it
/// serves here, so a venue builds the headers from this and never asks which one it holds.
#[derive(Clone, PartialEq, Eq)]
pub enum AlpacaAuth {
    Keys {
        key_id: String,
        secret: String,
    },
    /// `Authorization`'s value, `Bearer` and the token, kept whole so a header can borrow it.
    Token {
        bearer: String,
    },
}

impl AlpacaAuth {
    /// A key id and secret, as typed (spaces around either are not part of it).
    pub fn keys(key_id: &str, secret: &str) -> Self {
        Self::Keys {
            key_id: key_id.trim().to_owned(),
            secret: secret.trim().to_owned(),
        }
    }

    /// A token from Alpaca's sign-in.
    pub fn token(access_token: &str) -> Self {
        Self::Token {
            bearer: format!("Bearer {}", access_token.trim()),
        }
    }

    /// The headers that sign a request.
    pub fn headers(&self) -> Vec<(&str, &str)> {
        match self {
            Self::Keys { key_id, secret } => {
                vec![("APCA-API-KEY-ID", key_id), ("APCA-API-SECRET-KEY", secret)]
            }
            Self::Token { bearer } => vec![("Authorization", bearer)],
        }
    }
}

/// Names the kind and leaves the secret out.
impl std::fmt::Debug for AlpacaAuth {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keys { .. } => f.write_str("AlpacaAuth::Keys(<redacted>)"),
            Self::Token { .. } => f.write_str("AlpacaAuth::Token(<redacted>)"),
        }
    }
}

pub trait Credentials: Send + Sync {
    /// What signs a request to Alpaca: the saved sign-in, else the saved keys.
    fn alpaca(&self) -> Option<AlpacaAuth>;

    /// Whether Alpaca's keys are saved, as far as the app knows without reading the secret. The
    /// app answers from an atomic, because a quote engine asks this when it starts; a credential
    /// store with nothing to hide may answer from [`Self::alpaca`].
    fn alpaca_configured(&self) -> bool {
        self.alpaca().is_some()
    }

    /// A number that changes when the saved Alpaca login is saved, replaced or removed (see
    /// `QuoteStream::login_stamp`). Atomics only. A credential store that never changes under the
    /// app keeps the default.
    fn alpaca_login_stamp(&self) -> u64 {
        0
    }

    /// Oanda's account, access token and the environment they belong to.
    fn oanda(&self) -> Option<OandaCredentials>;

    /// CoinMarketCap's API key. Its public endpoints answer without one, at lower limits.
    fn cmc(&self) -> Option<String>;

    /// Tiingo's API token.
    fn tiingo(&self) -> Option<String>;

    /// Twelve Data's API key.
    fn twelvedata(&self) -> Option<String>;

    /// BCS Trade API's access token. The user saves the refresh token; the app exchanges it for an
    /// access token (24 hours), keeps the rotated refresh token and hands the current access token
    /// here. The failure is the venue's own: a refresh BCS refused is `Unauthorized`, not a
    /// missing key, and the chart says so.
    fn bcs(&self) -> Result<String, ProviderError> {
        Err(ProviderError::new(DataSource::Bcs, ErrorKind::MissingKey))
    }

    /// Whether a BCS token is set at all, without exchanging it: a cheap question for a gate that
    /// must not wait on a network round (opening the market-data socket). A token that turns out
    /// to be dead still answers `true` here; [`Self::bcs`] is where its refusal is said.
    fn has_bcs(&self) -> bool {
        false
    }

    /// Bitpanda Fusion's API key.
    fn bitpanda(&self) -> Option<String>;
}
