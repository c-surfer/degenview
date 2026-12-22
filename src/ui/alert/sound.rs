//! The sound controls shared by the price alert and the script alert editors: the folded sound
//! card of the price alert and the sound, Play and repeat options themselves.

use crate::i18n::tr;
use crate::model::alert::{AlertSound, AlertSoundChoice, AlertSoundRepeat};
use crate::service::sound::{Sounder, SystemSounder};
use crate::ui::icons::Icon;
use crate::ui::kit::{self, size};
use crate::ui::theme;
use eframe::egui::{Id, Ui};

/// The price alert's folded sound card: a switch, what is chosen, and the options under it while
/// it is on and open.
pub fn card(
    ui: &mut Ui,
    id: Id,
    enabled: &mut bool,
    choice: &mut AlertSoundChoice,
    open: &mut bool,
) {
    let detail = if *enabled {
        tr!(
            "{sound} · {repeat}",
            sound = choice.sound.label(),
            repeat = choice.repeat.label()
        )
    } else {
        tr!("Play a sound when this alert triggers.").to_string()
    };
    kit::folding_toggle_card(
        ui,
        id,
        Icon::Waveform,
        tr!("Sound alert"),
        &detail,
        enabled,
        open,
        |ui| options(ui, id, choice, &SystemSounder),
    );
}

/// The sound picker, its Play button and the repeat choice. `id` scopes the two segmented
/// controls so two editors or two cards on one screen never share a selection.
pub fn options(ui: &mut Ui, id: Id, choice: &mut AlertSoundChoice, sounder: &dyn Sounder) {
    option_label(ui, tr!("Sound"));
    let width = ui.available_width();
    ui.horizontal(|ui| {
        ui.spacing_mut().item_spacing.x = 8.0;
        // The choices take what the button leaves, so both rows span the card.
        let play = kit::sheet_button_width(ui, tr!("Play"), false);
        let sounds: Vec<(AlertSound, &str)> = AlertSound::ALL
            .iter()
            .map(|sound| (*sound, sound.label()))
            .collect();
        kit::segmented_filling(
            ui,
            id.with("sound-pick"),
            &sounds,
            &mut choice.sound,
            (width - play - 8.0).max(0.0),
        );
        // Hearing it needs no alert to fire; the master switch is for alerts, not for this.
        if kit::sheet_button_beside_segments(ui, tr!("Play")).clicked() {
            sounder.play_alert(*choice);
        }
    });
    ui.add_space(14.0);
    option_label(ui, tr!("Repeat"));
    let repeats: Vec<(AlertSoundRepeat, String)> = AlertSoundRepeat::ALL
        .iter()
        .map(|repeat| (*repeat, repeat.label()))
        .collect();
    let repeats: Vec<(AlertSoundRepeat, &str)> = repeats
        .iter()
        .map(|(repeat, label)| (*repeat, label.as_str()))
        .collect();
    kit::segmented_filling(
        ui,
        id.with("sound-repeat"),
        &repeats,
        &mut choice.repeat,
        ui.available_width(),
    );
}

/// The name of an option, above its control.
fn option_label(ui: &mut Ui, label: &str) {
    ui.label(kit::text(
        label,
        size::SUBHEADLINE,
        kit::REGULAR,
        theme::text_secondary(),
    ));
    ui.add_space(4.0);
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::alert::{AlertSound, AlertSoundChoice, AlertSoundRepeat};
    use crate::service::sound::Sound;
    use crate::ui::render_tests::Clicker;
    use eframe::egui;
    use std::sync::Mutex;

    #[derive(Default)]
    struct Recording(Mutex<Vec<AlertSoundChoice>>);

    impl Recording {
        fn played(&self) -> Vec<AlertSoundChoice> {
            self.0.lock().unwrap().clone()
        }
    }

    impl Sounder for Recording {
        fn play(&self, _: Sound) {}

        fn play_alert(&self, choice: AlertSoundChoice) {
            self.0.lock().unwrap().push(choice);
        }
    }

    /// Picking a sound and a repeat changes the choice, and Play asks the sound service for exactly
    /// that choice, repeats included.
    #[test]
    fn play_asks_the_sound_service_for_the_chosen_sound_and_repeat() {
        let sounder = Recording::default();
        let mut choice = AlertSoundChoice::default();
        let mut screen = Clicker::new(egui::vec2(480.0, 280.0));
        let frame = |screen: &mut Clicker, choice: &mut AlertSoundChoice, sounder: &Recording| {
            screen.frame(Vec::new(), &mut |ui| {
                ui.set_width(480.0);
                options(ui, Id::unique("sound-test"), choice, sounder);
            });
            screen.words()
        };
        let words = frame(&mut screen, &mut choice, &sounder);
        for word in ["Sound", "Play", "Repeat", "Chime", "Bell", "Tick", "1 time"] {
            assert!(
                words.contains(&word.to_owned()),
                "missing {word}: {words:?}"
            );
        }

        screen.click_text("Bell", &mut |ui| {
            ui.set_width(480.0);
            options(ui, Id::unique("sound-test"), &mut choice, &sounder)
        });
        screen.click_text("2 times", &mut |ui| {
            ui.set_width(480.0);
            options(ui, Id::unique("sound-test"), &mut choice, &sounder)
        });
        assert_eq!(
            choice,
            AlertSoundChoice {
                sound: AlertSound::Bell,
                repeat: AlertSoundRepeat::Twice,
            }
        );
        screen.click_text("Play", &mut |ui| {
            ui.set_width(480.0);
            options(ui, Id::unique("sound-test"), &mut choice, &sounder)
        });
        assert_eq!(sounder.played(), vec![choice]);
    }
}
