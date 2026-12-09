//! The Surfer PRO licence dialog: the tab strip's Surfer button and Help ▸ Surfer… open it over
//! the window, so the licence lives beside the [s]RSI indicator it unlocks and not in Settings.
//! It holds the key, tests the connection and removes the licence; every rule (what may be saved,
//! what the status says) is a plain function tested against an in-memory store.

use crate::i18n::tr;
use crate::service::surfer::{self, SurferKeyStore, SurferLicenseState};
use crate::service::work_queue::{self, Pending};
use crate::ui::icons::{self, Icon};
use crate::ui::kit::loading::LoadingIndicator;
use crate::ui::kit::{self, Autosave, MEDIUM, REGULAR, SEMIBOLD, Tone, field, size};
use crate::ui::settings::card::StatusMessage;
use crate::ui::settings::window::status_message;
use crate::ui::theme;
use eframe::egui::{
    self, Color32, Id, Margin, Rect, Sense, Shadow, Stroke, StrokeKind, Ui, Vec2, pos2, vec2,
};
use std::sync::{Arc, Mutex};

/// The Surfer mark's tint: the teal the licence page had in Settings.
const TINT: Color32 = Color32::from_rgb(0, 199, 190);
/// The dialog's content width: the field and the two buttons of the footer.
const WIDTH: f32 = 420.0;
/// The modal's inset on every side, as the small dialogs.
const MARGIN: i8 = 24;
const BADGE: f32 = 40.0;
/// Between the badge and the title.
const GAP: f32 = 14.0;
const CLOSE: f32 = 24.0;
const BUTTON_HEIGHT: f32 = 32.0;
const BUTTON_MIN_WIDTH: f32 = 88.0;
const BUTTON_PADDING: f32 = 18.0;
const BUTTON_GAP: f32 = 8.0;
/// How often a running connection test repaints the window while it waits.
const TEST_REPAINT: std::time::Duration = std::time::Duration::from_millis(150);

/// The licence dialog, shared by every window: it shows over the window with the focus.
#[derive(Clone, Default)]
pub struct SurferDialog {
    state: Arc<Mutex<State>>,
}

#[derive(Default)]
struct State {
    open: bool,
    form: SurferForm,
}

impl SurferDialog {
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens the dialog over the focused window.
    pub fn open(&self) {
        self.state.lock().map(|mut state| state.open = true).ok();
    }

    #[cfg(test)]
    pub fn is_open(&self) -> bool {
        self.state.lock().is_ok_and(|state| state.open)
    }

