//! The window the user last had, kept across launches so the app opens where they left it.
//!
//! One frame is kept: grouping of tabs into windows is not persisted (a launch restores every tab
//! into one window), so the window to remember is the one the user last worked in. A current save
//! records the display by a stable descriptor (`MonitorRef`) and the ordinary frame relative to
//! it in physical pixels, so [`SavedWindow::restore_on_monitors`] can put the window back on the
//! same display even when display order changed or its scale factor differs; when that display is
//! gone the size and mode are kept and the window is centered and clamped on the primary display's
//! usable area. Saves without the display descriptor fall back to the legacy `screens` comparison
//! in [`SavedWindow::restore`].

use crate::model::tab::monitor::{
    MonitorRef, MonitorSnapshot, find_monitor, monitor_for_rect, primary_index, resolve_monitor,
};
use crate::model::tab::window_frames::Layout;
use serde::{Deserialize, Serialize};

/// The `setting` key the frame is stored under. Device-local: it names this Mac's displays.
pub const KEY: &str = "window.frame";

/// How a window is shown. Minimized is not here: a window is never remembered as minimized.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowMode {
    #[default]
    Normal,
    Maximized,
    Fullscreen,
}

/// What a window reports about how it is shown.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum WindowState {
    #[default]
    Normal,
    Minimized,
    Maximized,
    Fullscreen,
}

impl WindowState {
    /// The mode to remember, or `None` while minimized (that says nothing about what the user
    /// chose).
    pub fn mode(self) -> Option<WindowMode> {
        match self {
            Self::Normal => Some(WindowMode::Normal),
            Self::Maximized => Some(WindowMode::Maximized),
            Self::Fullscreen => Some(WindowMode::Fullscreen),
            Self::Minimized => None,
        }
    }
}

/// A saved side below this is garbage, not a window. The tab's own minimum is not applied here:
/// it depends on the tab the window opens on (a Pine Studio is smaller than a chart), so the
/// window's `min_inner_size` raises a size that is too small.
const SANE_SIDE: f32 = 200.0;

/// A window's last ordinary frame and mode. `position` and `size` are those of the window when it
/// was neither maximized, fullscreen nor minimized: the frame it returns to when the mode is left.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SavedWindow {
    /// The outer rect's top-left, in points. Missing where the platform hides it (Wayland).
    pub position: Option<[f32; 2]>,
    /// The content's size, in points.
    pub size: [f32; 2],
    pub mode: WindowMode,
    /// The displays the position belongs to. Empty where the platform cannot say.
    pub screens: Layout,
    /// The display the ordinary frame was last seen on. Added after the first `window.frame`
    /// format; older saves read as `None` and use the legacy `screens` layout.
    #[serde(default)]
    pub monitor: Option<MonitorRef>,
    /// The ordinary frame's outer top-left relative to the monitor's bounds, in physical pixels.
    #[serde(default)]
    pub anchor_px: Option<[f32; 2]>,
    /// The ordinary frame's outer size in physical pixels.
    #[serde(default)]
    pub outer_px: Option<[f32; 2]>,
    /// Points-to-physical-pixels multiplier (egui zoom factor × native scale factor) when the
    /// frame was saved: `position`/`size`/`outer_px` are converted with this same factor.
    #[serde(default)]
    pub scale_factor: Option<f32>,
    /// The display a maximized or fullscreen window was shown on, kept apart from the ordinary
    /// frame so leaving the mode still returns to `monitor`/`anchor_px`.
    #[serde(default)]
    pub mode_monitor: Option<MonitorRef>,
}

/// What a window reports about its ordinary frame for [`SavedWindow::observe_on_monitors`].
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct ObservedFrame {
    /// Outer rect top-left in points, where the platform reports it.
    pub position: Option<[f32; 2]>,
    /// Content size in points.
    pub size: [f32; 2],
    /// Outer size in points; when unknown the content size stands in.
    pub outer_size: Option<[f32; 2]>,
    /// Points-to-physical-pixels multiplier of the viewport (egui zoom factor × native scale
    /// factor), the same one that produced `position`/`outer_size` from `ViewportInfo`.
    pub scale_factor: f32,
}

impl ObservedFrame {
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn legacy(position: Option<[f32; 2]>, size: [f32; 2]) -> Self {
        Self {
            position,
            size,
            outer_size: None,
            scale_factor: 1.0,
        }
    }
}

/// Where and how a launch opens its first window.
#[derive(Clone, Debug, PartialEq)]
pub struct Restored {
    pub position: Option<[f32; 2]>,
    pub size: [f32; 2],
    pub mode: WindowMode,
    /// The display the window is placed on (index into the snapshot list), when known.
    pub monitor: Option<usize>,
    /// The display the restored fullscreen/maximized mode belongs to, when known.
    pub mode_monitor: Option<usize>,
    /// The target outer position in physical pixels, when known from a display-aware save.
    /// Used after the first frame to correct window managers that convert the builder's logical
    /// position with another display's scale factor.
    pub physical_position: Option<[f32; 2]>,
}

impl SavedWindow {
    fn is_sound(&self) -> bool {
        self.position
            .iter()
            .flatten()
            .chain(&self.size)
            .all(|value| value.is_finite())
            && self.size.iter().all(|side| *side >= SANE_SIDE)
            && self
                .anchor_px
                .iter()
                .flatten()
                .all(|value| value.is_finite())
            && self
                .outer_px
                .iter()
                .flatten()
                .all(|value| value.is_finite() && *value >= 0.0)
            && self
                .scale_factor
                .is_none_or(|scale| scale.is_finite() && scale > 0.0)
    }

