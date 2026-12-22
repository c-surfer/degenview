//! Displays as the application sees them and as the saved window records them.
//!
//! Everything here is pure: bounds and work areas are in physical pixels with a top-left origin,
//! matching `winit::monitor::MonitorHandle::position()`/`size()` on every platform. Platform code
//! (`native_bridge`) builds [`MonitorSnapshot`]s from the windowing library and the system's
//! usable-area APIs; testing and restoration only deal with this model.
//!
//! A saved [`MonitorRef`] is a weak descriptor, not an index: monitor order changes when displays
//! are hot-plugged and indices do not survive a launch. Matching prefers the platform's native id,
//! then the model name with its size and scale, then the largest overlap with the saved bounds,
//! and finally the primary (or first) display as a safe fallback.

use serde::{Deserialize, Serialize};

/// A saved display descriptor. Every field is optional or has a neutral default so a partial or
/// older record still deserializes.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct MonitorRef {
    /// Platform identifier: CGDirectDisplayID on macOS, the device name (`\\.\DISPLAY1`) on
    /// Windows, the CRTC id on X11 and the output id on Wayland, all as text.
    #[serde(default)]
    pub native_id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    /// The display's full rectangle `[x, y, width, height]` in physical pixels.
    #[serde(default)]
    pub bounds: [i32; 4],
    /// The usable rectangle (without menu bar, taskbar or dock) in physical pixels, if known.
    #[serde(default)]
    pub work_area: Option<[i32; 4]>,
    #[serde(default)]
    pub scale_factor: f32,
    /// Refresh rate in millihertz; a weak hint, never required for a match.
    #[serde(default)]
    pub refresh_millihertz: Option<u32>,
}

impl Default for MonitorRef {
    fn default() -> Self {
        Self {
            native_id: None,
            name: None,
            bounds: [0, 0, 0, 0],
            work_area: None,
            scale_factor: 1.0,
            refresh_millihertz: None,
        }
    }
}

impl MonitorRef {
    /// The scale factor, treating a missing or unusable value as 1.0.
    pub fn scale(&self) -> f32 {
        sane_scale(self.scale_factor)
    }

    /// The usable rectangle in physical pixels, limited to the display's bounds; falls back to
    /// the bounds when the saved work area is missing or unusable.
    pub fn work_area(&self) -> [i32; 4] {
        usable_rect(self.work_area, self.bounds)
    }
}

/// A display as seen by a running app.
#[derive(Clone, Debug, PartialEq)]
pub struct MonitorSnapshot {
    pub native_id: Option<String>,
    pub name: Option<String>,
    /// `[x, y, width, height]` in physical pixels, top-left origin.
    pub bounds: [i32; 4],
    /// Usable area in physical pixels, if the platform reports one.
    pub work_area: Option<[i32; 4]>,
    pub scale_factor: f32,
    pub refresh_millihertz: Option<u32>,
    /// True for the system's primary display when it says which one that is.
    pub primary: bool,
}

impl MonitorSnapshot {
    pub fn scale(&self) -> f32 {
        sane_scale(self.scale_factor)
    }

    pub fn work_area(&self) -> [i32; 4] {
        usable_rect(self.work_area, self.bounds)
    }

    pub fn to_ref(&self) -> MonitorRef {
        MonitorRef {
            native_id: self
                .native_id
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                .map(str::to_owned),
            name: self
                .name
                .as_deref()
                .map(str::trim)
                .filter(|name| !name.is_empty())
                .map(str::to_owned),
            bounds: self.bounds,
            work_area: Some(self.work_area()),
            scale_factor: self.scale(),
            refresh_millihertz: self.refresh_millihertz,
        }
    }

    fn bounds_rect(&self) -> [f32; 4] {
        [
            self.bounds[0] as f32,
            self.bounds[1] as f32,
            self.bounds[2] as f32,
            self.bounds[3] as f32,
        ]
    }
}

fn sane_scale(scale: f32) -> f32 {
    if scale.is_finite() && scale > 0.0 {
        scale
    } else {
        1.0
    }
}

fn rect_valid(rect: [i32; 4]) -> bool {
    rect[2] > 0 && rect[3] > 0
}

/// The work area limited to `bounds` when it intersects it, else `bounds`.
fn usable_rect(work_area: Option<[i32; 4]>, bounds: [i32; 4]) -> [i32; 4] {
    let Some(work) = work_area.filter(|area| rect_valid(*area)) else {
        return bounds;
    };
    if !rect_valid(bounds) {
        return work;
    }
    let x0 = work[0].max(bounds[0]);
    let y0 = work[1].max(bounds[1]);
    let x1 = (work[0] as i64 + work[2] as i64)
        .min(bounds[0] as i64 + bounds[2] as i64)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    let y1 = (work[1] as i64 + work[3] as i64)
        .min(bounds[1] as i64 + bounds[3] as i64)
        .clamp(i32::MIN as i64, i32::MAX as i64) as i32;
    if x1 > x0 && y1 > y0 {
        [x0, y0, x1 - x0, y1 - y0]
    } else {
        bounds
    }
}