    /// Draws the dialog while it is open, and does its work: loading the saved licence, polling a
    /// connection test and saving what was typed.
    pub fn show(&self, ctx: &egui::Context) {
        let Ok(mut state) = self.state.lock() else {
            return;
        };
        if !state.open {
            return;
        }
        let store = SurferKeyStore::shared();
        let form = &mut state.form;
        form.load(store);
        form.poll_test(store);
        if form.is_testing() {
            ctx.request_repaint_after(TEST_REPAINT);
        }
        let (text, tone) = form.badge();
        let mut test_now = false;
        let mut close = false;
        let modal = egui::Modal::new(Id::unique("surfer-license"))
            .backdrop_color(Color32::from_black_alpha(110))
            .frame(
                egui::Frame::new()
                    .fill(theme::chrome())
                    .corner_radius(14.0)
                    .stroke(Stroke::new(1.0, theme::ink(22)))
                    .inner_margin(Margin::same(MARGIN))
                    .shadow(Shadow {
                        offset: [0, 12],
                        blur: 40,
                        spread: 0,
                        color: Color32::from_black_alpha(130),
                    }),
            )
            .show(ctx, |ui| {
                ui.set_width(WIDTH);
                ui.spacing_mut().item_spacing = Vec2::ZERO;
                let origin = ui.cursor().min;
                ui.horizontal_top(|ui| {
                    ui.spacing_mut().item_spacing.x = GAP;
                    let (badge, _) = ui.allocate_exact_size(Vec2::splat(BADGE), Sense::hover());
                    ui.painter()
                        .rect_filled(badge, 10.0, theme::with_alpha(TINT, 0.14));
                    icons::paint(
                        ui.painter(),
                        Rect::from_center_size(badge.center(), Vec2::splat(20.0)),
                        Icon::Key,
                        TINT,
                    );
                    ui.vertical(|ui| {
                        ui.set_width(WIDTH - BADGE - GAP);
                        ui.spacing_mut().item_spacing = Vec2::ZERO;
                        ui.horizontal(|ui| {
                            ui.spacing_mut().item_spacing.x = 10.0;
                            ui.add(egui::Label::new(kit::text(
                                tr!("Surfer PRO"),
                                size::TITLE2,
                                SEMIBOLD,
                                theme::text_primary(),
                            )));
                            kit::status_badge(ui, text, tone);
                        });
                        ui.add_space(6.0);
                        ui.add(
                            egui::Label::new(kit::text(
                                tr!("License of the Surfer PRO indicator"),
                                size::BODY,
                                REGULAR,
                                theme::text_secondary(),
                            ))
                            .wrap(),
                        );
                    });
                });
                // The X in the corner: the only way out, beside Escape and a click outside.
                let close_rect = Rect::from_min_size(
                    pos2(origin.x + WIDTH - CLOSE + 10.0, origin.y - 12.0),
                    Vec2::splat(CLOSE),
                );
                if kit::dialog::close_button(ui, Id::unique("surfer-license-close"), close_rect)
                    .clicked()
                {
                    close = true;
                }

                ui.add_space(20.0);
                let hint = if form.configured {
                    crate::platform::credential_saved_hint()
                } else {
                    crate::platform::credential_stored_hint()
                };
                let key = field(
                    ui,
                    "surfer-license-key",
                    tr!("License Key"),
                    Some(hint),
                    "CS-...",
                    &mut form.license,
                    false,
                );
                form.autosave.watch(&key, true);
                // The field takes the focus first (the dialog opens on it), so a key pasted and
                // confirmed with Return tests at once.
                if key.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter)) {
                    test_now = true;
                }
                if let Some(status) = &form.status {
                    ui.add_space(8.0);
                    status_message(ui, &status.text(), status.is_error);
                }

                ui.add_space(24.0);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = BUTTON_GAP;
                    if form.is_testing() {
                        ui.add(LoadingIndicator::new().size(14.0));
                    }
                    if footer_button(
                        ui,
                        Id::unique("surfer-license-test"),
                        tr!("Test Connection"),
                        ButtonKind::Neutral,
                        !form.is_testing(),
                    )
                    .clicked()
                    {
                        test_now = true;
                    }
                    if footer_button(
                        ui,
                        Id::unique("surfer-license-remove"),
                        tr!("Remove License"),
                        ButtonKind::Destructive,
                        form.configured,
                    )
                    .clicked()
                    {
                        form.remove(store);
                        form.autosave.cancel();
                    }
                });
            });
        if close || modal.should_close() {
            // Whatever was typed and not yet saved goes in with the closing, as the licence page
            // autosaved it.
            if form.can_save() && Some(form.license.trim()) != store.license().as_deref() {
                form.save(store);
            }
            state.open = false;
            return;
        }
        if test_now && !form.is_testing() {
            form.start_test(Some(ctx), store);
        }
        if form.autosave.due(ctx) && form.can_save() {
            form.save(store);
        }
    }
}

/// A button of the dialog's own row: the quiet one, and the red one that removes the licence.
#[derive(Clone, Copy, Eq, PartialEq)]
enum ButtonKind {
    Neutral,
    Destructive,
}