    /// The first window for a launch on `screens`, whose main screen's usable area is `area`
    /// (`[x, y, width, height]`, top-left origin). `None` when what was saved cannot be used.
    pub fn restore(&self, screens: &Layout, area: Option<[f32; 4]>) -> Option<Restored> {
        if !self.is_sound() {
            return None;
        }
        let same_displays = !screens.is_empty() && *screens == self.screens;
        // On the displays it was saved on the window fits where it was, on whichever display that
        // was: no limit from the main one. On others it is brought within the main display's
        // usable area and centered, since the old position may lie off every screen.
        let (size, position) = if same_displays {
            (self.size, self.position)
        } else {
            let size = area.map_or(self.size, |[_, _, width, height]| {
                [self.size[0].min(width), self.size[1].min(height)]
            });
            let position = area.map(|[x, y, width, height]| {
                [x + (width - size[0]) / 2.0, y + (height - size[1]) / 2.0]
            });
            (size, position)
        };
        Some(Restored {
            position,
            size,
            mode: self.mode,
            monitor: None,
            mode_monitor: None,
            physical_position: None,
        })
    }

    /// The first window for a launch, using the displays currently attached.
    ///
    /// A new-format save names its display and the frame relative to it, so it returns to the
    /// same display and place across restarts, also when display indices changed or the
    /// display's scale factor differs. If that display is gone the ordinary size is centered on
    /// the primary (or first) display's usable area and clamped to it. Saves from before the
    /// display fields (or platforms that cannot identify displays) fall through to [`Self::restore`],
    /// which keeps their old `screens`-based behavior.
    pub fn restore_on_monitors(
        &self,
        monitors: &[MonitorSnapshot],
        screens: &Layout,
        area: Option<[f32; 4]>,
        zoom_factor: f32,
    ) -> Option<Restored> {
        if !self.is_sound() {
            return None;
        }
        if monitors.is_empty() {
            return self.restore(screens, area);
        }
        let Some(saved_monitor) = self.monitor.as_ref() else {
            return self.restore(screens, area);
        };
        let zoom = if zoom_factor.is_finite() && zoom_factor > 0.0 {
            zoom_factor
        } else {
            1.0
        };
        let primary = primary_index(monitors);
        let exact = find_monitor(saved_monitor, monitors);
        let normal_idx = resolve_monitor(saved_monitor, monitors, primary)?;
        let normal = &monitors[normal_idx];
        // ViewportInfo reports positions and sizes in egui points = physical / (zoom * native).
        let normal_points = normal.scale() * zoom;
        let work_physical = if normal.work_area.is_none() && saved_monitor.bounds == normal.bounds {
            // The platform no longer reports a usable area for the same display: reuse what the
            // same display saved before instead of treating the whole screen as usable.
            saved_monitor.work_area()
        } else {
            normal.work_area()
        };
        let work = logical_rect(work_physical, normal_points)?;
        if work[2] <= 0.0 || work[3] <= 0.0 {
            return None;
        }
        let saved_scale = self.scale_factor.unwrap_or(normal_points);
        let rescale = self.scale_factor.is_some();
        let base_size = if rescale {
            [
                self.size[0] * saved_scale / normal_points,
                self.size[1] * saved_scale / normal_points,
            ]
        } else {
            self.size
        };
        if !base_size.iter().all(|value| value.is_finite()) {
            return None;
        }
        let size = [
            base_size[0].min(work[2]).max(1.0),
            base_size[1].min(work[3]).max(1.0),
        ];
        let outer_on = |points: f32, inner: [f32; 2]| -> [f32; 2] {
            if let Some(outer_px) = self
                .outer_px
                .filter(|outer| outer.iter().all(|value| value.is_finite() && *value > 0.0))
            {
                let outer = [outer_px[0] / points, outer_px[1] / points];
                if outer.iter().all(|value| value.is_finite()) {
                    return [outer[0].max(inner[0]), outer[1].max(inner[1])];
                }
            }
            inner
        };
        let outer = outer_on(normal_points, size);
        let position = if exact.is_some()
            && let Some(anchor) = self
                .anchor_px
                .filter(|anchor| anchor.iter().all(|value| value.is_finite()))
        {
            let physical = [
                normal.bounds[0] as f64 + anchor[0] as f64,
                normal.bounds[1] as f64 + anchor[1] as f64,
            ];
            let logical = [
                (physical[0] / normal_points as f64) as f32,
                (physical[1] / normal_points as f64) as f32,
            ];
            if logical.iter().all(|value| value.is_finite()) {
                clamp_position(logical, outer, work)
            } else {
                clamp_position(center_position(size, work), outer, work)
            }
        } else {
            // The saved display is gone (or the save has no anchor): center on the fallback.
            clamp_position(center_position(size, work), outer, work)
        };
        let mut mode_monitor = None;
        if self.mode != WindowMode::Normal {
            mode_monitor = Some(
                self.mode_monitor
                    .as_ref()
                    .and_then(|saved| find_monitor(saved, monitors))
                    .unwrap_or(normal_idx),
            );
        }
        let mut placement_monitor = normal_idx;
        let mut placement_position = Some(position);
        let mut placement_size = size;
        let mut placement_points = normal_points;
        if self.mode != WindowMode::Normal
            && let Some(mode_idx) = mode_monitor
            && mode_idx != normal_idx
        {
            let target = &monitors[mode_idx];
            let target_points = target.scale() * zoom;
            let target_work = logical_rect(target.work_area(), target_points)?;
            if target_work[2] <= 0.0 || target_work[3] <= 0.0 {
                return None;
            }
            let physical_size = if rescale {
                [self.size[0] * saved_scale, self.size[1] * saved_scale]
            } else {
                [size[0] * normal_points, size[1] * normal_points]
            };
            let target_size = [
                (physical_size[0] / target_points).min(target_work[2]),
                (physical_size[1] / target_points).min(target_work[3]),
            ];
            if !target_size.iter().all(|value| value.is_finite()) {
                return None;
            }
            placement_size = [target_size[0].max(1.0), target_size[1].max(1.0)];
            let target_outer = outer_on(target_points, placement_size);
            placement_position = Some(clamp_position(
                center_position(placement_size, target_work),
                target_outer,
                target_work,
            ));
            placement_monitor = mode_idx;
            placement_points = target_points;
        }
        let physical_position = placement_position.map(|position| {
            [
                position[0] * placement_points,
                position[1] * placement_points,
            ]
        });
        Some(Restored {
            position: placement_position,
            size: placement_size,
            mode: self.mode,
            monitor: Some(placement_monitor),
            mode_monitor,
            physical_position,
        })
    }