/// The primary monitor's index, or the first monitor when no monitor is marked primary.
pub fn primary_index(monitors: &[MonitorSnapshot]) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    monitors
        .iter()
        .position(|monitor| monitor.primary)
        .or(Some(0))
}

/// The fallback monitor: `primary` if it names one of `monitors`, else the first monitor.
pub fn fallback_monitor(monitors: &[MonitorSnapshot], primary: Option<usize>) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    Some(primary.filter(|index| *index < monitors.len()).unwrap_or(0))
}

/// An exact (non-fallback) match for a saved display descriptor.
pub fn find_monitor(saved: &MonitorRef, monitors: &[MonitorSnapshot]) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    // 1. The platform's own identifier.
    if let Some(id) = saved
        .native_id
        .as_deref()
        .map(str::trim)
        .filter(|id| !id.is_empty())
        && let Some(index) = monitors.iter().position(|monitor| {
            monitor
                .native_id
                .as_deref()
                .is_some_and(|other| other == id)
        })
    {
        return Some(index);
    }
    let saved_rect = bounds_rect(saved.bounds);
    let has_bounds = rect_valid(saved.bounds);
    // Overlap first, then the refresh rate as a weak hint (a second identical monitor may exist).
    let rank = |index: usize| -> (f64, f64) {
        let monitor = &monitors[index];
        let overlap = if has_bounds && rect_valid(monitor.bounds) {
            intersection_area(saved_rect, monitor.bounds_rect())
        } else {
            0.0
        };
        let refresh = match (saved.refresh_millihertz, monitor.refresh_millihertz) {
            (Some(saved), Some(current)) => -(i64::from(saved).abs_diff(i64::from(current)) as f64),
            _ => f64::NEG_INFINITY,
        };
        (overlap, refresh)
    };
    let best_of = |candidates: &[usize]| -> Option<usize> {
        let mut best: Option<(usize, (f64, f64))> = None;
        for &index in candidates {
            let score = rank(index);
            if best.is_none_or(|(_, best_score)| score > best_score) {
                best = Some((index, score));
            }
        }
        best.map(|(index, _)| index)
    };
    // 2. Model name with the same resolution and scale factor.
    if let Some(name) = saved
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
    {
        let candidates: Vec<usize> = monitors
            .iter()
            .enumerate()
            .filter(|(_, monitor)| {
                monitor
                    .name
                    .as_deref()
                    .is_some_and(|other| other.trim() == name)
                    && rect_valid(saved.bounds)
                    && monitor.bounds[2] == saved.bounds[2]
                    && monitor.bounds[3] == saved.bounds[3]
                    && (saved.scale() - monitor.scale()).abs() < 0.01
            })
            .map(|(index, _)| index)
            .collect();
        if let Some(index) = best_of(&candidates) {
            return Some(index);
        }
    }
    // 3. Largest overlap with the saved rectangle.
    if has_bounds {
        let candidates: Vec<usize> = monitors
            .iter()
            .enumerate()
            .filter(|(_, monitor)| rect_valid(monitor.bounds))
            .map(|(index, _)| index)
            .collect();
        if let Some(index) = best_of(&candidates)
            && rank(index).0 > 0.0
        {
            return Some(index);
        }
    }
    None
}

/// The display a saved descriptor resolves to: an exact match, else `primary` (or the first).
pub fn resolve_monitor(
    saved: &MonitorRef,
    monitors: &[MonitorSnapshot],
    primary: Option<usize>,
) -> Option<usize> {
    find_monitor(saved, monitors).or_else(|| fallback_monitor(monitors, primary))
}

fn bounds_rect(bounds: [i32; 4]) -> [f32; 4] {
    [
        bounds[0] as f32,
        bounds[1] as f32,
        bounds[2] as f32,
        bounds[3] as f32,
    ]
}

fn intersection_area(a: [f32; 4], b: [f32; 4]) -> f64 {
    if !a.iter().all(|value| value.is_finite()) || !b.iter().all(|value| value.is_finite()) {
        return 0.0;
    }
    let x0 = a[0].max(b[0]) as f64;
    let y0 = a[1].max(b[1]) as f64;
    let x1 = (a[0] as f64 + a[2] as f64).min(b[0] as f64 + b[2] as f64);
    let y1 = (a[1] as f64 + a[3] as f64).min(b[1] as f64 + b[3] as f64);
    let width = (x1 - x0).max(0.0);
    let height = (y1 - y0).max(0.0);
    width * height
}

