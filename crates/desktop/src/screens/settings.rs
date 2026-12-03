//! Settings: the Real-Debrid key that **addons** are called with and the languages the player
//! prefers, for the **account** and as **overrides** of the active **profile**, and signing out.
//! Everything here is drawing; saving is a `Command`.

use eframe::egui;
use streem_core::{Command, Core, OverrideSetting, SUBTITLES_OFF, Session, State};

/// A language offered in the dropdowns.
struct Language {
    /// The ISO 639-2 code that is saved.
    code: &'static str,
    /// Other codes a file may tag the same language with, comma-separated as mpv takes them.
    other_codes: &'static str,
    name: &'static str,
}

const fn language(code: &'static str, other_codes: &'static str, name: &'static str) -> Language {
    Language {
        code,
        other_codes,
        name,
    }
}

const LANGUAGES: &[Language] = &[
    language("eng", "en", "English"),
    language("fre", "fra,fr", "French"),
    language("ger", "deu,de", "German"),
    language("spa", "es", "Spanish"),
    language("ita", "it", "Italian"),
    language("por", "pt", "Portuguese"),
    language("dut", "nld,nl", "Dutch"),
    language("pol", "pl", "Polish"),
    language("rus", "ru", "Russian"),
    language("tur", "tr", "Turkish"),
    language("ara", "ar", "Arabic"),
    language("hin", "hi", "Hindi"),
    language("jpn", "ja", "Japanese"),
    language("kor", "ko", "Korean"),
    language("chi", "zho,zh", "Chinese"),
];

fn find_language(code: &str) -> Option<&'static Language> {
    LANGUAGES.iter().find(|language| language.code == code)
}

/// What mpv's `alang` and `slang` take for a saved code: the code and the other codes of the
/// same language, so a track tagged `en` matches `eng`.
pub fn mpv_languages(code: &str) -> String {
    match find_language(code) {
        Some(language) => format!("{},{}", language.code, language.other_codes),
        None => code.to_string(),
    }
}

fn language_name(code: Option<&str>) -> &str {
    match code {
        None => "None",
        Some(code) => find_language(code).map_or(code, |language| language.name),
    }
}

#[derive(Default)]
pub struct SettingsScreen {
    key_input: String,
    show_key: bool,
    /// The saved key the field was last filled from. When the saved key changes, the field
    /// shows the new one.
    filled_from: Option<Option<String>>,
    /// The **profile** whose **overrides** the fields below show.
    own_for: Option<String>,
    /// Whether "Use my own" is chosen: key, audio, subtitles. Kept here because choosing it
    /// saves nothing until a value is picked.
    own: [bool; 3],
    /// Which **overrides** the profile had at the last frame.
    had: [bool; 3],
    own_key_input: String,
    /// The **profile**'s key at the last frame.
    seen_key: Option<String>,
    show_own_key: bool,
}

impl SettingsScreen {
    pub fn ui(&mut self, ui: &mut egui::Ui, state: &State, core: &Core) {
        let saved_key = state.account_settings.key().map(str::to_string);
        if self.filled_from.as_ref() != Some(&saved_key) {
            self.key_input = saved_key.clone().unwrap_or_default();
            self.filled_from = Some(saved_key.clone());
        }

        ui.heading("Settings");
        ui.add_space(8.0);
        ui.label(egui::RichText::new("Account").strong());
        ui.weak("These apply to every profile that has no value of its own.");
        ui.add_space(4.0);

        ui.label(egui::RichText::new("Real-Debrid key").strong());
        ui.horizontal(|ui| {
            ui.add(
                egui::TextEdit::singleline(&mut self.key_input)
                    .password(!self.show_key)
                    .hint_text("Paste your Real-Debrid API key")
                    .desired_width(360.0),
            );
            let toggle = if self.show_key { "Hide" } else { "Show" };
            if ui.button(toggle).clicked() {
                self.show_key = !self.show_key;
            }
            let typed = self.key_input.trim();
            let save = egui::Button::new("Save");
            if ui
                .add_enabled(
                    !typed.is_empty() && Some(typed) != saved_key.as_deref(),
                    save,
                )
                .clicked()
            {
                core.send(Command::SetRealDebridKey(Some(typed.to_string())));
            }
            let clear = egui::Button::new("Clear");
            if ui
                .add_enabled(saved_key.is_some() || !typed.is_empty(), clear)
                .clicked()
            {
                self.key_input.clear();
                core.send(Command::SetRealDebridKey(None));
            }
        });
        ui.weak(if saved_key.is_some() {
            "A key is saved."
        } else {
            "No key saved."
        });
        ui.label("Put {real_debrid_key} in an addon's URL where its Real-Debrid key goes.");
        ui.add_space(16.0);

        ui.label(egui::RichText::new("Playback languages").strong());
        let mut audio = state.account_settings.audio_lang.clone();
        let mut subtitle = state.account_settings.subtitle_lang.clone();
        egui::Grid::new("languages")
            .num_columns(2)
            .spacing([12.0, 6.0])
            .show(ui, |ui| {
                ui.label("Audio");
                language_menu(ui, "audio-language", &mut audio);
                ui.end_row();
                ui.label("Subtitles");
                language_menu(ui, "subtitle-language", &mut subtitle);
                ui.end_row();
            });
        ui.weak("With subtitles set to None, they start off.");
        if audio != state.account_settings.audio_lang
            || subtitle != state.account_settings.subtitle_lang
        {
            core.send(Command::SetPlaybackLanguages { audio, subtitle });
        }
        ui.add_space(16.0);

        self.profile_ui(ui, state, core);

        if let Session::SignedIn { email } = &state.session {
            ui.horizontal(|ui| {
                ui.label(format!("Signed in as {email}"));
                if ui.button("Sign out").clicked() {
                    core.send(Command::SignOut);
                }
            });
        }
    }
}

