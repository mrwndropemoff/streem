//! The **account**'s settings: the **debrid service** key **addons** are called with, and the
//! languages the player prefers.

/// What the person set in Settings. Until sign-in exists there is one set, for the local
/// **account**.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Settings {
    /// The Real-Debrid key, put into **addon** URLs in place of `{real_debrid_key}`. A secret:
    /// never log it or show it outside the Settings field.
    pub real_debrid_key: Option<String>,
    /// An ISO 639-2 code such as `eng`.
    pub audio_lang: Option<String>,
    /// An ISO 639-2 code such as `eng`. `None` means subtitles start off.
    pub subtitle_lang: Option<String>,
}

impl Settings {
    /// The Real-Debrid key, or `None` when it is unset or blank.
    pub fn key(&self) -> Option<&str> {
        self.real_debrid_key
            .as_deref()
            .map(str::trim)
            .filter(|key| !key.is_empty())
    }
}

// By hand, so that no `{:?}` of the state, in a log or a failed test, can print the key.
impl std::fmt::Debug for Settings {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Settings")
            .field("real_debrid_key", &self.key().map(|_| "<hidden>"))
            .field("audio_lang", &self.audio_lang)
            .field("subtitle_lang", &self.subtitle_lang)
            .finish()
    }
}

/// The subtitle **override** that turns subtitles off for a **profile**.
pub const SUBTITLES_OFF: &str = "off";

/// A **profile**'s own values for the settings it may override; `None` means "use the
/// **account**'s". Only these three settings can be overridden.
#[derive(Clone, Default, PartialEq, Eq)]
pub struct Overrides {
    pub real_debrid_key: Option<String>,
    pub audio_lang: Option<String>,
    /// `Some("off")` means: no subtitles for this **profile**.
    pub subtitle_lang: Option<String>,
}

// By hand, like `Settings`: no `{:?}` may print the key.
impl std::fmt::Debug for Overrides {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Overrides")
            .field(
                "real_debrid_key",
                &self.real_debrid_key.as_ref().map(|_| "<hidden>"),
            )
            .field("audio_lang", &self.audio_lang)
            .field("subtitle_lang", &self.subtitle_lang)
            .finish()
    }
}

/// Which setting a [`Command::SetOverride`](crate::Command::SetOverride) changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverrideSetting {
    RealDebridKey,
    AudioLang,
    SubtitleLang,
}

impl OverrideSetting {
    /// The column of the `profiles` table.
    pub(crate) fn column(self) -> &'static str {
        match self {
            Self::RealDebridKey => "real_debrid_key",
            Self::AudioLang => "audio_lang",
            Self::SubtitleLang => "subtitle_lang",
        }
    }
}

impl Overrides {
    pub(crate) fn set(&mut self, setting: OverrideSetting, value: Option<String>) {
        match setting {
            OverrideSetting::RealDebridKey => self.real_debrid_key = value,
            OverrideSetting::AudioLang => self.audio_lang = value,
            OverrideSetting::SubtitleLang => self.subtitle_lang = value,
        }
    }
}

/// The settings in force: for each one the **profile**'s **override**, else the **account**'s
/// value. A subtitle **override** of `"off"` gives no subtitles. With no active **profile**
/// (`overrides` is `None`), the **account**'s values.
pub fn resolve_settings(account: &Settings, overrides: Option<&Overrides>) -> Settings {
    let Some(own) = overrides else {
        return account.clone();
    };
    Settings {
        real_debrid_key: own
            .real_debrid_key
            .clone()
            .or(account.real_debrid_key.clone()),
        audio_lang: own.audio_lang.clone().or(account.audio_lang.clone()),
        subtitle_lang: match own.subtitle_lang.as_deref() {
            Some(SUBTITLES_OFF) => None,
            Some(own) => Some(own.to_string()),
            None => account.subtitle_lang.clone(),
        },
    }
}

/// What was typed, without surrounding whitespace; blank becomes `None`.
pub(crate) fn non_blank(value: Option<String>) -> Option<String> {
    value
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn debug_output_hides_the_key() {
        let settings = Settings {
            real_debrid_key: Some("SECRET".into()),
            audio_lang: Some("eng".into()),
            subtitle_lang: None,
        };
        let printed = format!("{settings:?}");
        assert!(!printed.contains("SECRET"), "{printed}");
        assert!(printed.contains("<hidden>"), "{printed}");
        assert!(printed.contains("eng"), "{printed}");
    }

    fn lang(code: &str) -> Option<String> {
        Some(code.into())
    }

    #[test]
    fn each_setting_takes_the_override_else_the_account_value() {
        // Different values per setting, so a mix-up between settings fails.
        let account = Settings {
            real_debrid_key: lang("AK"),
            audio_lang: lang("Aa"),
            subtitle_lang: lang("As"),
        };
        let own = Overrides {
            real_debrid_key: lang("PK"),
            audio_lang: lang("Pa"),
            subtitle_lang: lang("Ps"),
        };
        let none = Overrides::default();
        let only_audio = Overrides {
            audio_lang: lang("Pa"),
            ..Overrides::default()
        };
        let unset = Settings::default();
        let get = |s: &Settings| {
            (
                s.real_debrid_key.clone(),
                s.audio_lang.clone(),
                s.subtitle_lang.clone(),
            )
        };
        // Account value only.
        assert_eq!(resolve_settings(&account, Some(&none)), account);
        // Override only.
        assert_eq!(
            get(&resolve_settings(&unset, Some(&own))),
            (lang("PK"), lang("Pa"), lang("Ps"))
        );
        // Both: the override wins.
        assert_eq!(
            get(&resolve_settings(&account, Some(&own))),
            (lang("PK"), lang("Pa"), lang("Ps"))
        );
        // One override leaves the other settings with the account.
        assert_eq!(
            get(&resolve_settings(&account, Some(&only_audio))),
            (lang("AK"), lang("Pa"), lang("As"))
        );
        // Neither.
        assert_eq!(resolve_settings(&unset, Some(&none)), unset);
    }

    #[test]
    fn a_subtitle_override_of_off_turns_subtitles_off() {
        let account = Settings {
            subtitle_lang: lang("eng"),
            ..Settings::default()
        };
        let off = Overrides {
            subtitle_lang: lang("off"),
            ..Overrides::default()
        };
        assert_eq!(resolve_settings(&account, Some(&off)).subtitle_lang, None);
    }

    #[test]
    fn with_no_active_profile_the_account_values_apply() {
        let account = Settings {
            real_debrid_key: lang("KEY"),
            audio_lang: lang("eng"),
            subtitle_lang: lang("fre"),
        };
        assert_eq!(resolve_settings(&account, None), account);
    }

    #[test]
    fn debug_output_of_overrides_hides_the_key() {
        let overrides = Overrides {
            real_debrid_key: lang("SECRET"),
            ..Overrides::default()
        };
        assert!(!format!("{overrides:?}").contains("SECRET"));
    }

    #[test]
    fn a_blank_key_counts_as_no_key() {
        let settings = Settings {
            real_debrid_key: Some("  ".into()),
            ..Settings::default()
        };
        assert_eq!(settings.key(), None);
        assert_eq!(non_blank(Some("  abc ".into())), Some("abc".into()));
        assert_eq!(non_blank(Some(" ".into())), None);
    }
}
