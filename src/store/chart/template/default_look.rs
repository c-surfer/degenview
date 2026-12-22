//! Which chart template new charts start from. It is one `setting` holding the template's id (a
//! preset's or a saved one's), so renaming or updating the template changes what new charts get.
//! No setting means the factory choice, the Default Dark preset (with the pre-rc57 `#141A1C`
//! background while the old dark app theme is selected); [`NO_TEMPLATE`] stored there is the
//! user's choice of the app's own look.

use crate::model::ChartAppearance;
use crate::model::chart::template::{DEFAULT_PRESET, TemplateId, built_in};
use crate::store::Store;

/// Where the choice is kept (`sync::record::policy` lists it as a portable setting).
pub const KEY: &str = "chart.defaultTemplate";

/// Where the latest user-chosen chart appearance is kept so new charts and tabs inherit it.
pub const GLOBAL_APPEARANCE_KEY: &str = "chart.globalAppearance";
/// Stored for "the app's own look": no template has this id (presets start at 1, saved templates
/// at 1000), and having the setting at all tells it apart from never having chosen.
const NO_TEMPLATE: TemplateId = 0;

/// The template new charts start from, as far as it can be resolved.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct DefaultTemplate {
    /// The template the user chose. It stays set when the template cannot be found, which is
    /// what a Mac sees while the template is still on its way from iCloud.
    pub id: Option<TemplateId>,
    /// Its look; `None` with no choice or when the choice no longer exists.
    pub look: Option<ChartAppearance>,
}

/// The factory Default Dark look (the user has chosen no template): rc.57's Default Dark, except
/// that while the old dark app theme is selected new charts keep the pre-rc57 `#141A1C` background.
fn factory_default_look() -> ChartAppearance {
    let mut look = built_in(DEFAULT_PRESET)
        .expect("Default Dark is a built-in preset")
        .appearance();
    if crate::model::chart::template::old_dark_theme() {
        look.canvas.background.solid = Some([20, 26, 28, 255]);
    }
    look
}

impl Store {
    /// The default template, resolved: the user's choice, Default Dark while they have made none,
    /// or nothing when the global chart appearance is set or they chose the app's own look. A
    /// table this version cannot read counts as having none rather than failing a chart.
    pub fn default_chart_template(&self) -> DefaultTemplate {
        if self.global_chart_appearance().is_some() {
            return DefaultTemplate::default();
        }
        let id = match self.setting::<TemplateId>(KEY) {
            Some(NO_TEMPLATE) => return DefaultTemplate::default(),
            Some(id) => id,
            None => {
                return DefaultTemplate {
                    id: Some(DEFAULT_PRESET),
                    look: Some(factory_default_look()),
                };
            }
        };
        let look = match built_in(id) {
            Some(preset) => Some(preset.appearance()),
            None => self
                .chart_templates_strict()
                .ok()
                .and_then(|saved| saved.into_iter().find(|template| template.id == id))
                .map(|template| template.appearance),
        };
        DefaultTemplate { id: Some(id), look }
    }

    /// Makes `id` the template new charts start from, or with `None` the app's own look. Clears
    /// any global appearance override so the explicit template choice wins.
    pub fn set_default_chart_template(&self, id: Option<TemplateId>) -> rusqlite::Result<()> {
        self.clear_global_chart_appearance()?;
        self.set_setting(KEY, &id.unwrap_or(NO_TEMPLATE))
    }

    /// Forgets the choice, so new charts start from Default Dark again.
    pub fn reset_default_chart_template(&self) -> rusqlite::Result<()> {
        self.clear_global_chart_appearance()?;
        self.remove_setting(KEY)
    }

    /// The global chart appearance saved from chart settings, if any.
    pub fn global_chart_appearance(&self) -> Option<ChartAppearance> {
        self.setting::<ChartAppearance>(GLOBAL_APPEARANCE_KEY)
    }

    /// Saves `appearance` as the global chart appearance for new charts and tabs.
    /// Clears any starred default template so Manage Templates does not show a stale star.
    pub fn set_global_chart_appearance(
        &self,
        appearance: &ChartAppearance,
    ) -> rusqlite::Result<()> {
        self.remove_setting(KEY)?;
        self.set_setting(GLOBAL_APPEARANCE_KEY, appearance)
    }