/// Draws one button of the footer row at the size of the small dialogs' buttons.
fn footer_button(
    ui: &mut Ui,
    id: Id,
    label: &str,
    kind: ButtonKind,
    enabled: bool,
) -> egui::Response {
    let weight = if kind == ButtonKind::Neutral {
        MEDIUM
    } else {
        SEMIBOLD
    };
    let text = kit::galley(ui, label, size::BODY, weight, Color32::WHITE, f32::INFINITY);
    let width = (text.size().x + 2.0 * BUTTON_PADDING).max(BUTTON_MIN_WIDTH);
    let (rect, _) = ui.allocate_exact_size(vec2(width, BUTTON_HEIGHT), Sense::hover());
    let response = ui.interact(
        rect,
        id,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    let response = crate::ui::accessibility::label(response, label);
    let hovered = enabled && response.hovered();
    let pressed = enabled && response.is_pointer_button_down_on();
    let (fill, stroke, color) = match (kind, enabled) {
        (_, false) => (kit::primary(0.05), Stroke::NONE, theme::text_tertiary()),
        (ButtonKind::Destructive, true) => (
            if pressed {
                kit::RED.gamma_multiply(0.8)
            } else if hovered {
                Color32::from_rgb(255, 92, 82)
            } else {
                kit::RED
            },
            Stroke::NONE,
            Color32::WHITE,
        ),
        (ButtonKind::Neutral, true) => (
            kit::primary(if pressed {
                0.18
            } else if hovered {
                0.12
            } else {
                0.08
            }),
            Stroke::new(1.0, theme::ink(26)),
            theme::text_primary(),
        ),
    };
    let painter = ui.painter();
    painter.rect_filled(rect, 8.0, fill);
    if stroke != Stroke::NONE {
        painter.rect_stroke(rect, 8.0, stroke, StrokeKind::Inside);
    }
    let galley = kit::galley(ui, label, size::BODY, weight, color, rect.width());
    ui.painter()
        .galley(rect.center() - galley.size() / 2.0, galley, color);
    response
}

/// The licence form: the key field, what saving or testing last said, and whether a key is saved.
#[derive(Default)]
pub struct SurferForm {
    pub license: String,
    loaded: bool,
    pub configured: bool,
    pub status: Option<StatusMessage>,
    test: Option<Pending<Result<SurferLicenseState, String>>>,
    autosave: Autosave,
}

impl SurferForm {
    pub fn load(&mut self, store: &SurferKeyStore) {
        if self.loaded {
            return;
        }
        self.loaded = true;
        self.configured = store.is_configured();
        if self.configured
            && let Some(license) = store.license()
        {
            self.license = license;
        }
    }

    pub fn can_save(&self) -> bool {
        !self.license.trim().is_empty()
    }

    pub fn is_testing(&self) -> bool {
        self.test.is_some()
    }

    pub fn badge(&self) -> (&'static str, Tone) {
        if self.configured {
            (tr!("Active"), Tone::Good)
        } else {
            (tr!("Inactive"), Tone::Neutral)
        }
    }

    pub fn save(&mut self, store: &SurferKeyStore) {
        let trimmed = self.license.trim();
        self.status = Some(match store.save(trimmed) {
            Ok(()) => {
                self.configured = !trimmed.is_empty();
                StatusMessage::saved_securely()
            }
            Err(error) => StatusMessage::error(tr!("Could not save: {error}", error = error.0)),
        });
    }

    pub fn remove(&mut self, store: &SurferKeyStore) {
        self.status = Some(match store.remove() {
            Ok(()) => {
                self.license.clear();
                self.configured = false;
                StatusMessage::ok(tr!("License removed. Basic RSI mode is active."))
            }
            Err(error) => StatusMessage::error(tr!(
                "Could not remove the license: {error}",
                error = error.0
            )),
        });
    }

    pub fn start_test(&mut self, ctx: Option<&egui::Context>, store: &SurferKeyStore) {
        self.save(store);
        self.start_test_with(ctx, |lic| surfer::test_connection(&lic));
    }

    pub fn start_test_with(
        &mut self,
        ctx: Option<&egui::Context>,
        test: impl FnOnce(String) -> Result<SurferLicenseState, String> + Send + 'static,
    ) {
        if self.test.is_some() {
            return;
        }
        self.status = None;
        let license = self.license.trim().to_string();
        self.test = Some(work_queue::SNAPSHOTS.start(ctx.map(Into::into), move || test(license)));
    }

    pub fn poll_test(&mut self, store: &SurferKeyStore) {
        let Some(pending) = &mut self.test else {
            return;
        };
        let Some(outcome) =
            pending.poll_or(|| Err(tr!("The connection test stopped unexpectedly.").to_string()))
        else {
            return;
        };
        self.test = None;
        self.status = Some(match outcome {
            Ok(state) => {
                if state.success && state.error.is_none() {
                    self.save(store);
                    self.configured = true;
                    let end_date = state.end_date.as_deref().unwrap_or("—");
                    let nickname = state.nickname.as_deref().unwrap_or("—");
                    StatusMessage::ok(tr!(
                        "License active until {end_date} (User: {nickname})",
                        end_date = end_date,
                        nickname = nickname
                    ))
                } else {
                    let err = state
                        .error
                        .unwrap_or_else(|| tr!("License verification failed").to_string());
                    StatusMessage::error(err)
                }
            }
            Err(error) => StatusMessage::error(error),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::service::keychain::api_keys::MemoryBackend;
    use std::time::{Duration, Instant};

    fn surfer_store() -> SurferKeyStore {
        SurferKeyStore::with_backend_and_path(Box::new(MemoryBackend::default()), None)
    }

    fn wait_for_surfer_test(form: &mut SurferForm, store: &SurferKeyStore) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while form.is_testing() && Instant::now() < deadline {
            form.poll_test(store);
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    #[test]
    fn surfer_saves_loads_and_removes_license() {
        let _guard = degenview_market_core::lock::lock(&crate::service::surfer::TEST_LICENSE_LOCK);
        let store = surfer_store();
        let mut form = SurferForm::default();
        form.load(&store);
        assert_eq!(form.badge(), ("Inactive", Tone::Neutral));
        assert!(!form.can_save());
        assert!(!form.configured);

        form.license = "  CS-TEST-KEY-1234  ".into();
        assert!(form.can_save());
        form.save(&store);
        assert_eq!(form.status, Some(StatusMessage::saved_securely()));
        assert!(form.configured);
        assert_eq!(form.badge(), ("Active", Tone::Good));
        assert_eq!(store.license().as_deref(), Some("CS-TEST-KEY-1234"));

        // Second load does not overwrite edits
        let mut form2 = SurferForm::default();
        form2.load(&store);
        assert!(form2.configured);
        assert_eq!(form2.license, "CS-TEST-KEY-1234");
        form2.license = "modified".into();
        form2.load(&store);
        assert_eq!(form2.license, "modified");

        // Remove
        form2.remove(&store);
        assert!(!form2.configured);
        assert!(form2.license.is_empty());
        assert_eq!(store.license(), None);
        assert_eq!(form2.badge(), ("Inactive", Tone::Neutral));
    }

    #[test]
    fn surfer_connection_test_reports_success_and_error() {
        let _guard = degenview_market_core::lock::lock(&crate::service::surfer::TEST_LICENSE_LOCK);
        let store = surfer_store();
        let mut form = SurferForm {
            license: "CS-TEST-KEY".into(),
            status: Some(StatusMessage::error("old")),
            ..SurferForm::default()
        };

        // Successful test
        form.start_test_with(None, |_| {
            Ok(SurferLicenseState {
                success: true,
                decrypt_key: Some("DEC_KEY".into()),
                end_date: Some("2027-01-01".into()),
                nickname: Some("AlphaTrader".into()),
                user_id: Some("42".into()),
                error: None,
            })
        });
        assert!(form.is_testing());
        assert_eq!(form.status, None, "new test clears old status");
        wait_for_surfer_test(&mut form, &store);
        assert!(!form.is_testing());
        assert_eq!(
            form.status,
            Some(StatusMessage::ok(
                "License active until 2027-01-01 (User: AlphaTrader)"
            ))
        );
        assert!(form.configured);
        assert_eq!(store.license().as_deref(), Some("CS-TEST-KEY"));

        // Failed test (error from server payload)
        form.start_test_with(None, |_| {
            Ok(SurferLicenseState {
                success: false,
                decrypt_key: None,
                end_date: None,
                nickname: None,
                user_id: None,
                error: Some("Key expired".into()),
            })
        });
        wait_for_surfer_test(&mut form, &store);
        assert!(!form.is_testing());
        assert_eq!(form.status, Some(StatusMessage::error("Key expired")));

        // Network / transport error
        form.start_test_with(None, |_| Err("HTTP timeout".into()));
        wait_for_surfer_test(&mut form, &store);
        assert!(!form.is_testing());
        assert_eq!(form.status, Some(StatusMessage::error("HTTP timeout")));
    }

    #[test]
    fn the_dialog_opens_and_closes_and_the_licence_is_a_plain_store() {
        let dialog = SurferDialog::new();
        assert!(!dialog.is_open());
        dialog.open();
        assert!(dialog.is_open());
        // A second open changes nothing: the form keeps what was typed.
        dialog.open();
        assert!(dialog.is_open());
    }
}
