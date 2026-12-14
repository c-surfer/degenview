use crate::service::keychain::api_keys::{
    self, AlpacaCredentialsStore, AlpacaSignInStore, ApiKeyStore, OandaCredentialsStore,
};
use degenview_market::error::ProviderError;
use degenview_market::ports::credentials::{AlpacaAuth, Credentials};
use degenview_market_core::market::oanda::OandaCredentials;

/// The login saved in Settings (the Keychain, or memory when it is turned off; Alpaca's sign-in
/// or its keys), else the environment: `service::keychain::api_keys` holds the rules and the
/// order. Each venue is asked of its own store.
pub struct KeychainCredentials<'a> {
    alpaca: &'a AlpacaCredentialsStore,
    alpaca_sign_in: &'a AlpacaSignInStore,
    oanda: &'a OandaCredentialsStore,
    cmc: &'a ApiKeyStore,
    tiingo: &'a ApiKeyStore,
    env: fn(&str) -> Option<String>,
}

impl KeychainCredentials<'static> {
    /// The app's stores and its process environment.
    pub fn app() -> Self {
        Self::over(
            AlpacaCredentialsStore::shared(),
            AlpacaSignInStore::shared(),
            OandaCredentialsStore::shared(),
            ApiKeyStore::cmc(),
            ApiKeyStore::tiingo(),
            |name| std::env::var(name).ok(),
        )
    }
}

impl<'a> KeychainCredentials<'a> {
    pub fn over(
        alpaca: &'a AlpacaCredentialsStore,
        alpaca_sign_in: &'a AlpacaSignInStore,
        oanda: &'a OandaCredentialsStore,
        cmc: &'a ApiKeyStore,
        tiingo: &'a ApiKeyStore,
        env: fn(&str) -> Option<String>,
    ) -> Self {
        Self {
            alpaca,
            alpaca_sign_in,
            oanda,
            cmc,
            tiingo,
            env,
        }
    }
}

impl Credentials for KeychainCredentials<'_> {
    fn alpaca(&self) -> Option<AlpacaAuth> {
        api_keys::alpaca_credentials_with(self.alpaca, self.alpaca_sign_in, &self.env)
    }

    fn oanda(&self) -> Option<OandaCredentials> {
        api_keys::oanda_credentials_with(self.oanda, &self.env)
    }

    fn cmc(&self) -> Option<String> {
        api_keys::cmc_api_key_with(self.cmc, &self.env)
    }

    fn tiingo(&self) -> Option<String> {
        api_keys::tiingo_api_key_with(self.tiingo, &self.env)
    }

    fn bcs(&self) -> Result<String, ProviderError> {
        // The refresh token saved in Settings, exchanged for the access token the venue sends.
        // Its failure is the venue's own: a token BCS refuses is `Unauthorized`, so a chart says
        // that rather than "add a token". Settings ▸ Test Connection asks the same function.
        crate::service::keychain::bcs_tokens::access_token()
    }

    fn has_bcs(&self) -> bool {
        // Cheap on purpose: the socket gate asks this, and a Keychain read or a refresh there
        // would hold the frame. A token the app does not know about yet counts as absent.
        api_keys::bcs_configured_looked_up()
    }
}