    /// The state to keep after seeing a window in `state` with `frame` (position, size): its
    /// ordinary frame is replaced only while it is shown normally, and nothing changes while it
    /// is minimized.
    #[cfg_attr(not(test), allow(dead_code))]
    pub fn observe(
        previous: Option<&Self>,
        state: WindowState,
        frame: (Option<[f32; 2]>, [f32; 2]),
        screens: &Layout,
    ) -> Option<Self> {
        Self::observe_on_monitors(
            previous,
            state,
            ObservedFrame::legacy(frame.0, frame.1),
            screens,
            &[],
        )
    }

    /// Like [`Self::observe`], with the displays and the window's scale known: the current
    /// display and the frame's physical anchor are remembered alongside the legacy fields.
    ///
    /// A maximized or fullscreen window updates only its mode and `mode_monitor`, keeping the
    /// last ordinary frame and display untouched. Where the platform hides the position
    /// (Wayland), the ordinary frame is kept without a display/anchor so the OS still places it.
    pub fn observe_on_monitors(
        previous: Option<&Self>,
        state: WindowState,
        frame: ObservedFrame,
        screens: &Layout,
        monitors: &[MonitorSnapshot],
    ) -> Option<Self> {
        let mode = state.mode()?;
        let fields = monitor_fields(frame, monitors);
        match (mode, previous) {
            (WindowMode::Normal, _) => Some(Self {
                position: frame.position,
                size: frame.size,
                mode,
                screens: screens.clone(),
                monitor: fields.as_ref().map(|fields| fields.monitor.clone()),
                anchor_px: fields.as_ref().map(|fields| fields.anchor_px),
                outer_px: fields.as_ref().map(|fields| fields.outer_px),
                scale_factor: fields.as_ref().map(|fields| fields.scale_factor),
                mode_monitor: None,
            }),
            // Maximized or fullscreen: the frame to come back to is the last ordinary one. With
            // none (the launch opened this way), the window's own frame stands in for it.
            (_, Some(previous)) => {
                let mut saved = previous.clone();
                saved.mode = mode;
                if let Some(fields) = fields {
                    saved.mode_monitor = Some(fields.monitor);
                } else if monitors.is_empty() {
                    saved.mode_monitor = None;
                }
                Some(saved)
            }
            (_, None) => Some(Self {
                position: frame.position,
                size: frame.size,
                mode,
                screens: screens.clone(),
                monitor: fields.as_ref().map(|fields| fields.monitor.clone()),
                anchor_px: fields.as_ref().map(|fields| fields.anchor_px),
                outer_px: fields.as_ref().map(|fields| fields.outer_px),
                scale_factor: fields.as_ref().map(|fields| fields.scale_factor),
                mode_monitor: fields.as_ref().map(|fields| fields.monitor.clone()),
            }),
        }
    }
}

struct MonitorFields {
    monitor: MonitorRef,
    anchor_px: [f32; 2],
    outer_px: [f32; 2],
    scale_factor: f32,
}

/// The display and physical anchor of `frame` on `monitors`, or `None` when the platform hides
/// the position, the geometry is unusable, or no display is known.
fn monitor_fields(frame: ObservedFrame, monitors: &[MonitorSnapshot]) -> Option<MonitorFields> {
    if monitors.is_empty() {
        return None;
    }
    let position = frame.position?;
    let scale = frame.scale_factor;
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    if !position.iter().all(|value| value.is_finite()) {
        return None;
    }
    let outer_size = frame
        .outer_size
        .filter(|size| size.iter().all(|value| value.is_finite() && *value >= 0.0))
        .unwrap_or(frame.size);
    if !outer_size
        .iter()
        .all(|value| value.is_finite() && *value > 0.0)
    {
        return None;
    }
    let physical_position = [position[0] * scale, position[1] * scale];
    let outer_px = [outer_size[0] * scale, outer_size[1] * scale];
    let primary = primary_index(monitors);
    let index = monitor_for_rect(
        [
            physical_position[0],
            physical_position[1],
            outer_px[0],
            outer_px[1],
        ],
        monitors,
        primary,
    )?;
    let monitor = &monitors[index];
    let anchor_px = [
        physical_position[0] - monitor.bounds[0] as f32,
        physical_position[1] - monitor.bounds[1] as f32,
    ];
    if !anchor_px.iter().all(|value| value.is_finite()) {
        return None;
    }
    Some(MonitorFields {
        monitor: monitor.to_ref(),
        anchor_px,
        outer_px,
        scale_factor: scale,
    })
}

/// A physical rectangle as logical points on a display with `scale`.
fn logical_rect(rect: [i32; 4], scale: f32) -> Option<[f32; 4]> {
    if !scale.is_finite() || scale <= 0.0 {
        return None;
    }
    let out = [
        rect[0] as f32 / scale,
        rect[1] as f32 / scale,
        rect[2] as f32 / scale,
        rect[3] as f32 / scale,
    ];
    out.iter().all(|value| value.is_finite()).then_some(out)
}

fn center_position(size: [f32; 2], area: [f32; 4]) -> [f32; 2] {
    [
        area[0] + (area[2] - size[0]) / 2.0,
        area[1] + (area[3] - size[1]) / 2.0,
    ]
}

/// Keeps the window's outer rectangle (the top-left `position` anchors) inside `area`, so its
/// title bar and body stay reachable. `outer` is the outer size; it is never smaller than the
/// content size.
fn clamp_position(position: [f32; 2], outer: [f32; 2], area: [f32; 4]) -> [f32; 2] {
    let max_x = area[0] + (area[2] - outer[0]).max(0.0);
    let max_y = area[1] + (area[3] - outer[1]).max(0.0);
    let x = if position[0].is_finite() {
        position[0].clamp(area[0], max_x.max(area[0]))
    } else {
        area[0]
    };
    let y = if position[1].is_finite() {
        position[1].clamp(area[1], max_y.max(area[1]))
    } else {
        area[1]
    };
    [x, y]
}