impl SettingsScreen {
    /// "This profile": for each setting, the account's value or the **profile**'s own.
    fn profile_ui(&mut self, ui: &mut egui::Ui, state: &State, core: &Core) {
        let Some(profile) = state
            .profiles
            .iter()
            .find(|profile| Some(&profile.id) == state.active_profile.as_ref())
        else {
            return;
        };
        let id = &profile.id;
        let overrides = &profile.overrides;
        let account = &state.account_settings;
        let has = [
            overrides.real_debrid_key.is_some(),
            overrides.audio_lang.is_some(),
            overrides.subtitle_lang.is_some(),
        ];
        if self.own_for.as_ref() != Some(id) {
            self.own_for = Some(id.clone());
            self.own = has;
            self.had = has;
            self.show_own_key = false;
            self.seen_key = None;
        }
        // An **override** that appears (it came by sync) switches the choice to "my own".
        // One that goes (by sync) switches it back; the dropdowns never save "nothing", so it
        // cannot be the person's own pick.
        for ((own, has), had) in self.own.iter_mut().zip(has).zip(self.had) {
            if has != had {
                *own = has;
            }
        }
        self.had = has;
        // A key that changed by sync fills the field.
        if overrides.real_debrid_key != self.seen_key {
            self.own_key_input = overrides.real_debrid_key.clone().unwrap_or_default();
            self.seen_key = overrides.real_debrid_key.clone();
        }
        let set = |setting, value: Option<String>| {
            core.send(Command::SetOverride {
                profile_id: id.clone(),
                setting,
                value,
            });
        };

        ui.separator();
        ui.label(egui::RichText::new(format!("This profile ({})", profile.name)).strong());
        ui.add_space(4.0);

        let account_key = if account.key().is_some() {
            "key saved"
        } else {
            "none"
        };
        ui.label("Real-Debrid key");
        if mode_choice(ui, &mut self.own[0], account_key) && overrides.real_debrid_key.is_some() {
            self.own_key_input.clear();
            set(OverrideSetting::RealDebridKey, None);
        }
        if self.own[0] {
            ui.horizontal(|ui| {
                ui.add(
                    egui::TextEdit::singleline(&mut self.own_key_input)
                        .password(!self.show_own_key)
                        .hint_text("Paste a Real-Debrid API key")
                        .desired_width(360.0),
                );
                if ui
                    .button(if self.show_own_key { "Hide" } else { "Show" })
                    .clicked()
                {
                    self.show_own_key = !self.show_own_key;
                }
                let typed = self.own_key_input.trim();
                let changed = Some(typed) != overrides.real_debrid_key.as_deref();
                if ui
                    .add_enabled(!typed.is_empty() && changed, egui::Button::new("Save"))
                    .clicked()
                {
                    set(OverrideSetting::RealDebridKey, Some(typed.to_string()));
                }
            });
        }
        ui.add_space(8.0);

        ui.label("Audio language");
        let account_audio = language_name(account.audio_lang.as_deref());
        if mode_choice(ui, &mut self.own[1], account_audio) && overrides.audio_lang.is_some() {
            set(OverrideSetting::AudioLang, None);
        }
        if self.own[1] {
            own_language_menu(ui, "own-audio", &overrides.audio_lang, false, |value| {
                set(OverrideSetting::AudioLang, value);
            });
        }
        ui.add_space(8.0);

        ui.label("Subtitle language");
        let account_subtitles = language_name(account.subtitle_lang.as_deref());
        if mode_choice(ui, &mut self.own[2], account_subtitles) && overrides.subtitle_lang.is_some()
        {
            set(OverrideSetting::SubtitleLang, None);
        }
        if self.own[2] {
            own_language_menu(
                ui,
                "own-subtitles",
                &overrides.subtitle_lang,
                true,
                |value| {
                    set(OverrideSetting::SubtitleLang, value);
                },
            );
        }
        ui.add_space(16.0);
    }
}

/// "Use the account's (…)" or "Use my own". True when the first was just clicked.
fn mode_choice(ui: &mut egui::Ui, own: &mut bool, account_value: &str) -> bool {
    let account = ui
        .radio_value(own, false, format!("Use the account's ({account_value})"))
        .clicked();
    ui.radio_value(own, true, "Use my own");
    account
}

/// A dropdown for a **profile**'s own language; `allow_off` adds "Off" (saved as `"off"`).
/// Calls `save` with the new value when one is picked.
fn own_language_menu(
    ui: &mut egui::Ui,
    id_salt: &str,
    current: &Option<String>,
    allow_off: bool,
    save: impl FnOnce(Option<String>),
) {
    let mut picked = current.clone();
    let shown = match current.as_deref() {
        None => "Choose a language",
        Some(SUBTITLES_OFF) if allow_off => "Off",
        code => language_name(code),
    };
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(shown)
        .width(180.0)
        .show_ui(ui, |ui| {
            if allow_off {
                ui.selectable_value(&mut picked, Some(SUBTITLES_OFF.to_string()), "Off");
            }
            for language in LANGUAGES {
                ui.selectable_value(&mut picked, Some(language.code.to_string()), language.name);
            }
        });
    if picked != *current {
        save(picked);
    }
}

/// A dropdown of `LANGUAGES` with "None" first.
fn language_menu(ui: &mut egui::Ui, id_salt: &str, selected: &mut Option<String>) {
    egui::ComboBox::from_id_salt(id_salt)
        .selected_text(language_name(selected.as_deref()))
        .width(180.0)
        .show_ui(ui, |ui| {
            ui.selectable_value(selected, None, "None");
            for language in LANGUAGES {
                ui.selectable_value(selected, Some(language.code.to_string()), language.name);
            }
        });
}