    /// Clears the global chart appearance override.
    pub fn clear_global_chart_appearance(&self) -> rusqlite::Result<()> {
        self.remove_setting(GLOBAL_APPEARANCE_KEY)
    }

    /// The look new charts start from: the global appearance if set, otherwise the default
    /// template's look.
    pub fn default_chart_appearance(&self) -> Option<ChartAppearance> {
        self.global_chart_appearance()
            .or_else(|| self.default_chart_template().look)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::chart::canvas::BackgroundMode;
    use crate::model::chart::template::{BUILT_INS, ChartAppearanceTemplate};

    fn saved(id: TemplateId) -> ChartAppearanceTemplate {
        let mut appearance = ChartAppearance::default();
        appearance.canvas.background.mode = BackgroundMode::Gradient;
        ChartAppearanceTemplate {
            id,
            name: "Mine".into(),
            description: None,
            appearance,
            created_at: 1,
            updated_at: 1,
        }
    }

    #[test]
    fn with_no_choice_a_new_chart_gets_default_dark() {
        let store = Store::open_in_memory().expect("open");
        let chosen = store.default_chart_template();
        assert_eq!(chosen.id, Some(DEFAULT_PRESET));
        assert_eq!(
            chosen.look,
            Some(built_in(DEFAULT_PRESET).expect("a preset").appearance())
        );
    }

    #[test]
    fn a_saved_template_is_resolved_to_its_look_and_follows_updates() {
        let store = Store::open_in_memory().expect("open");
        let template = saved(2_000);
        store
            .replace_chart_templates(std::slice::from_ref(&template))
            .expect("saved");
        store.set_default_chart_template(Some(2_000)).expect("set");
        let chosen = store.default_chart_template();
        assert_eq!(chosen.id, Some(2_000));
        assert_eq!(chosen.look, Some(template.appearance));

        let mut updated = template;
        updated.appearance.canvas.margins.right = 33;
        store
            .replace_chart_templates(std::slice::from_ref(&updated))
            .expect("updated");
        assert_eq!(
            store.default_chart_template().look,
            Some(updated.appearance)
        );
    }

    #[test]
    fn a_preset_can_be_the_default() {
        let store = Store::open_in_memory().expect("open");
        let preset = &BUILT_INS[1];
        store
            .set_default_chart_template(Some(preset.id))
            .expect("set");
        assert_eq!(
            store.default_chart_template().look,
            Some(preset.appearance())
        );
    }

    #[test]
    fn a_template_that_is_gone_leaves_the_choice_but_no_look() {
        let store = Store::open_in_memory().expect("open");
        store.set_default_chart_template(Some(9_999)).expect("set");
        assert_eq!(
            store.default_chart_template(),
            DefaultTemplate {
                id: Some(9_999),
                look: None
            }
        );
    }

    #[test]
    fn choosing_the_app_look_sticks_and_forgetting_the_choice_brings_default_dark_back() {
        let store = Store::open_in_memory().expect("open");
        store.set_default_chart_template(None).expect("cleared");
        assert_eq!(store.default_chart_template(), DefaultTemplate::default());
        store.reset_default_chart_template().expect("forgotten");
        assert_eq!(store.default_chart_template().id, Some(DEFAULT_PRESET));
    }

    #[test]
    fn global_appearance_overrides_default_template_and_clears_on_template_pick() {
        let store = Store::open_in_memory().expect("open");
        assert_eq!(store.global_chart_appearance(), None);
        assert_eq!(
            store.default_chart_appearance(),
            Some(built_in(DEFAULT_PRESET).expect("a preset").appearance()),
            "Default Dark until another look is chosen"
        );

        let preset = &BUILT_INS[1];
        store
            .set_default_chart_template(Some(preset.id))
            .expect("set template");
        assert_eq!(store.default_chart_appearance(), Some(preset.appearance()));

        let mut custom = ChartAppearance {
            bullish: Some([11, 22, 33]),
            ..Default::default()
        };
        custom.canvas.margins.right = 44;
        store
            .set_global_chart_appearance(&custom)
            .expect("set global");
        assert_eq!(store.global_chart_appearance(), Some(custom));
        assert_eq!(store.default_chart_appearance(), Some(custom));
        assert_eq!(
            store.default_chart_template(),
            DefaultTemplate::default(),
            "with a global appearance set, no template is the default"
        );
        assert_eq!(
            store.default_chart_template_cached().id,
            None,
            "Manage Templates shows no star while the global appearance wins"
        );
        assert_eq!(*store.default_chart_appearance_cached(), Some(custom));

        // Explicit template pick clears the global override so the star choice wins.
        let other_preset = &BUILT_INS[0];
        store
            .set_default_chart_template(Some(other_preset.id))
            .expect("pick template");
        assert_eq!(store.global_chart_appearance(), None);
        assert_eq!(
            store.default_chart_appearance(),
            Some(other_preset.appearance())
        );

        // Clearing the global appearance directly also works.
        store
            .set_global_chart_appearance(&custom)
            .expect("set global again");
        store.clear_global_chart_appearance().expect("clear");
        assert_eq!(store.global_chart_appearance(), None);
        assert_eq!(
            store.default_chart_appearance(),
            Some(built_in(DEFAULT_PRESET).expect("a preset").appearance())
        );
        assert_eq!(
            store.default_chart_template_cached().id,
            Some(DEFAULT_PRESET),
            "without a choice Default Dark is offered again"
        );

        // Clearing the default template also clears any global appearance.
        store
            .set_global_chart_appearance(&custom)
            .expect("set global third");
        store.set_default_chart_template(None).expect("clear all");
        assert_eq!(store.global_chart_appearance(), None);
        assert_eq!(store.default_chart_appearance(), None);
    }

    #[test]
    fn the_factory_default_chart_background_follows_the_old_dark_theme() {
        use crate::ui::theme::{self, AppTheme, RestoreDefaultTheme};
        let _restore = RestoreDefaultTheme;
        let ctx = egui::Context::default();
        let store = Store::open_in_memory().expect("open");
        let solid = |appearance: ChartAppearance| appearance.canvas.background.solid;
        for (app_theme, expected) in [
            (AppTheme::Dark, [12, 16, 18, 255]),
            (AppTheme::DarkOld, [20, 26, 28, 255]),
            (AppTheme::Light, [12, 16, 18, 255]),
            (AppTheme::System, [12, 16, 18, 255]),
        ] {
            theme::apply(&ctx, app_theme);
            let template = store.default_chart_template();
            assert_eq!(template.id, Some(DEFAULT_PRESET), "{app_theme:?}");
            assert_eq!(solid(template.look.expect("a look")), Some(expected));
            assert_eq!(
                solid(store.default_chart_appearance().expect("a look")),
                Some(expected)
            );
        }

        // An explicit template choice, including Default Dark itself, is respected.
        theme::apply(&ctx, AppTheme::DarkOld);
        store
            .set_default_chart_template(Some(DEFAULT_PRESET))
            .expect("chosen");
        assert_eq!(
            solid(store.default_chart_template().look.expect("a look")),
            Some([12, 16, 18, 255])
        );
        // Deleting/forgetting it goes back to the old dark factory look.
        store.reset_default_chart_template().expect("forgotten");
        assert_eq!(
            solid(store.default_chart_template().look.expect("a look")),
            Some([20, 26, 28, 255])
        );

        // A saved template or the global appearance wins over the factory look too.
        let template = saved(2_000);
        store
            .replace_chart_templates(std::slice::from_ref(&template))
            .expect("saved");
        store
            .set_default_chart_template(Some(2_000))
            .expect("saved chosen");
        assert_eq!(
            store.default_chart_template().look,
            Some(template.appearance)
        );
        let mut custom = ChartAppearance::default();
        custom.canvas.background.solid = Some([1, 2, 3, 255]);
        store.set_global_chart_appearance(&custom).expect("global");
        assert_eq!(store.default_chart_appearance(), Some(custom));
        assert_eq!(
            store.default_chart_template(),
            DefaultTemplate::default(),
            "no star while the global appearance wins"
        );
        store
            .set_default_chart_template(None)
            .expect("app look chosen");
        assert_eq!(store.default_chart_appearance(), None);
    }
}
