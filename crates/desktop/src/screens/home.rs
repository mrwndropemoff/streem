//! The home screen: "Continue watching" when there is something to continue, then one
//! horizontal row of posters for each catalog the **addons** offer.
//!
//! Everything here is drawing. Rows come from `State.continue_watching` and
//! `State.home` and are drawn with [`super::continue_row`] and [`super::catalog_row`].

use eframe::egui;
use streem_core::{Command, ContinueItem, Core, MetaPreview, PartySummary, State};

use super::Textures;

/// What was clicked on the home screen.
pub enum Opened {
    Title(MetaPreview),
    /// A video in "Continue watching".
    Video(ContinueItem),
}

#[derive(Default)]
pub struct HomeScreen {
    textures: Textures,
}

impl HomeScreen {
    /// Draws the rows. Returns what was clicked this frame, if anything.
    pub fn ui(&mut self, ui: &mut egui::Ui, state: &State, core: &Core) -> Option<Opened> {
        let mut opened = None;
        // The scroll position lives under this id, so it is still there when the person comes
        // back from the details screen.
        egui::ScrollArea::vertical()
            .id_salt("home")
            .auto_shrink([false, false])
            .show(ui, |ui| {
                let joining = state.party.as_ref().is_some_and(|party| party.joining);
                for party in &state.parties {
                    ui.horizontal(|ui| {
                        ui.label(banner(party));
                        let this_one = joining
                            && state
                                .party
                                .as_ref()
                                .is_some_and(|p| p.party_id == party.party_id);
                        if this_one {
                            ui.spinner();
                        }
                        let join = ui.add_enabled(state.party.is_none(), egui::Button::new("Join"));
                        if join.clicked() {
                            core.send(Command::JoinParty {
                                party_id: party.party_id.clone(),
                            });
                        }
                    });
                }
                if !state.parties.is_empty() {
                    ui.add_space(12.0);
                }
                if !state.continue_watching.is_empty() {
                    let items = &state.continue_watching;
                    if let Some(item) = super::continue_row(ui, items, &mut self.textures, core) {
                        opened = Some(Opened::Video(item));
                    }
                    ui.add_space(12.0);
                }
                if state.home.is_empty() {
                    ui.label("No catalogs yet. Install an addon on the Addons screen.");
                }
                for (index, row) in state.home.iter().enumerate() {
                    let id_salt = ("home-row", index);
                    if let Some(item) =
                        super::catalog_row(ui, id_salt, row, &mut self.textures, core)
                    {
                        opened = Some(Opened::Title(item));
                    }
                    ui.add_space(12.0);
                }
            });
        opened
    }
}

/// "Sam is watching Dune", "Sam and Alex are watching Dune", "Sam and 2 others are watching
/// Dune".
fn banner(party: &PartySummary) -> String {
    let who = match party.members.as_slice() {
        [one] => format!("{one} is"),
        [one, two] => format!("{one} and {two} are"),
        [one, rest @ ..] => format!("{one} and {} others are", rest.len()),
        [] => return format!("Someone is watching {}", party.title),
    };
    format!("{who} watching {}", party.title)
}
