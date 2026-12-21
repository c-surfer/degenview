//! Where the selected drawing's floating toolbar was last left.
//!
//! One place for every chart, tab, window and surface (the main plot and the script panes): the
//! toolbar opens there whatever drawing or tool is selected. The place is the share of the room
//! the toolbar has to move in (0 at the top-left corner, 1 at the bottom-right one) that lies
//! before it, so a resized window or a pane keeps the whole toolbar inside, and a toolbar bigger
//! than its room sits at the room's top-left corner. No place saved means the toolbar has never
//! been dragged and still floats above or below the selection. The place suits this screen and
//! stays on the device (`store::selection_bar`, `sync::record::policy`).

use super::favorites::{BarPlacement, Region, placement_from};
use serde::{Deserialize, Deserializer, Serialize};

/// The toolbar's remembered place on this device, or none until the user drags it by its grip.
///
/// A field this build cannot read falls back to its default, so an unreadable place still leaves
/// the toolbar where it always opens.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct SelectionBarPrefs {
    #[serde(deserialize_with = "placement_or_default")]
    pub placement: Option<BarPlacement>,
}

fn placement_or_default<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BarPlacement>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

impl SelectionBarPrefs {
    /// The top-left corner of a toolbar of `size` in `area`, as `[x, y]`, or `None` when the
    /// user has never moved it (the toolbar then follows the selection). A place outside the
    /// area is clamped into it, and a toolbar bigger than the area sits at its top-left corner.
    pub fn resolve(&self, area: Region, size: [f32; 2]) -> Option<[f32; 2]> {
        let place = self.placement?;
        let free = [
            (area.size[0] - size[0]).max(0.0),
            (area.size[1] - size[1]).max(0.0),
        ];
        Some([
            area.origin[0] + place.x.clamp(0.0, 1.0) * free[0],
            area.origin[1] + place.y.clamp(0.0, 1.0) * free[1],
        ])
    }

    /// These prefs with a toolbar of `size` left with its top-left corner at `position` in
    /// `area` (clamped into the area).
    pub fn moved_to(self, position: [f32; 2], area: Region, size: [f32; 2]) -> Self {
        Self {
            placement: Some(placement_from(position, area.origin, area.size, size)),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Region = Region {
        origin: [44.0, 90.0],
        size: [1000.0, 560.0],
    };
    const BAR: [f32; 2] = [300.0, 36.0];

    #[test]
    fn an_untouched_toolbar_has_no_saved_place() {
        let prefs = SelectionBarPrefs::default();
        assert_eq!(prefs.placement, None);
        assert_eq!(prefs.resolve(AREA, BAR), None);
    }

    #[test]
    fn a_moved_toolbar_comes_back_at_the_same_share() {
        let prefs = SelectionBarPrefs::default().moved_to([300.0, 200.0], AREA, BAR);
        let place = prefs.placement.expect("a place");
        assert!((place.x - (300.0 - 44.0) / (1000.0 - 300.0)).abs() < 1e-4);
        assert!((place.y - (200.0 - 90.0) / (560.0 - 36.0)).abs() < 1e-4);
        let [x, y] = prefs.resolve(AREA, BAR).expect("a place");
        assert!((x - 300.0).abs() < 0.01 && (y - 200.0).abs() < 0.01);
        // A smaller room keeps the toolbar inside it at the same share.
        let small = Region {
            origin: [0.0, 40.0],
            size: [500.0, 200.0],
        };
        let [x, y] = prefs.resolve(small, BAR).expect("a place");
        let free = [small.size[0] - BAR[0], small.size[1] - BAR[1]];
        assert!((x - (place.x * free[0])).abs() < 0.01);
        assert!((y - (small.origin[1] + place.y * free[1])).abs() < 0.01);
        assert!(x >= small.origin[0] && x + BAR[0] <= small.origin[0] + small.size[0] + 0.01);
        assert!(y >= small.origin[1] && y + BAR[1] <= small.origin[1] + small.size[1] + 0.01);
    }

    #[test]
    fn a_dragged_past_an_edge_stays_at_the_corner() {
        let prefs = SelectionBarPrefs::default().moved_to([5000.0, -300.0], AREA, BAR);
        assert_eq!(prefs.placement, Some(BarPlacement { x: 1.0, y: 0.0 }));
        let [x, y] = prefs.resolve(AREA, BAR).expect("a place");
        assert_eq!(x + BAR[0], AREA.origin[0] + AREA.size[0]);
        assert_eq!(y, AREA.origin[1]);
    }

    #[test]
    fn a_toolbar_bigger_than_the_room_sits_at_its_top_left_corner() {
        let prefs = SelectionBarPrefs::default().moved_to([100.0, 100.0], AREA, BAR);
        let tiny = Region {
            origin: [10.0, 20.0],
            size: [100.0, 20.0],
        };
        assert_eq!(prefs.resolve(tiny, BAR), Some(tiny.origin));
    }

    #[test]
    fn an_unreadable_place_is_ignored_and_the_rest_still_reads() {
        let prefs: SelectionBarPrefs = serde_json::from_str(r#"{"placement":"left"}"#).unwrap();
        assert_eq!(prefs, SelectionBarPrefs::default());
        let prefs: SelectionBarPrefs =
            serde_json::from_str(r#"{"placement":{"x":0.25,"y":0.5}}"#).unwrap();
        assert_eq!(prefs.placement, Some(BarPlacement { x: 0.25, y: 0.5 }));
        let prefs: SelectionBarPrefs = serde_json::from_str(r#"{"placement":7}"#).unwrap();
        assert_eq!(prefs.placement, None);
    }
}
