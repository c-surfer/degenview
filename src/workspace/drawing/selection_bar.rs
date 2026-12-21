//! Where the selected drawing's floating toolbar sits: one place for every chart, tab and
//! surface, read through the frame cache and saved from the workspace when the grip is let go.

use crate::model::drawings::selection_bar::SelectionBarPrefs;
use crate::workspace::ChartWorkspace;
use degenview_market_core::lock::lock;

impl ChartWorkspace {
    /// Where the selected drawing's toolbar was last left on this device, read through the
    /// cached setting every frame.
    pub(in crate::workspace) fn selection_bar(&self) -> SelectionBarPrefs {
        *lock(&self.store).selection_bar_cached()
    }

    /// Saves the toolbar's place after its grip was dragged and let go. When the store cannot
    /// take it, the previous place stays where the saved one was.
    pub(in crate::workspace) fn save_selection_bar(&mut self, prefs: SelectionBarPrefs) {
        let _ = lock(&self.store).set_selection_bar(prefs);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::drawings::favorites::BarPlacement;

    #[test]
    fn the_workspace_reads_and_saves_the_shared_place_through_the_store() {
        let mut workspace = crate::workspace::test_support::empty_workspace(1);
        assert_eq!(workspace.selection_bar(), SelectionBarPrefs::default());
        let prefs = SelectionBarPrefs {
            placement: Some(BarPlacement { x: 0.3, y: 0.4 }),
            grid: true,
        };
        workspace.save_selection_bar(prefs);
        assert_eq!(workspace.selection_bar(), prefs);
        assert_eq!(
            lock(&workspace.store).selection_bar(),
            prefs,
            "kept in the store, not only the frame"
        );
    }
}
