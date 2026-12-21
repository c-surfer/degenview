//! Where the selected drawing's floating toolbar was last left.
//!
//! One place for every chart, tab, window and surface (the main plot and the script panes): the
//! toolbar opens there whatever drawing or tool is selected. The place is the share of the room
//! the toolbar has to move in (0 at the top-left corner, 1 at the bottom-right one) that lies
//! before it. That room is the tab's chart grid: every card and the gaps between them, not one
//! plot, so a resized window or a changed grid keeps the whole toolbar inside, and a toolbar
//! bigger than its room sits at the room's top-left corner. A place saved before the toolbar could
//! leave the plot it was moved in is a share of that plot (`grid` off): it comes back where it was
//! left, clamped into the grid, and the next move saves a grid place. No place saved means the
//! toolbar has never been dragged and still floats where the selection puts it. The place suits
//! this screen and stays on the device (`store::selection_bar`, `sync::record::policy`).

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
    /// Whether `placement` is a share of the chart grid. A place saved before the toolbar could
    /// leave the plot it was moved in is a share of that plot and has this off, so it comes back
    /// where it was left; the next move saves a grid place.
    #[serde(deserialize_with = "flag_or_default")]
    pub grid: bool,
}

fn placement_or_default<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<BarPlacement>, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

fn flag_or_default<'de, D: Deserializer<'de>>(deserializer: D) -> Result<bool, D::Error> {
    let value = serde_json::Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

impl SelectionBarPrefs {
    /// Whether the toolbar is placed in the chart grid: a place saved by this build. A flag with
    /// no readable place is not one, so an unmoved toolbar stays with its selection.
    pub fn in_grid(&self) -> bool {
        self.grid && self.placement.is_some()
    }

    /// The top-left corner of a toolbar of `size` in `grid`, as `[x, y]`, or `None` when the
    /// user has never moved it (the toolbar then follows the selection). A place saved by this
    /// build is a share of `grid`; an older one is a share of `plot` (the surface it was moved
    /// in) and is clamped into `grid`, so it stays inside the grid and visible. A toolbar bigger
    /// than the grid sits at its top-left corner.
    pub fn resolve(&self, grid: Region, plot: Option<Region>, size: [f32; 2]) -> Option<[f32; 2]> {
        let place = self.placement?;
        let room = if self.in_grid() {
            grid
        } else {
            plot.unwrap_or(grid)
        };
        Some(clamped_into(placed_in(room, place, size), grid, size))
    }

    /// These prefs with a toolbar of `size` left with its top-left corner at `position` in the
    /// chart `grid` (clamped into the grid).
    pub fn moved_to(self, position: [f32; 2], grid: Region, size: [f32; 2]) -> Self {
        Self {
            placement: Some(placement_from(position, grid.origin, grid.size, size)),
            grid: true,
        }
    }
}

/// The top-left corner of a toolbar of `size` at `place` in `room`.
fn placed_in(room: Region, place: BarPlacement, size: [f32; 2]) -> [f32; 2] {
    let free = [
        (room.size[0] - size[0]).max(0.0),
        (room.size[1] - size[1]).max(0.0),
    ];
    [
        room.origin[0] + place.x.clamp(0.0, 1.0) * free[0],
        room.origin[1] + place.y.clamp(0.0, 1.0) * free[1],
    ]
}

/// `position` with the whole toolbar of `size` kept inside `area`. One bigger than the area sits
/// at its left/top edge and stays visible.
fn clamped_into(position: [f32; 2], area: Region, size: [f32; 2]) -> [f32; 2] {
    let far = [
        (area.origin[0] + area.size[0] - size[0]).max(area.origin[0]),
        (area.origin[1] + area.size[1] - size[1]).max(area.origin[1]),
    ];
    [
        position[0].clamp(area.origin[0], far[0]),
        position[1].clamp(area.origin[1], far[1]),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    const AREA: Region = Region {
        origin: [44.0, 90.0],
        size: [1000.0, 560.0],
    };
    const PLOT: Region = Region {
        origin: [300.0, 200.0],
        size: [500.0, 300.0],
    };
    const BAR: [f32; 2] = [300.0, 36.0];

    #[test]
    fn an_untouched_toolbar_has_no_saved_place() {
        let prefs = SelectionBarPrefs::default();
        assert_eq!(prefs.placement, None);
        assert!(!prefs.in_grid());
        assert_eq!(prefs.resolve(AREA, Some(PLOT), BAR), None);
    }

    #[test]
    fn a_moved_toolbar_comes_back_at_the_same_share_of_the_grid() {
        let prefs = SelectionBarPrefs::default().moved_to([300.0, 200.0], AREA, BAR);
        assert!(prefs.grid);
        let place = prefs.placement.expect("a place");
        assert!((place.x - (300.0 - 44.0) / (1000.0 - 300.0)).abs() < 1e-4);
        assert!((place.y - (200.0 - 90.0) / (560.0 - 36.0)).abs() < 1e-4);
        let [x, y] = prefs.resolve(AREA, Some(PLOT), BAR).expect("a place");
        assert!((x - 300.0).abs() < 0.01 && (y - 200.0).abs() < 0.01);
        // A smaller grid keeps the toolbar inside it at the same share, even outside the plot.
        let small = Region {
            origin: [0.0, 40.0],
            size: [500.0, 200.0],
        };
        let [x, y] = prefs.resolve(small, Some(PLOT), BAR).expect("a place");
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
        assert!(prefs.grid);
        let [x, y] = prefs.resolve(AREA, Some(PLOT), BAR).expect("a place");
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
        assert_eq!(prefs.resolve(tiny, Some(PLOT), BAR), Some(tiny.origin));
    }

    #[test]
    fn an_older_place_is_a_share_of_its_plot_and_the_next_move_saves_a_grid_place() {
        let old: SelectionBarPrefs =
            serde_json::from_str(r#"{"placement":{"x":1.0,"y":1.0}}"#).unwrap();
        assert!(!old.grid);
        assert!(!old.in_grid());
        // The old place puts the toolbar at the bottom-right of its plot, not of the grid.
        let [x, y] = old.resolve(AREA, Some(PLOT), BAR).expect("an old place");
        assert!((x + BAR[0] - (PLOT.origin[0] + PLOT.size[0])).abs() < 0.01);
        assert!((y + BAR[1] - (PLOT.origin[1] + PLOT.size[1])).abs() < 0.01);
        assert!(x + BAR[0] < AREA.origin[0] + AREA.size[0]);
        // A grid that no longer holds that corner clamps the old place into it.
        let narrow = Region {
            origin: [44.0, 90.0],
            size: [400.0, 200.0],
        };
        let [x, y] = old.resolve(narrow, Some(PLOT), BAR).expect("an old place");
        assert_eq!(x + BAR[0], narrow.origin[0] + narrow.size[0]);
        assert_eq!(y + BAR[1], narrow.origin[1] + narrow.size[1]);
        // With no plot to read it in, the old place falls back to the grid itself.
        let [x, y] = old.resolve(AREA, None, BAR).expect("an old place");
        assert!((x + BAR[0] - (AREA.origin[0] + AREA.size[0])).abs() < 0.01);
        assert!((y + BAR[1] - (AREA.origin[1] + AREA.size[1])).abs() < 0.01);
        // Moving it again saves a grid place.
        let moved = old.moved_to([400.0, 300.0], AREA, BAR);
        assert!(moved.grid);
        let [x, y] = moved.resolve(AREA, Some(PLOT), BAR).expect("a grid place");
        assert!((x - 400.0).abs() < 0.01 && (y - 300.0).abs() < 0.01);
    }

    #[test]
    fn a_grid_flag_without_a_readable_place_is_not_a_place() {
        let prefs: SelectionBarPrefs =
            serde_json::from_str(r#"{"placement":"left","grid":true}"#).unwrap();
        assert!(prefs.grid && prefs.placement.is_none());
        assert!(!prefs.in_grid());
        assert_eq!(prefs.resolve(AREA, Some(PLOT), BAR), None);
    }

    #[test]
    fn an_unreadable_place_is_ignored_and_the_rest_still_reads() {
        let prefs: SelectionBarPrefs = serde_json::from_str(r#"{"placement":"left"}"#).unwrap();
        assert_eq!(prefs, SelectionBarPrefs::default());
        let prefs: SelectionBarPrefs =
            serde_json::from_str(r#"{"placement":{"x":0.25,"y":0.5}}"#).unwrap();
        assert_eq!(prefs.placement, Some(BarPlacement { x: 0.25, y: 0.5 }));
        assert!(!prefs.grid);
        let prefs: SelectionBarPrefs =
            serde_json::from_str(r#"{"placement":{"x":0.25,"y":0.5},"grid":true}"#).unwrap();
        assert!(prefs.grid);
        assert_eq!(prefs.placement, Some(BarPlacement { x: 0.25, y: 0.5 }));
        let prefs: SelectionBarPrefs = serde_json::from_str(r#"{"placement":7}"#).unwrap();
        assert_eq!(prefs.placement, None);
        let prefs: SelectionBarPrefs =
            serde_json::from_str(r#"{"placement":{"x":0.25,"y":0.5},"grid":"yes"}"#).unwrap();
        assert!(!prefs.grid);
        assert_eq!(prefs.placement, Some(BarPlacement { x: 0.25, y: 0.5 }));
    }
}
