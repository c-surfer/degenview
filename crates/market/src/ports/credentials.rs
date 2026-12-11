//! The keys a venue signs its requests with: the ones the user saved in Settings, else the
//! environment, as `service::keychain::api_keys` decides. A venue asks once per answer and passes
//! what it was given down, so the pages of one history are all signed by one login.

use crate::error::{ErrorKind, ProviderError};
use degenview_market_core::DataSource;
use degenview_market_core::market::oanda::OandaCredentials;

pub trait Credentials: Send + Sync {
    /// Alpaca's key id and secret.
    fn alpaca(&self) -> Option<(String, String)>;

    /// Oanda's account, access token and the environment they belong to.
    fn oanda(&self) -> Option<OandaCredentials>;

    /// CoinMarketCap's API key. Its public endpoints answer without one, at lower limits.
    fn cmc(&self) -> Option<String>;

    /// Tiingo's API token.
    fn tiingo(&self) -> Option<String>;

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
}
