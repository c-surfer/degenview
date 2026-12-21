//! Where the selected drawing's floating toolbar sits: one `setting` shared by every chart tab,
//! window and drawing surface, kept on this device (`sync::record::policy`).

use super::Store;
use crate::model::drawings::selection_bar::SelectionBarPrefs;

/// The toolbar's remembered place and size share.
pub const KEY: &str = "drawing.selectionBar";

impl Store {
    /// Where the selected drawing's toolbar was last left; the defaults when nothing is saved.
    pub fn selection_bar(&self) -> SelectionBarPrefs {
        self.setting(KEY).unwrap_or_default()
    }

    pub fn set_selection_bar(&self, prefs: SelectionBarPrefs) -> rusqlite::Result<()> {
        self.set_setting(KEY, &prefs)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::drawings::favorites::BarPlacement;
    use crate::sync::record::policy::{SettingPolicy, setting_policy};
    use std::sync::Arc;

    fn store() -> Store {
        Store::open_in_memory().expect("store")
    }

    #[test]
    fn the_bar_place_round_trips_and_defaults_when_nothing_is_saved() {
        let store = store();
        assert_eq!(store.selection_bar(), SelectionBarPrefs::default());
        let prefs = SelectionBarPrefs {
            placement: Some(BarPlacement { x: 0.25, y: 0.75 }),
        };
        store.set_selection_bar(prefs).unwrap();
        assert_eq!(store.selection_bar(), prefs);
    }

    #[test]
    fn an_unreadable_value_reads_as_the_default_and_is_not_a_parse_error() {
        let store = store();
        store
            .set_setting(KEY, &serde_json::json!({"placement": "left"}))
            .unwrap();
        assert_eq!(store.selection_bar(), SelectionBarPrefs::default());
        store.set_setting(KEY, &7_u32).unwrap();
        assert_eq!(store.selection_bar(), SelectionBarPrefs::default());
    }

    #[test]
    fn the_cached_read_follows_a_write() {
        let store = store();
        let before = store.selection_bar_cached();
        assert!(Arc::ptr_eq(&before, &store.selection_bar_cached()));
        let prefs = SelectionBarPrefs {
            placement: Some(BarPlacement { x: 0.1, y: 0.2 }),
        };
        store.set_selection_bar(prefs).unwrap();
        let after = store.selection_bar_cached();
        assert_eq!(*after, prefs);
        assert!(!Arc::ptr_eq(&before, &after));
    }

    #[test]
    fn the_place_is_local_to_this_device() {
        assert_eq!(setting_policy(KEY), SettingPolicy::Local);
        assert!(!crate::sync::record::policy::setting_is_portable(KEY));
    }
}