#[cfg(test)]
mod tests {
    use super::*;

    fn screens() -> Layout {
        vec![[0, 0, 1512, 982]]
    }

    fn saved() -> SavedWindow {
        SavedWindow {
            position: Some([120.0, 80.0]),
            size: [1300.0, 800.0],
            mode: WindowMode::Normal,
            screens: screens(),
            monitor: None,
            anchor_px: None,
            outer_px: None,
            scale_factor: None,
            mode_monitor: None,
        }
    }

    const AREA: Option<[f32; 4]> = Some([0.0, 38.0, 1512.0, 944.0]);

    #[test]
    fn the_same_displays_put_the_window_where_it_was() {
        let restored = saved().restore(&screens(), AREA).expect("usable");
        assert_eq!(restored.position, Some([120.0, 80.0]));
        assert_eq!(restored.size, [1300.0, 800.0]);
        assert_eq!(restored.mode, WindowMode::Normal);
    }

    #[test]
    fn other_displays_center_the_window_on_the_main_screen() {
        let now = vec![[0, 0, 1280, 800]];
        let restored = saved()
            .restore(&now, Some([0.0, 25.0, 1280.0, 775.0]))
            .expect("usable");
        // Bigger than the screen's usable area: shrunk to it, then centered.
        assert_eq!(restored.size, [1280.0, 775.0]);
        assert_eq!(restored.position, Some([0.0, 25.0]));
    }

    #[test]
    fn where_the_platform_cannot_say_only_size_and_mode_return() {
        let blind = SavedWindow {
            screens: Vec::new(),
            ..saved()
        };
        let restored = blind.restore(&Vec::new(), None).expect("usable");
        assert_eq!(restored.position, None);
        assert_eq!(restored.size, [1300.0, 800.0]);
    }

    #[test]
    fn a_window_whose_position_is_hidden_keeps_its_size_and_mode() {
        let wayland = SavedWindow::observe(
            None,
            WindowState::Normal,
            (None, [1300.0, 800.0]),
            &Vec::new(),
        )
        .expect("normal");
        assert_eq!(wayland.position, None);
        let restored = wayland.restore(&Vec::new(), None).expect("usable");
        assert_eq!(restored.position, None);
        assert_eq!(restored.size, [1300.0, 800.0]);
    }

    #[test]
    fn on_the_same_displays_the_size_is_not_limited_to_the_main_one() {
        // Saved on a large external display: bigger than the main display's usable area.
        let big = SavedWindow {
            position: Some([2600.0, 40.0]),
            size: [2200.0, 1200.0],
            screens: screens(),
            ..saved()
        };
        let restored = big.restore(&screens(), AREA).expect("usable");
        assert_eq!(restored.size, [2200.0, 1200.0]);
        assert_eq!(restored.position, Some([2600.0, 40.0]));
    }

    #[test]
    fn a_small_size_is_kept_for_the_tab_to_raise_to_its_own_minimum() {
        let pine = SavedWindow {
            size: [700.0, 500.0],
            ..saved()
        };
        let restored = pine.restore(&screens(), AREA).expect("usable");
        assert_eq!(restored.size, [700.0, 500.0]);
    }

    #[test]
    fn garbage_is_not_restored() {
        for bad in [
            SavedWindow {
                size: [f32::NAN, 800.0],
                ..saved()
            },
            SavedWindow {
                position: Some([f32::INFINITY, 0.0]),
                ..saved()
            },
            SavedWindow {
                size: [0.0, 800.0],
                ..saved()
            },
            SavedWindow {
                size: [20.0, 20.0],
                ..saved()
            },
        ] {
            assert_eq!(bad.restore(&screens(), AREA), None);
        }
    }

    #[test]
    fn a_fullscreen_window_remembers_the_frame_it_leaves_to() {
        let normal = SavedWindow::observe(
            None,
            WindowState::Normal,
            (Some([120.0, 80.0]), [1300.0, 800.0]),
            &screens(),
        )
        .expect("normal");
        let full = SavedWindow::observe(
            Some(&normal),
            WindowState::Fullscreen,
            (Some([0.0, 0.0]), [1512.0, 982.0]),
            &screens(),
        )
        .expect("fullscreen");
        assert_eq!(full.mode, WindowMode::Fullscreen);
        assert_eq!(full.position, Some([120.0, 80.0]));
        assert_eq!(full.size, [1300.0, 800.0]);
    }

    #[test]
    fn leaving_a_mode_takes_the_new_frame() {
        let full = SavedWindow {
            mode: WindowMode::Maximized,
            ..saved()
        };
        let back = SavedWindow::observe(
            Some(&full),
            WindowState::Normal,
            (Some([10.0, 20.0]), [1000.0, 700.0]),
            &screens(),
        )
        .expect("normal");
        assert_eq!(back.mode, WindowMode::Normal);
        assert_eq!(back.size, [1000.0, 700.0]);
    }

    #[test]
    fn a_minimized_window_changes_nothing() {
        let kept = saved();
        assert_eq!(
            SavedWindow::observe(
                Some(&kept),
                WindowState::Minimized,
                (Some([0.0, 0.0]), [10.0, 10.0]),
                &screens()
            ),
            None
        );
    }

    #[test]
    fn a_launch_that_opens_maximized_keeps_its_own_frame_as_the_one_to_return_to() {
        let seen = SavedWindow::observe(
            None,
            WindowState::Maximized,
            (Some([0.0, 38.0]), [1512.0, 944.0]),
            &screens(),
        )
        .expect("maximized");
        assert_eq!(seen.mode, WindowMode::Maximized);
        assert_eq!(seen.size, [1512.0, 944.0]);
    }

