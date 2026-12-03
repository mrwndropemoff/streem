//! The player screen: the video fills the window and a control bar is drawn over it.
//!
//! Everything here is drawing and commands. The controls send `SetPaused`, `Seek` and
//! `StopPlayback` to `Core`, and show what `State.playback` says. The video itself is drawn by
//! [`MpvView`]. The audio and subtitle menus are the one exception to the commands: they pick a
//! track on the `MpvView` directly, because that choice is local to the player.

use std::time::{Duration, Instant};

use eframe::egui;
use streem_core::{ActiveParty, Command, Core, Playback, State};

use crate::mpv_view::{MpvView, Track};

/// The bar and the pointer disappear after this long without the mouse moving.
const HIDE_AFTER: Duration = Duration::from_secs(3);
/// How far the arrow keys jump.
const KEY_SEEK_SECS: f64 = 10.0;
/// Room beside the slider for the time label.
const TIME_LABEL_WIDTH: f32 = 170.0;
/// The width of the audio and subtitle menus' buttons.
const TRACK_MENU_WIDTH: f32 = 150.0;

pub struct PlayerScreen {
    last_activity: Instant,
    /// Where the slider is while it is being dragged. Nothing is sent until it is let go.
    scrubbing: Option<f64>,
    /// The audio or subtitle menu was open in the last frame, which keeps the bar visible.
    menu_open: bool,
}

impl Default for PlayerScreen {
    fn default() -> Self {
        PlayerScreen {
            last_activity: Instant::now(),
            scrubbing: None,
            menu_open: false,
        }
    }
}

impl PlayerScreen {
    /// Draws the video, then the bar and the keyboard shortcuts.
    pub fn ui(&mut self, ui: &mut egui::Ui, state: &State, core: &Core, video: &MpvView) {
        let Some(playback) = &state.playback else {
            return;
        };
        let ctx = ui.ctx().clone();

        // Taken before any widget is drawn, so that a focused button or slider does not act
        // on the same key press a second time.
        self.keys(&ctx, playback, core);
        self.track_activity(&ctx);

        egui::CentralPanel::default()
            .frame(egui::Frame::NONE)
            .show(ui, |ui| {
                let rect = ui.max_rect();
                video.paint(ui, rect);
                if playback.buffering {
                    ui.put(
                        egui::Rect::from_center_size(rect.center(), egui::vec2(48.0, 48.0)),
                        egui::Spinner::new().size(48.0),
                    );
                }
            });

        party_panel(&ctx, state, core);
        if self.bar_is_visible() {
            self.bar(&ctx, playback, state.party.as_ref(), core, video);
        } else {
            ctx.set_cursor_icon(egui::CursorIcon::None);
            self.scrubbing = None;
        }
    }

    /// Put the screen away: the next time it is shown, the bar is visible again.
    pub fn on_leave(&mut self) {
        self.last_activity = Instant::now();
        self.scrubbing = None;
        self.menu_open = false;
    }

    fn keys(&mut self, ctx: &egui::Context, playback: &Playback, core: &Core) {
        let none = egui::Modifiers::NONE;
        let (space, left, right, escape, fullscreen) = ctx.input_mut(|input| {
            (
                input.consume_key(none, egui::Key::Space),
                input.consume_key(none, egui::Key::ArrowLeft),
                input.consume_key(none, egui::Key::ArrowRight),
                input.consume_key(none, egui::Key::Escape),
                input.key_pressed(egui::Key::F),
            )
        });
        if space {
            core.send(Command::SetPaused(!playback.paused));
        }
        if left {
            core.send(Command::Seek {
                position_secs: playback.position_secs - KEY_SEEK_SECS,
            });
        }
        if right {
            core.send(Command::Seek {
                position_secs: playback.position_secs + KEY_SEEK_SECS,
            });
        }
        if escape {
            core.send(Command::StopPlayback);
        }
        if fullscreen {
            // The real state, so that leaving fullscreen through the window manager cannot
            // leave this one wrong.
            let is_fullscreen = ctx.input(|input| input.viewport().fullscreen.unwrap_or(false));
            ctx.send_viewport_cmd(egui::ViewportCommand::Fullscreen(!is_fullscreen));
        }
        if space || left || right || escape || fullscreen {
            self.last_activity = Instant::now();
        }
    }

    fn track_activity(&mut self, ctx: &egui::Context) {
        let moved = ctx.input(|input| {
            input.pointer.delta() != egui::Vec2::ZERO || input.pointer.any_pressed()
        });
        if moved {
            self.last_activity = Instant::now();
        }
        // Nothing else wakes the screen up to hide the bar while the video is paused.
        if let Some(left) = HIDE_AFTER.checked_sub(self.last_activity.elapsed()) {
            ctx.request_repaint_after(left);
        }
    }

    fn bar_is_visible(&self) -> bool {
        self.last_activity.elapsed() < HIDE_AFTER || self.scrubbing.is_some() || self.menu_open
    }

