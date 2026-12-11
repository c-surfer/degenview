//! The keys a venue signs its requests with: the ones the user saved in Settings, else the
//! environment, as `service::keychain::api_keys` decides. A venue asks once per answer and passes
//! what it was given down, so the pages of one history are all signed by one login.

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
    /// here.
    fn bcs(&self) -> Option<String>;
}
