//! The trust roots HTTPS is checked against: Mozilla's list and the Russian Trusted Root CA.
//!
//! MOEX ISS (`*.moex.com`) chains up to the Russian Trusted Root CA, which is not in Mozilla's
//! list, and `ureq` trusts a Mozilla-only bundle (`RootCerts::WebPki`), so it refuses the ISS with
//! `UnknownIssuer`. The root is bundled beside the app (`assets/certs/`) rather than read from the
//! machine: the Flatpak runtime's bundle does not contain it either, so there is nothing to read
//! there. The certificate is the one the Ministry of Digital Development publishes
//! (`https://gu-st.ru/content/lending/russian_trusted_root_ca_pem.crt`); its SHA-256 is pinned by
//! a test in this module.
//!
//! Mozilla's list is **kept**, not replaced: every other provider (and everything the app talks
//! to outside Russia) still verifies against it. Certificate verification itself stays on; this
//! only decides which roots are trusted. The Mozilla half is `webpki-root-certs`, pinned to the
//! same snapshot `ureq` links (`webpki-roots`), so the two lists cannot drift apart.
//!
//! Every `ureq` agent this app builds from `src` gets this set: `FollowingAgent` (`net::agent`) and
//! `config_builder_for` (`net::proxy::current`), the two places an agent can start from. Not
//! covered: the live feeds' WebSocket transport (`ws.rs`, Tungstenite on `rustls-tls-native-roots`;
//! MOEX is read over REST only), and the broker client (`degenview-brokers`), which builds its own
//! `ureq` — the root has to be carried there before T-Bank can be reached, so the merge here helps
//! only the agents in this crate today.

use std::sync::LazyLock;
use ureq::tls::{Certificate, RootCerts};

/// The Russian Trusted Root CA, PEM, as the Ministry publishes it.
pub(super) const RUSSIAN_ROOT_PEM: &[u8] =
    include_bytes!("../../../assets/certs/russian_trusted_root_ca.pem");

/// Mozilla's roots plus the Russian one, built once. The clone is cheap (an `Arc`); rustls builds
/// the store once per new agent.
static ROOTS: LazyLock<RootCerts> = LazyLock::new(|| {
    let mut certs: Vec<Certificate<'static>> = webpki_root_certs::TLS_SERVER_ROOT_CERTS
        .iter()
        .map(|der| Certificate::from_der(der.as_ref()).to_owned())
        .collect();
    certs.push(
        Certificate::from_pem(RUSSIAN_ROOT_PEM)
            .expect("the bundled Russian Trusted Root CA is a PEM certificate"),
    );
    RootCerts::new_with_certs(&certs)
});

/// What every `ureq` agent this app builds from `src` is given (`net::agent`,
/// `net::proxy::current`).
pub(super) fn roots() -> RootCerts {
    ROOTS.clone()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::net::agent::FollowingAgent;
    use crate::service::net::config_builder_for;
    use sha2::{Digest, Sha256};

    /// SHA-256 of [`RUSSIAN_ROOT_PEM`]'s DER, as the Ministry's list prints it, without the colons.
    const RUSSIAN_ROOT_SHA256: &str =
        "D26D2D0231B7C39F92CC738512BA54103519E4405D68B5BD703E9788CA8ECF31";

    /// The bundle is the certificate the pin names: a swapped or re-encoded file fails here rather
    /// than at the first MOEX request. No network.
    #[test]
    fn the_bundled_root_is_the_certificate_the_pin_names() {
        let certificate = Certificate::from_pem(RUSSIAN_ROOT_PEM).expect("a PEM certificate");
        let hex: String = Sha256::digest(certificate.der())
            .iter()
            .map(|byte| format!("{byte:02X}"))
            .collect();
        assert_eq!(hex, RUSSIAN_ROOT_SHA256);
    }

    /// Mozilla's roots are all still there and the Russian one is added to them, not put in their
    /// place. The snapshot is the one `ureq` links (`webpki-roots`): a `webpki-root-certs` bumped
    /// on its own would drop roots `ureq` still trusts. No network.
    #[test]
    fn the_roots_are_mozillas_snapshot_plus_the_russian_one() {
        let mozilla = webpki_roots::TLS_SERVER_ROOTS.len();
        assert!(
            mozilla >= 100,
            "Mozilla's list holds {mozilla} certificates"
        );
        assert_eq!(
            mozilla,
            webpki_root_certs::TLS_SERVER_ROOT_CERTS.len(),
            "the two Mozilla crates are different snapshots"
        );
        let RootCerts::Specific(certs) = roots() else {
            panic!("the roots must be an explicit set, not a platform or Mozilla default");
        };
        assert_eq!(certs.len(), mozilla + 1);
    }

    /// The merged roots reach both kinds of agent the app builds: the long-lived
    /// `FollowingAgent` (LLM, webhooks, snapshots, FX, fundamentals) and the per-call
    /// `config_builder_for` (updates, link previews). Dropping the TLS config from `net::agent` or
    /// `net::proxy::current` fails here. No network.
    #[test]
    fn every_agent_is_given_the_merged_roots() {
        let expected = webpki_roots::TLS_SERVER_ROOTS.len() + 1;
        let agent = FollowingAgent::new(|config| config).get_for("https://example.test");
        assert_merged(agent.config().tls_config().root_certs(), expected);
        let config = config_builder_for("https://example.test").build();
        assert_merged(config.tls_config().root_certs(), expected);
    }

    fn assert_merged(certs: &RootCerts, expected: usize) {
        let RootCerts::Specific(certs) = certs else {
            panic!("the agent's roots are not the explicit merged set");
        };
        assert_eq!(certs.len(), expected);
    }

    /// Asks the real ISS through the same builder every per-call agent uses: the reason the root is
    /// bundled is that this answer arrives at all.
    #[test]
    #[ignore = "asks iss.moex.com over the network"]
    fn the_moex_iss_answers_over_https() {
        const URL: &str = "https://iss.moex.com/iss/index.json?iss.meta=off";
        let agent = ureq::Agent::new_with_config(
            config_builder_for(URL)
                .timeout_global(Some(std::time::Duration::from_secs(20)))
                .build(),
        );
        let mut response = agent.get(URL).call().expect("MOEX ISS refused the request");
        let status = response.status().as_u16();
        let body = response
            .body_mut()
            .read_to_string()
            .expect("the ISS answer is not readable");
        println!("MOEX ISS answered {status} with {} bytes", body.len());
        assert_eq!(status, 200);
        assert!(body.contains("\"markets\""), "no markets in the answer");
    }
}