/// The display a window rectangle (physical pixels) belongs to: the one it overlaps most, else
/// the nearest one, else the primary/first display. Returns `None` only when no displays are known.
pub fn monitor_for_rect(
    rect_px: [f32; 4],
    monitors: &[MonitorSnapshot],
    primary: Option<usize>,
) -> Option<usize> {
    if monitors.is_empty() {
        return None;
    }
    if !rect_px.iter().all(|value| value.is_finite()) {
        return fallback_monitor(monitors, primary);
    }
    let mut best: Option<(usize, f64)> = None;
    for (index, monitor) in monitors.iter().enumerate() {
        if !rect_valid(monitor.bounds) {
            continue;
        }
        let overlap = intersection_area(rect_px, monitor.bounds_rect());
        if overlap > 0.0 && best.is_none_or(|(_, best)| overlap > best) {
            best = Some((index, overlap));
        }
    }
    if let Some((index, _)) = best {
        return Some(index);
    }
    // Off every display (or only barely touching): the nearest center wins.
    let center = [rect_px[0] + rect_px[2] / 2.0, rect_px[1] + rect_px[3] / 2.0];
    let mut nearest: Option<(usize, f64)> = None;
    for (index, monitor) in monitors.iter().enumerate() {
        if !rect_valid(monitor.bounds) {
            continue;
        }
        let dx = center[0] as f64 - (monitor.bounds[0] as f64 + monitor.bounds[2] as f64 / 2.0);
        let dy = center[1] as f64 - (monitor.bounds[1] as f64 + monitor.bounds[3] as f64 / 2.0);
        let distance = dx * dx + dy * dy;
        if nearest.is_none_or(|(_, best)| distance < best) {
            nearest = Some((index, distance));
        }
    }
    nearest
        .map(|(index, _)| index)
        .or_else(|| fallback_monitor(monitors, primary))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn monitor(
        id: &str,
        name: &str,
        bounds: [i32; 4],
        scale: f32,
        primary: bool,
    ) -> MonitorSnapshot {
        MonitorSnapshot {
            native_id: Some(id.into()),
            name: Some(name.into()),
            bounds,
            work_area: Some([bounds[0], bounds[1] + 30, bounds[2], bounds[3] - 30]),
            scale_factor: scale,
            refresh_millihertz: Some(60_000),
            primary,
        }
    }

    fn three() -> Vec<MonitorSnapshot> {
        vec![
            monitor("1", "Built-in", [0, 0, 1920, 1080], 2.0, true),
            monitor("2", "External", [1920, 0, 2560, 1440], 1.0, false),
            monitor("3", "Third", [4480, 0, 1512, 982], 1.0, false),
        ]
    }

    fn saved_from(monitor: &MonitorSnapshot, bounds: [i32; 4]) -> MonitorRef {
        MonitorRef {
            bounds,
            ..monitor.to_ref()
        }
    }

    #[test]
    fn native_id_wins_even_when_the_display_moved() {
        let monitors = three();
        let saved = saved_from(&monitors[1], [100, 100, 2560, 1440]);
        assert_eq!(resolve_monitor(&saved, &monitors, Some(0)), Some(1));
    }

    #[test]
    fn name_size_and_scale_match_when_the_platform_id_changed() {
        let monitors = three();
        let mut saved = saved_from(&monitors[1], [0, 0, 2560, 1440]);
        saved.native_id = Some("changed".into());
        assert_eq!(resolve_monitor(&saved, &monitors, Some(0)), Some(1));
        // Different scale: this weak match does not apply, overlap decides.
        saved.scale_factor = 2.0;
        saved.bounds = [1930, 0, 2560, 1440];
        assert_eq!(resolve_monitor(&saved, &monitors, Some(0)), Some(1));
    }

    #[test]
    fn largest_overlap_matches_a_renamed_display() {
        let monitors = three();
        let saved = MonitorRef {
            native_id: Some("gone".into()),
            name: Some("Old Name".into()),
            bounds: [4600, -20, 1512, 982],
            work_area: None,
            scale_factor: 1.0,
            refresh_millihertz: None,
        };
        assert_eq!(resolve_monitor(&saved, &monitors, Some(0)), Some(2));
    }

    #[test]
    fn a_disconnected_display_falls_back_to_primary_or_first() {
        let monitors = three();
        let saved = MonitorRef {
            native_id: Some("99".into()),
            name: Some("Gone".into()),
            bounds: [-3000, 0, 1920, 1080],
            work_area: None,
            scale_factor: 1.0,
            refresh_millihertz: None,
        };
        assert_eq!(resolve_monitor(&saved, &monitors, Some(1)), Some(1));
        assert_eq!(resolve_monitor(&saved, &monitors, None), Some(0));
        assert_eq!(resolve_monitor(&saved, &[], Some(0)), None);
        assert_eq!(fallback_monitor(&monitors, Some(99)), Some(0));
        assert_eq!(primary_index(&monitors), Some(0));
    }

    #[test]
    fn a_window_belongs_to_the_display_it_overlaps_most() {
        let monitors = three();
        // Mostly on the external display, a little over the edges.
        assert_eq!(
            monitor_for_rect([1800.0, 100.0, 1000.0, 800.0], &monitors, Some(0)),
            Some(1)
        );
        // Off every display: nearest center.
        assert_eq!(
            monitor_for_rect([-1000.0, 0.0, 100.0, 100.0], &monitors, Some(0)),
            Some(0)
        );
        assert_eq!(
            monitor_for_rect([9000.0, 0.0, 100.0, 100.0], &monitors, Some(0)),
            Some(2)
        );
        // Garbage geometry falls back to primary.
        assert_eq!(
            monitor_for_rect([f32::NAN, 0.0, 100.0, 100.0], &monitors, Some(0)),
            Some(0)
        );
    }

    #[test]
    fn identical_displays_without_native_ids_match_by_overlap_then_refresh() {
        let monitors = vec![
            MonitorSnapshot {
                native_id: None,
                name: Some("Dell U2720Q".into()),
                bounds: [0, 0, 3840, 2160],
                work_area: None,
                scale_factor: 1.0,
                refresh_millihertz: Some(60_000),
                primary: true,
            },
            MonitorSnapshot {
                native_id: None,
                name: Some("Dell U2720Q".into()),
                bounds: [3840, 0, 3840, 2160],
                work_area: None,
                scale_factor: 1.0,
                refresh_millihertz: Some(144_000),
                primary: false,
            },
        ];
        let mut saved = saved_from(&monitors[1], [3840, 0, 3840, 2160]);
        saved.native_id = None;
        assert_eq!(resolve_monitor(&saved, &monitors, Some(0)), Some(1));
        // Both displays cover the same bounds (mirrored): the refresh hint decides.
        let mut mirrored = monitors.clone();
        mirrored[1].bounds = mirrored[0].bounds;
        saved.bounds = mirrored[0].bounds;
        saved.refresh_millihertz = Some(144_000);
        assert_eq!(resolve_monitor(&saved, &mirrored, Some(0)), Some(1));
        saved.refresh_millihertz = Some(60_000);
        assert_eq!(resolve_monitor(&saved, &mirrored, Some(0)), Some(0));
    }

    #[test]
    fn negative_virtual_screen_coordinates_resolve_and_pick() {
        let monitors = vec![
            monitor("1", "Left", [-2560, -360, 2560, 1440], 1.0, true),
            monitor("2", "Main", [0, 0, 1920, 1080], 1.0, false),
        ];
        let saved = saved_from(&monitors[0], [-2560, -360, 2560, 1440]);
        assert_eq!(resolve_monitor(&saved, &monitors, Some(1)), Some(0));
        assert_eq!(
            monitor_for_rect([-2000.0, -300.0, 800.0, 600.0], &monitors, Some(1)),
            Some(0)
        );
        assert_eq!(
            monitor_for_rect([100.0, 100.0, 800.0, 600.0], &monitors, Some(0)),
            Some(1)
        );
    }

    #[test]
    fn a_missing_or_broken_work_area_falls_back_to_bounds() {
        let mut m = monitor("1", "Screen", [100, 200, 1920, 1080], 1.0, true);
        assert_eq!(m.work_area(), [100, 230, 1920, 1050]);
        m.work_area = None;
        assert_eq!(m.work_area(), [100, 200, 1920, 1080]);
        // Work area larger than the bounds is clipped.
        m.work_area = Some([0, 0, 9999, 9999]);
        assert_eq!(m.work_area(), [100, 200, 1920, 1080]);
        // Disjoint or inverted work area is ignored.
        m.work_area = Some([5000, 5000, 100, 100]);
        assert_eq!(m.work_area(), [100, 200, 1920, 1080]);
        m.work_area = Some([0, 0, 0, 100]);
        assert_eq!(m.work_area(), [100, 200, 1920, 1080]);
        m.scale_factor = f32::NAN;
        assert_eq!(m.scale(), 1.0);
        m.scale_factor = 0.0;
        assert_eq!(m.scale(), 1.0);
    }

    #[test]
    fn a_reference_round_trips_its_snapshot() {
        let monitors = three();
        let saved = monitors[0].to_ref();
        assert_eq!(saved.native_id.as_deref(), Some("1"));
        assert_eq!(saved.bounds, [0, 0, 1920, 1080]);
        assert_eq!(saved.work_area, Some([0, 30, 1920, 1050]));
        assert_eq!(saved.scale_factor, 2.0);
        assert_eq!(resolve_monitor(&saved, &monitors, None), Some(0));
    }
}