    #[test]
    fn it_round_trips_through_json() {
        let json = serde_json::to_string(&saved()).expect("encode");
        assert_eq!(
            serde_json::from_str::<SavedWindow>(&json).expect("decode"),
            saved()
        );
    }

    fn monitor(
        id: &str,
        name: &str,
        bounds: [i32; 4],
        work_area: Option<[i32; 4]>,
        scale: f32,
        primary: bool,
    ) -> MonitorSnapshot {
        MonitorSnapshot {
            native_id: Some(id.into()),
            name: Some(name.into()),
            bounds,
            work_area,
            scale_factor: scale,
            refresh_millihertz: Some(60_000),
            primary,
        }
    }

    /// Primary 1920x1080 at 2x; a 2560x1440 external at 1x to its right; a third 1512x982.
    fn three_monitors() -> Vec<MonitorSnapshot> {
        vec![
            monitor(
                "1",
                "Built-in",
                [0, 0, 1920, 1080],
                Some([0, 60, 1920, 1020]),
                2.0,
                true,
            ),
            monitor(
                "2",
                "External",
                [1920, 0, 2560, 1440],
                Some([1920, 30, 2560, 1410]),
                1.0,
                false,
            ),
            monitor(
                "3",
                "Third",
                [4480, 0, 1512, 982],
                Some([4480, 30, 1512, 952]),
                1.0,
                false,
            ),
        ]
    }

    fn observed_normal(
        position: [f32; 2],
        size: [f32; 2],
        outer_size: [f32; 2],
        scale: f32,
        monitors: &[MonitorSnapshot],
    ) -> SavedWindow {
        SavedWindow::observe_on_monitors(
            None,
            WindowState::Normal,
            ObservedFrame {
                position: Some(position),
                size,
                outer_size: Some(outer_size),
                scale_factor: scale,
            },
            &Vec::new(),
            monitors,
        )
        .expect("normal")
    }

    #[test]
    fn a_new_save_remembers_its_display_anchor_and_physical_outer_size() {
        let monitors = three_monitors();
        let saved = observed_normal(
            [2000.0, 100.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            1.0,
            &monitors,
        );
        assert_eq!(saved.monitor, Some(monitors[1].to_ref()));
        assert_eq!(saved.anchor_px, Some([80.0, 100.0]));
        assert_eq!(saved.outer_px, Some([1204.0, 830.0]));
        assert_eq!(saved.scale_factor, Some(1.0));
        assert_eq!(saved.position, Some([2000.0, 100.0]));
        assert_eq!(saved.size, [1200.0, 800.0]);
        let restored = saved
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.monitor, Some(1));
        assert_eq!(restored.mode, WindowMode::Normal);
        assert_eq!(restored.position, Some([2000.0, 100.0]));
        assert_eq!(restored.size, [1200.0, 800.0]);
    }

    #[test]
    fn a_new_save_round_trips_through_json_with_all_fields() {
        let monitors = three_monitors();
        let mut saved = observed_normal(
            [2000.0, 100.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            1.0,
            &monitors,
        );
        saved.mode = WindowMode::Maximized;
        saved.mode_monitor = Some(monitors[1].to_ref());
        let json = serde_json::to_string(&saved).expect("encode");
        let decoded: SavedWindow = serde_json::from_str(&json).expect("decode");
        assert_eq!(decoded, saved);
        assert!(json.contains("anchor_px"));
        assert!(json.contains("mode_monitor"));
    }

    #[test]
    fn an_old_json_without_the_display_fields_reads_as_none_and_still_restores() {
        let old = r#"{
            "position":[120.0,80.0],
            "size":[1300.0,800.0],
            "mode":"normal",
            "screens":[[0,0,1512,982]]
        }"#;
        let saved: SavedWindow = serde_json::from_str(old).expect("old save");
        assert_eq!(saved.monitor, None);
        assert_eq!(saved.anchor_px, None);
        assert_eq!(saved.outer_px, None);
        assert_eq!(saved.scale_factor, None);
        assert_eq!(saved.mode_monitor, None);
        // Even with displays known now, a legacy save keeps the old screens-based result.
        let monitors = three_monitors();
        let restored = saved
            .restore_on_monitors(&monitors, &screens(), AREA, 1.0)
            .expect("usable");
        assert_eq!(restored.position, Some([120.0, 80.0]));
        assert_eq!(restored.size, [1300.0, 800.0]);
        assert_eq!(restored.monitor, None);
    }

    #[test]
    fn legacy_restore_uses_the_work_area_it_is_given_in_egui_points() {
        let legacy = SavedWindow {
            screens: vec![[0, 0, 1512, 982]],
            ..saved()
        };
        // Current screens differ; the area is already in egui points at zoom 1.25.
        let now = vec![[0, 0, 1280, 800]];
        let area = Some([0.0, 30.4, 1209.6, 755.2]);
        let restored = legacy.restore(&now, area).expect("usable");
        // Saved 1300x800 is wider than the area: clamped to 1209.6x755.2, centered at the min.
        assert_eq!(restored.size, [1209.6, 755.2]);
        assert_eq!(restored.position, Some([0.0, 30.4]));
    }