    fn bar(
        &mut self,
        ctx: &egui::Context,
        playback: &Playback,
        state_party: Option<&ActiveParty>,
        core: &Core,
        video: &MpvView,
    ) {
        egui::Area::new(egui::Id::unique("player-bar"))
            .anchor(egui::Align2::LEFT_BOTTOM, [0.0, 0.0])
            .show(ctx, |ui| {
                let width = ctx.content_rect().width();
                egui::Frame::NONE
                    .fill(egui::Color32::from_black_alpha(170))
                    .inner_margin(8.0)
                    .show(ui, |ui| {
                        ui.set_width(width - 16.0);
                        ui.add(
                            egui::Label::new(egui::RichText::new(&playback.title).strong())
                                .truncate(),
                        );
                        ui.horizontal(|ui| {
                            if ui.button("Back").clicked() {
                                core.send(Command::StopPlayback);
                            }
                            let label = if playback.paused { "Play" } else { "Pause" };
                            if ui.button(label).clicked() {
                                core.send(Command::SetPaused(!playback.paused));
                            }
                            if state_party.is_none() && ui.button("Start watch party").clicked() {
                                core.send(Command::StartParty);
                            }
                            self.track_menus(ui, playback, video);
                            self.seek_slider(ui, playback, core);
                        });
                    });
            });
    }

    /// The audio menu, and the subtitle menu: "Off", the tracks inside the file, then the
    /// **addon** ones. Picking one switches at once.
    fn track_menus(&mut self, ui: &mut egui::Ui, playback: &Playback, video: &MpvView) {
        let tracks = video.tracks(&playback.subtitles);

        let audio = track_menu(ui, "audio-track", "Audio", &tracks.audio, None);
        if let Some(Pick::Track(id)) = audio.picked {
            video.select_audio(id);
        }
        let subtitles = track_menu(
            ui,
            "subtitle-track",
            "Subtitles",
            &tracks.subtitles,
            Some("Off"),
        );
        match subtitles.picked {
            Some(Pick::Off) => video.select_subtitle(None),
            Some(Pick::Track(id)) => video.select_subtitle(Some(id)),
            None => {}
        }
        self.menu_open = audio.open || subtitles.open;
    }

    fn seek_slider(&mut self, ui: &mut egui::Ui, playback: &Playback, core: &Core) {
        let duration = playback.duration_secs;
        let mut position = self.scrubbing.unwrap_or(playback.position_secs);
        ui.spacing_mut().slider_width = (ui.available_width() - TIME_LABEL_WIDTH).max(80.0);
        let response =
            ui.add(egui::Slider::new(&mut position, 0.0..=duration.max(0.1)).show_value(false));
        if response.dragged() || response.changed() {
            self.scrubbing = Some(position);
        }
        // Letting go of a drag, or a plain click on the track, which is not a drag.
        let released = response.drag_stopped() || response.clicked();
        if released && self.scrubbing.is_some() {
            core.send(Command::Seek {
                position_secs: position,
            });
            self.scrubbing = None;
        }
        ui.label(format!("{} / {}", clock(position), clock(duration)));
    }
}

/// While in a **watch party**: who is in it, and the way out. Always shown, as it is not a
/// control the person wants hidden.
fn party_panel(ctx: &egui::Context, state: &State, core: &Core) {
    let Some(party) = &state.party else {
        return;
    };
    egui::Area::new(egui::Id::unique("party-panel"))
        .anchor(egui::Align2::RIGHT_TOP, [-8.0, 8.0])
        .show(ctx, |ui| {
            egui::Frame::NONE
                .fill(egui::Color32::from_black_alpha(170))
                .inner_margin(8.0)
                .show(ui, |ui| {
                    ui.label(egui::RichText::new("Watch party").strong());
                    for member in &party.members {
                        ui.label(member);
                    }
                    if ui.button("Leave").clicked() {
                        core.send(Command::LeaveParty);
                    }
                });
        });
}

/// What a track menu did this frame.
struct MenuOutcome {
    open: bool,
    picked: Option<Pick>,
}

/// An entry of a track menu that was clicked.
enum Pick {
    /// The "Off" entry.
    Off,
    /// A track, by mpv's id.
    Track(i64),
}

/// A menu of `tracks` whose button reads "`name`: selected track". With `off`, the first entry
/// turns the tracks off.
fn track_menu(
    ui: &mut egui::Ui,
    id_salt: &str,
    name: &str,
    tracks: &[Track],
    off: Option<&str>,
) -> MenuOutcome {
    let selected = tracks.iter().find(|track| track.selected);
    let current = selected
        .map(|track| track.label.as_str())
        .or(off)
        .unwrap_or("None");
    let mut picked = None;
    let response = egui::ComboBox::from_id_salt(id_salt)
        .width(TRACK_MENU_WIDTH)
        .truncate()
        .selected_text(format!("{name}: {current}"))
        .show_ui(ui, |ui| {
            if let Some(off) = off
                && ui.selectable_label(selected.is_none(), off).clicked()
            {
                picked = Some(Pick::Off);
            }
            for track in tracks {
                if ui.selectable_label(track.selected, &track.label).clicked() {
                    picked = Some(Pick::Track(track.id));
                }
            }
        });
    MenuOutcome {
        open: response.inner.is_some(),
        picked,
    }
}

/// "mm:ss", or "h:mm:ss" from one hour on.
fn clock(secs: f64) -> String {
    let secs = secs.max(0.0) as u64;
    let (hours, minutes, seconds) = (secs / 3600, secs / 60 % 60, secs % 60);
    if hours > 0 {
        format!("{hours}:{minutes:02}:{seconds:02}")
    } else {
        format!("{minutes:02}:{seconds:02}")
    }
}
