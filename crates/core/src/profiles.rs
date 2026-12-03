//! **Profiles**: the rules for their names, and plain functions over [`State`]. Saving is done by
//! local storage and syncing by the sync engine; this decides what to save and keeps `State` in
//! step with what was saved.

use crate::{Overrides, Profile, State};

/// Shown when a **profile** name is refused.
pub(crate) const NAME_NOTICE: &str = "A profile name must have 1 to 30 characters.";

/// The name to save: trimmed, 1 to 30 characters.
pub(crate) fn clean_name(name: &str) -> Option<String> {
    let name = name.trim();
    (1..=30)
        .contains(&name.chars().count())
        .then(|| name.to_string())
}

/// Replaces the **profiles** with what local storage now holds. The active **profile** is
/// cleared when it is not among them: it was deleted here or on another device.
pub(crate) fn replace(state: &mut State, profiles: Vec<Profile>) {
    state.profiles = profiles;
    if let Some(active) = &state.active_profile
        && !state.profiles.iter().any(|profile| profile.id == *active)
    {
        state.active_profile = None;
    }
}

/// The **overrides** of the active **profile**, if there is one.
pub(crate) fn active_overrides(state: &State) -> Option<&Overrides> {
    let active = state.active_profile.as_deref()?;
    state
        .profiles
        .iter()
        .find(|profile| profile.id == active)
        .map(|profile| &profile.overrides)
}

/// Makes `id` the active **profile**. Ignored when there is no such **profile**.
pub(crate) fn select(state: &mut State, id: String) {
    if state.profiles.iter().any(|profile| profile.id == id) {
        state.active_profile = Some(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_trimmed_and_between_1_and_30_characters() {
        assert_eq!(clean_name("  Ana "), Some("Ana".into()));
        assert_eq!(clean_name("   "), None);
        assert_eq!(
            clean_name(&"é".repeat(30)).map(|n| n.chars().count()),
            Some(30)
        );
        assert_eq!(clean_name(&"x".repeat(31)), None);
    }
}