    #[test]
    fn changing_dpi_moves_the_logical_position_and_size_but_keeps_the_physical_ones() {
        let monitors = three_monitors();
        let mut saved = observed_normal(
            [2000.0, 100.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            1.0,
            &monitors,
        );
        // The same display now runs at 2x: same native id and bounds, new scale.
        let mut changed = monitors.clone();
        changed[1].bounds = [1920, 0, 2560, 2880];
        changed[1].scale_factor = 2.0;
        changed[1].work_area = Some([1920, 60, 2560, 2820]); // doubled physical area
        let restored = saved
            .restore_on_monitors(&changed, &Vec::new(), None, 1.0)
            .expect("usable");
        // Physical outer position 1920+80 = 2000 -> logical 1000 at 2x.
        assert_eq!(restored.position, Some([1000.0, 50.0]));
        // Physical inner size 1200x800 -> 600x400 logical at 2x.
        assert_eq!(restored.size, [600.0, 400.0]);
        assert_eq!(restored.monitor, Some(1));
        // Saving again converts back to the same physical anchor.
        saved = observed_normal(
            [1000.0, 50.0],
            [600.0, 400.0],
            [602.0, 415.0],
            2.0,
            &changed,
        );
        assert_eq!(saved.anchor_px, Some([80.0, 100.0]));
        assert_eq!(saved.scale_factor, Some(2.0));
        assert_eq!(saved.outer_px, Some([1204.0, 830.0]));
    }

    #[test]
    fn a_disconnected_display_centers_on_the_primary_inside_its_work_area() {
        let monitors = three_monitors();
        let saved = observed_normal(
            [4600.0, 100.0],
            [1000.0, 700.0],
            [1010.0, 730.0],
            1.0,
            &monitors,
        );
        assert_eq!(saved.monitor, Some(monitors[2].to_ref()));
        // The third display is gone.
        let remaining = monitors[..2].to_vec();
        let restored = saved
            .restore_on_monitors(&remaining, &Vec::new(), None, 1.0)
            .expect("usable");
        // Primary work area in logical points: [0, 30, 960, 510]. The primary runs at 2x, so
        // the saved 1000x700 at 1x becomes 500x350 logical here, centered.
        assert_eq!(restored.monitor, Some(0));
        assert_eq!(restored.size, [500.0, 350.0]);
        assert_eq!(restored.position, Some([230.0, 110.0]));
        // Everything is inside the primary's usable area.
        let pos = restored.position.unwrap();
        assert!(pos[0] >= 0.0 && pos[0] + restored.size[0] <= 960.0);
        assert!(pos[1] >= 30.0 && pos[1] + restored.size[1] <= 540.0);
    }

    #[test]
    fn a_disconnected_display_with_a_fitting_window_is_centered() {
        let monitors = three_monitors();
        let saved = observed_normal(
            [4600.0, 100.0],
            [800.0, 600.0],
            [810.0, 630.0],
            1.0,
            &monitors,
        );
        let remaining = monitors[..2].to_vec();
        let restored = saved
            .restore_on_monitors(&remaining, &Vec::new(), None, 1.0)
            .expect("usable");
        // 800x600 at 1x is 400x300 logical on the primary at 2x, centered in its work area
        // [0, 30, 960, 510].
        assert_eq!(restored.size, [400.0, 300.0]);
        assert_eq!(restored.position, Some([280.0, 135.0]));
    }

    #[test]
    fn an_oversized_window_is_clamped_to_the_target_work_area() {
        let monitors = three_monitors();
        let saved = observed_normal(
            [2000.0, 100.0],
            [4000.0, 3000.0],
            [4010.0, 3030.0],
            1.0,
            &monitors,
        );
        let restored = saved
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.size, [2560.0, 1410.0]);
        assert_eq!(restored.position, Some([1920.0, 30.0]));
    }

