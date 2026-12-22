//! Which appearance the app shows: the Mac's, always light or always dark.

use crate::i18n::tr;
use serde::{Deserialize, Serialize};

/// The setting [`AppTheme`] is stored under (Swift's `appTheme`).
pub const THEME_KEY: &str = "appTheme";

/// The app theme, as Settings ▸ Appearance stores it under [`THEME_KEY`].
#[derive(Clone, Copy, Debug, Default, Deserialize, Eq, PartialEq, Serialize)]
pub enum AppTheme {
    System,
    Light,
    #[default]
    Dark,
    /// The pre-rc57 dark look, kept from the fork as a choice (stored as `DarkOld` by older
    /// builds; loaded into the dark theme slot as the built-in Dark (old) theme).
    DarkOld,
}

impl AppTheme {
    pub const ALL: [Self; 4] = [Self::System, Self::Light, Self::Dark, Self::DarkOld];

    pub fn title(self) -> &'static str {
        match self {
            Self::System => tr!("System"),
            Self::Light => tr!("Light"),
            Self::Dark => tr!("Dark"),
            Self::DarkOld => tr!("Dark (old)"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_theme_round_trips_under_the_swift_key_and_names() {
        assert_eq!(THEME_KEY, "appTheme");
        for (theme, raw) in [
            (AppTheme::System, "\"System\""),
            (AppTheme::Light, "\"Light\""),
            (AppTheme::Dark, "\"Dark\""),
            (AppTheme::DarkOld, "\"DarkOld\""),
        ] {
            assert_eq!(serde_json::to_string(&theme).unwrap(), raw);
            assert_eq!(serde_json::from_str::<AppTheme>(raw).unwrap(), theme);
        }
        assert_eq!(AppTheme::default(), AppTheme::Dark);
    }
}
