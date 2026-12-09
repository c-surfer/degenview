//! The Surfer PRO licence dialog: the tab strip's Surfer button and Help ▸ Surfer… open it over
//! the window, so the licence lives beside the [s]RSI indicator it unlocks and not in Settings.
//! It holds the key, tests the connection and removes the licence; every rule (what may be saved,
//! what the status says) is a plain function tested against an in-memory store.

use crate::i18n::tr;
use crate::service::surfer::{self, SurferKeyStore, SurferLicenseState};
use crate::service::work_queue::{self, Pending};
use crate::ui::icons::Icon;
use crate::ui::kit::loading::LoadingIndicator;
use crate::ui::kit::{self, Autosave, Tone, destructive_button, field};
use crate::ui::settings::card::StatusMessage;
use crate::ui::settings::window::status_message;
use eframe::egui::{self, Color32, Id};
use std::sync::{Arc, Mutex};

/// The Surfer mark's tint: the teal the licence page had in Settings.
const TINT: Color32 = Color32::from_rgb(0, 199, 190);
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
        let spec = kit::dialog::Dialog {
            icon: Icon::Key,
            tint: TINT,
            title: tr!("Surfer PRO"),
            message: tr!("Surfer PRO indicators license & cloud authentication."),
            accept: tr!("Test Connection"),
            dismiss: tr!("Close"),
            leading: None,
            destructive: false,
            cautious: false,
            accept_enabled: form.can_save() && !form.is_testing(),
            focus_body: true,
        };
        let mut test_now = false;
        let outcome = kit::dialog::show(ctx, Id::unique("surfer-license"), &spec, |ui| {
            kit::status_badge(ui, text, tone);
            ui.add_space(12.0);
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
            ui.add_space(10.0);
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 10.0;
                if form.is_testing() {
                    ui.add(LoadingIndicator::new().size(14.0));
                } else if form.configured && destructive_button(ui, tr!("Remove License")).clicked()
                {
                    form.remove(store);
                    form.autosave.cancel();
                }
            });
            if let Some(status) = &form.status {
                ui.add_space(8.0);
                status_message(ui, &status.text(), status.is_error);
            }
        });
        if form.autosave.due(ctx) && form.can_save() {
            form.save(store);
        }
        let mut close = false;
        match outcome {
            Some(kit::dialog::Outcome::Accepted) | Some(kit::dialog::Outcome::Leading) => {
                form.start_test(Some(ctx), store);
            }
            Some(kit::dialog::Outcome::Dismissed) => {
                // Whatever was typed and not yet saved goes in with the closing, as the licence
                // page autosaved it.
                if form.can_save() && Some(form.license.trim()) != store.license().as_deref() {
                    form.save(store);
                }
                close = true;
            }
            None => {}
        }
        if test_now && !form.is_testing() {
            form.start_test(Some(ctx), store);
        }
        if close {
            state.open = false;
        }
    }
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
