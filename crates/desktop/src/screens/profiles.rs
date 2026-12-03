//! The **profile** picker, shown in place of everything else when someone is signed in and no
//! **profile** is chosen. Everything here is drawing; every change is a `Command`.

use eframe::egui;
use streem_core::{Command, Core, State};

const TILE: f32 = 140.0;
const GAP: f32 = 16.0;

#[derive(Default)]
pub struct ProfilesScreen {
    /// Rename and delete are shown on each tile.
    manage: bool,
    /// The **profile** being renamed, and the name typed so far.
    renaming: Option<(String, String)>,
    /// The **profile** whose deletion waits for confirmation.
    deleting: Option<String>,
    /// The name typed for a new **profile**, while the "Add profile" tile asks for it.
    adding: Option<String>,
}

impl ProfilesScreen {
    pub fn ui(&mut self, ui: &mut egui::Ui, state: &State, core: &Core) {
        ui.vertical_centered(|ui| {
            ui.add_space(60.0);
            ui.heading("Who is watching?");
            ui.add_space(24.0);
        });
        // One tile for each **profile**, and the "Add profile" one, centred as a row.
        let tiles = state.profiles.len() + 1;
        let width = tiles as f32 * (TILE + GAP) - GAP;
        egui::ScrollArea::horizontal().show(ui, |ui| {
            ui.horizontal_top(|ui| {
                ui.add_space(((ui.available_width() - width) / 2.0).max(0.0));
                for profile in &state.profiles {
                    ui.vertical(|ui| {
                        ui.set_width(TILE);
                        self.profile_tile(ui, &profile.id, &profile.name, core);
                    });
                    ui.add_space(GAP - ui.spacing().item_spacing.x);
                }
                ui.vertical(|ui| {
                    ui.set_width(TILE);
                    self.add_tile(ui, core);
                });
            });
        });
        ui.add_space(24.0);
        ui.vertical_centered(|ui| {
            if ui.selectable_label(self.manage, "Manage").clicked() {
                self.manage = !self.manage;
                self.renaming = None;
                self.deleting = None;
            }
        });
    }

    fn profile_tile(&mut self, ui: &mut egui::Ui, id: &str, name: &str, core: &Core) {
        if tile(ui, &first_letter(name), name).clicked() && !self.manage {
            core.send(Command::SelectProfile { id: id.to_string() });
        }
        if !self.manage {
            return;
        }
        if let Some((renaming, text)) = &mut self.renaming
            && renaming == id
        {
            let field = ui.add(egui::TextEdit::singleline(text).desired_width(TILE));
            let enter = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
            let mut done = false;
            ui.horizontal(|ui| {
                if (ui.button("Save").clicked() || enter) && !text.trim().is_empty() {
                    core.send(Command::RenameProfile {
                        id: id.to_string(),
                        name: text.clone(),
                    });
                    done = true;
                } else if ui.button("Cancel").clicked() {
                    done = true;
                }
            });
            if done {
                self.renaming = None;
            }
        } else if self.deleting.as_deref() == Some(id) {
            ui.label(format!("Delete {name}?"));
            ui.horizontal(|ui| {
                if ui.button("Delete").clicked() {
                    core.send(Command::DeleteProfile { id: id.to_string() });
                    self.deleting = None;
                }
                if ui.button("Cancel").clicked() {
                    self.deleting = None;
                }
            });
        } else {
            ui.horizontal(|ui| {
                if ui.button("Rename").clicked() {
                    self.renaming = Some((id.to_string(), name.to_string()));
                    self.deleting = None;
                }
                if ui.button("Delete").clicked() {
                    self.deleting = Some(id.to_string());
                    self.renaming = None;
                }
            });
        }
    }

    fn add_tile(&mut self, ui: &mut egui::Ui, core: &Core) {
        let Some(text) = &mut self.adding else {
            if tile(ui, "+", "Add profile").clicked() {
                self.adding = Some(String::new());
            }
            return;
        };
        let field = ui.add(
            egui::TextEdit::singleline(text)
                .hint_text("Name")
                .desired_width(TILE),
        );
        let enter = field.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        let mut done = false;
        ui.horizontal(|ui| {
            if (ui.button("Add").clicked() || enter) && !text.trim().is_empty() {
                core.send(Command::CreateProfile { name: text.clone() });
                done = true;
            } else if ui.button("Cancel").clicked() {
                done = true;
            }
        });
        if done {
            self.adding = None;
        }
    }
}

/// A large square with `letter` in it and `name` below. Returns its response.
fn tile(ui: &mut egui::Ui, letter: &str, name: &str) -> egui::Response {
    let (rect, response) = ui.allocate_exact_size(egui::vec2(TILE, TILE), egui::Sense::click());
    let fill = if response.hovered() {
        egui::Color32::from_gray(80)
    } else {
        egui::Color32::from_gray(60)
    };
    ui.painter().rect_filled(rect, 8.0, fill);
    ui.painter().text(
        rect.center(),
        egui::Align2::CENTER_CENTER,
        letter,
        egui::FontId::proportional(56.0),
        egui::Color32::WHITE,
    );
    ui.add(egui::Label::new(name).truncate());
    response.on_hover_cursor(egui::CursorIcon::PointingHand)
}

/// The first letter of the name, upper case.
fn first_letter(name: &str) -> String {
    name.chars()
        .next()
        .map(|c| c.to_uppercase().to_string())
        .unwrap_or_default()
}