    #[test]
    fn a_restored_position_with_garbage_or_offscreen_anchor_is_clamped() {
        let monitors = three_monitors();
        let saved = observed_normal(
            [2000.0, 100.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            1.0,
            &monitors,
        );
        for anchor in [[-9000.0, -9000.0], [9000.0, 9000.0]] {
            let mut bad = saved.clone();
            bad.anchor_px = Some(anchor);
            let restored = bad
                .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
                .expect("clamped, not lost");
            let pos = restored.position.unwrap();
            let area = [1920.0, 30.0, 2560.0, 1410.0];
            assert!(pos[0] >= area[0]);
            assert!(pos[1] >= area[1]);
            assert!(pos[0] + restored.size[0] <= area[0] + area[2]);
            assert!(pos[1] + restored.size[1] <= area[1] + area[3]);
        }
    }

    #[test]
    fn non_finite_new_fields_are_rejected_or_ignored_safely() {
        let monitors = three_monitors();
        let saved = observed_normal(
            [2000.0, 100.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            1.0,
            &monitors,
        );
        for bad in [
            SavedWindow {
                anchor_px: Some([f32::NAN, 0.0]),
                ..saved.clone()
            },
            SavedWindow {
                outer_px: Some([f32::INFINITY, 10.0]),
                ..saved.clone()
            },
            SavedWindow {
                scale_factor: Some(0.0),
                ..saved.clone()
            },
        ] {
            assert_eq!(
                bad.restore_on_monitors(&monitors, &Vec::new(), None, 1.0),
                None
            );
        }
        // A garbage mode display descriptor is only a failed match: fall back to the ordinary
        // frame's display (monitor 1 here), not the primary.
        let garbage_mode = SavedWindow {
            mode: WindowMode::Fullscreen,
            mode_monitor: Some(MonitorRef {
                bounds: [0, 0, 0, 0],
                scale_factor: f32::NAN,
                ..Default::default()
            }),
            ..saved.clone()
        };
        let restored = garbage_mode
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("fallback");
        assert_eq!(restored.mode_monitor, Some(1));
        // Garbage monitor descriptor with otherwise sane fields falls back to primary safely.
        let garbage_monitor = SavedWindow {
            monitor: Some(MonitorRef {
                native_id: Some(String::new()),
                name: Some("Missing".into()),
                bounds: [-99999, 0, 10, 10],
                work_area: Some([0, 0, 0, 0]),
                scale_factor: -1.0,
                refresh_millihertz: None,
            }),
            anchor_px: Some([f32::NAN, 0.0]),
            ..saved
        };
        // NaN anchor fails soundness; a finite off-screen anchor falls back and clamps.
        assert_eq!(
            garbage_monitor.restore_on_monitors(&monitors, &Vec::new(), None, 1.0),
            None
        );
        let garbage_monitor = SavedWindow {
            anchor_px: Some([500.0, 500.0]),
            ..garbage_monitor
        };
        let restored = garbage_monitor
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("fallback");
        assert_eq!(restored.monitor, Some(0));
        let pos = restored.position.unwrap();
        assert!(pos.iter().all(|value| value.is_finite()));
    }

    #[test]
    fn fullscreen_and_maximized_keep_the_ordinary_frame_and_remember_their_own_display() {
        let monitors = three_monitors();
        let normal = observed_normal(
            [100.0, 80.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            2.0,
            &monitors,
        );
        assert_eq!(normal.monitor, Some(monitors[0].to_ref()));
        assert_eq!(normal.anchor_px, Some([200.0, 160.0]));
        // Fullscreen on the external display (logical rect of its bounds).
        let full = SavedWindow::observe_on_monitors(
            Some(&normal),
            WindowState::Fullscreen,
            ObservedFrame {
                position: Some([1920.0, 0.0]),
                size: [2560.0, 1440.0],
                outer_size: Some([2560.0, 1440.0]),
                scale_factor: 1.0,
            },
            &Vec::new(),
            &monitors,
        )
        .expect("fullscreen");
        assert_eq!(full.mode, WindowMode::Fullscreen);
        assert_eq!(full.mode_monitor, Some(monitors[1].to_ref()));
        // Ordinary frame on the primary is untouched.
        assert_eq!(full.monitor, Some(monitors[0].to_ref()));
        assert_eq!(full.anchor_px, Some([200.0, 160.0]));
        assert_eq!(full.position, Some([100.0, 80.0]));
        assert_eq!(full.size, [1200.0, 800.0]);

        let restored = full
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.mode, WindowMode::Fullscreen);
        assert_eq!(restored.mode_monitor, Some(1));
        // Placed on the fullscreen display (center there, physical size preserved and clamped to
        // its work area): 1200x800 logical at 2x is 2400x1600 physical.
        assert_eq!(restored.monitor, Some(1));
        assert_eq!(restored.size, [2400.0, 1410.0]);
        assert_eq!(restored.position, Some([2000.0, 30.0]));

        // Maximized there keeps the same fullscreen display and ordinary frame.
        let max = SavedWindow::observe_on_monitors(
            Some(&normal),
            WindowState::Maximized,
            ObservedFrame {
                position: Some([1920.0, 0.0]),
                size: [2560.0, 1410.0],
                outer_size: Some([2560.0, 1440.0]),
                scale_factor: 1.0,
            },
            &Vec::new(),
            &monitors,
        )
        .expect("maximized");
        assert_eq!(max.mode, WindowMode::Maximized);
        assert_eq!(max.mode_monitor, Some(monitors[1].to_ref()));
        assert_eq!(max.position, Some([100.0, 80.0]));
        let restored = max
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.mode, WindowMode::Maximized);
        assert_eq!(restored.mode_monitor, Some(1));
        assert_eq!(restored.monitor, Some(1));
    }

    #[test]
    fn a_disconnected_mode_display_falls_back_to_primary() {
        let monitors = three_monitors();
        let normal = observed_normal(
            [100.0, 80.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            2.0,
            &monitors,
        );
        let mut full = normal.clone();
        full.mode = WindowMode::Fullscreen;
        full.mode_monitor = Some(monitors[2].to_ref());
        let remaining = monitors[..2].to_vec();
        let restored = full
            .restore_on_monitors(&remaining, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.mode, WindowMode::Fullscreen);
        assert_eq!(restored.mode_monitor, Some(0));
        assert_eq!(restored.monitor, Some(0));
    }

    #[test]
    fn a_disconnected_mode_display_falls_back_to_the_ordinary_frames_display() {
        let monitors = three_monitors();
        // Ordinary frame on the connected secondary display (monitor 1), not the primary.
        let normal = observed_normal(
            [2000.0, 100.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            1.0,
            &monitors,
        );
        assert_eq!(normal.monitor, Some(monitors[1].to_ref()));
        let mut full = normal.clone();
        full.mode = WindowMode::Fullscreen;
        full.mode_monitor = Some(monitors[2].to_ref()); // third display, now disconnected
        let remaining = monitors[..2].to_vec();
        let restored = full
            .restore_on_monitors(&remaining, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.mode, WindowMode::Fullscreen);
        assert_eq!(restored.mode_monitor, Some(1));
        assert_eq!(restored.monitor, Some(1));
        // The ordinary frame on the secondary stays where it was.
        assert_eq!(restored.position, Some([2000.0, 100.0]));
    }

    #[test]
    fn leaving_a_mode_drops_mode_monitor_and_saves_the_new_ordinary_frame() {
        let monitors = three_monitors();
        let normal = observed_normal(
            [100.0, 80.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            2.0,
            &monitors,
        );
        let mut full = normal.clone();
        full.mode = WindowMode::Fullscreen;
        full.mode_monitor = Some(monitors[1].to_ref());
        let back = SavedWindow::observe_on_monitors(
            Some(&full),
            WindowState::Normal,
            ObservedFrame {
                position: Some([2000.0, 100.0]),
                size: [1000.0, 700.0],
                outer_size: Some([1004.0, 730.0]),
                scale_factor: 1.0,
            },
            &Vec::new(),
            &monitors,
        )
        .expect("normal");
        assert_eq!(back.mode, WindowMode::Normal);
        assert_eq!(back.mode_monitor, None);
        assert_eq!(back.monitor, Some(monitors[1].to_ref()));
        assert_eq!(back.anchor_px, Some([80.0, 100.0]));
        assert_eq!(back.position, Some([2000.0, 100.0]));
    }

    #[test]
    fn a_minimized_window_changes_nothing_with_displays_known() {
        let monitors = three_monitors();
        let normal = observed_normal(
            [2000.0, 100.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            1.0,
            &monitors,
        );
        assert_eq!(
            SavedWindow::observe_on_monitors(
                Some(&normal),
                WindowState::Minimized,
                ObservedFrame {
                    position: Some([0.0, 0.0]),
                    size: [10.0, 10.0],
                    outer_size: Some([10.0, 10.0]),
                    scale_factor: 1.0,
                },
                &Vec::new(),
                &monitors,
            ),
            None
        );
    }

    #[test]
    fn egui_zoom_is_part_of_the_points_to_physical_multiplier() {
        // One native 2x display, 3840x2160 physical = 1920x1080 logical at zoom 1.
        let monitors = vec![monitor(
            "1",
            "Main",
            [0, 0, 3840, 2160],
            Some([0, 0, 3840, 2160]),
            2.0,
            true,
        )];
        // Primary native 2x, egui zoom 1.25 -> 2.5 physical pixels per egui point.
        let zoomed = observed_normal(
            [100.0, 80.0],
            [1000.0, 600.0],
            [1004.0, 630.0],
            2.5,
            &monitors,
        );
        // Physical outer position = 100 * 2.5 = 250, 80 * 2.5 = 200; anchor on primary.
        assert_eq!(zoomed.anchor_px, Some([250.0, 200.0]));
        assert_eq!(zoomed.outer_px, Some([2510.0, 1575.0]));
        assert_eq!(zoomed.scale_factor, Some(2.5));

        // Relaunch at zoom 1.0 on the same native 2x display: physical position is preserved,
        // so the logical position/size in the new (unzoomed) points are larger.
        let unzoomed = zoomed
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(unzoomed.position, Some([125.0, 100.0]));
        assert_eq!(unzoomed.size, [1250.0, 750.0]);
        assert_eq!(unzoomed.physical_position, Some([250.0, 200.0]));

        // Relaunch at the same zoom 1.25: the logical frame round-trips.
        let same_zoom = zoomed
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.25)
            .expect("usable");
        assert_eq!(same_zoom.position, Some([100.0, 80.0]));
        assert_eq!(same_zoom.size, [1000.0, 600.0]);
        assert_eq!(same_zoom.physical_position, Some([250.0, 200.0]));
    }

    #[test]
    fn the_outer_frame_is_used_when_clamping_the_outer_position() {
        let monitors = three_monitors();
        let saved = observed_normal(
            [2000.0, 100.0],
            [2500.0, 1300.0],
            [2600.0, 1500.0],
            1.0,
            &monitors,
        );
        // Work area [1920, 30, 2560, 1410]; inner 2500x1300 fits, but the 2600x1500 outer frame
        // exceeds it in both directions and must anchor at its top-left edge.
        let restored = saved
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.size, [2500.0, 1300.0]);
        assert_eq!(restored.position, Some([1920.0, 30.0]));
    }

    #[test]
    fn negative_virtual_screen_positions_restore_inside_the_negative_work_area() {
        let monitors = vec![
            monitor(
                "1",
                "Main",
                [0, 0, 1920, 1080],
                Some([0, 30, 1920, 1050]),
                1.0,
                true,
            ),
            monitor(
                "2",
                "Left",
                [-2560, -360, 2560, 1440],
                Some([-2560, -360, 2560, 1440]),
                1.0,
                false,
            ),
        ];
        let saved = SavedWindow::observe_on_monitors(
            None,
            WindowState::Normal,
            ObservedFrame {
                position: Some([-2000.0, -300.0]),
                size: [1000.0, 700.0],
                outer_size: Some([1010.0, 730.0]),
                scale_factor: 1.0,
            },
            &Vec::new(),
            &monitors,
        )
        .expect("normal");
        assert_eq!(saved.monitor, Some(monitors[1].to_ref()));
        assert_eq!(saved.anchor_px, Some([560.0, 60.0]));
        let restored = saved
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.monitor, Some(1));
        assert_eq!(restored.position, Some([-2000.0, -300.0]));
        assert_eq!(restored.size, [1000.0, 700.0]);

        // A frame pushed past the left/top work-area edges clamps into the negative area.
        let mut off = saved;
        off.anchor_px = Some([-9000.0, -9000.0]);
        let restored = off
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("clamped");
        assert_eq!(restored.position, Some([-2560.0, -360.0]));
    }

    #[test]
    fn a_missing_platform_work_area_reuses_the_saved_work_area_of_the_same_display() {
        let monitors = three_monitors();
        let saved = observed_normal(
            [2000.0, 100.0],
            [1200.0, 800.0],
            [1204.0, 830.0],
            1.0,
            &monitors,
        );
        let mut without_area = monitors.clone();
        without_area[1].work_area = None;
        // Saved work area on the same bounds [1920, 30, 2560, 1410] still applies.
        let restored = saved
            .restore_on_monitors(&without_area, &Vec::new(), None, 1.0)
            .expect("usable");
        assert_eq!(restored.position, Some([2000.0, 100.0]));
        let mut off_bottom = saved;
        off_bottom.anchor_px = Some([80.0, 10_000.0]);
        let restored = off_bottom
            .restore_on_monitors(&without_area, &Vec::new(), None, 1.0)
            .expect("clamped");
        // Bottom limit = work area bottom 1440 - outer height 830 = 610.
        assert_eq!(restored.position, Some([2000.0, 610.0]));
    }

    #[test]
    fn where_the_platform_hides_the_position_the_display_is_not_saved() {
        let monitors = three_monitors();
        let saved = SavedWindow::observe_on_monitors(
            None,
            WindowState::Normal,
            ObservedFrame {
                position: None,
                size: [1100.0, 700.0],
                outer_size: None,
                scale_factor: 1.0,
            },
            &Vec::new(),
            &monitors,
        )
        .expect("normal");
        assert_eq!(saved.position, None);
        assert_eq!(saved.monitor, None);
        assert_eq!(saved.anchor_px, None);
        assert_eq!(saved.outer_px, None);
        assert_eq!(saved.scale_factor, None);
        let restored = saved
            .restore_on_monitors(&monitors, &Vec::new(), None, 1.0)
            .expect("usable");
        // Legacy screens/area are empty on such a platform: no position is invented.
        assert_eq!(restored.position, None);
        assert_eq!(restored.size, [1100.0, 700.0]);
    }
}
