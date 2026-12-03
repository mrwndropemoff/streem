//! The engine of Streem: **addons**, local storage and (later) sync and playback.
//! It has no UI code. A UI sends [`Command`]s to [`Core`] and draws the [`State`] it publishes.

pub mod addon;
mod app;
mod backend;
mod history;
mod library;
mod party;
mod playback;
mod posters;
mod profiles;
pub mod settings;
mod store;

use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::thread::JoinHandle;

use tokio::sync::{mpsc, oneshot};

pub use addon::types::{Meta, MetaPreview, Video};
pub use backend::BackendConfig;
pub use posters::Poster;
pub use settings::{OverrideSetting, Overrides, SUBTITLES_OFF, Settings};

/// Installed on first launch.
const CINEMETA_URL: &str = "https://v3-cinemeta.strem.io/manifest.json";

/// A request from the UI. Its `Debug` hides the Real-Debrid key and pasted **addon** URLs,
/// which can hold the key.
#[derive(Clone, PartialEq)]
pub enum Command {
    /// Installs an **addon** from its manifest URL. The URL may hold the `{real_debrid_key}`
    /// placeholder; with no key saved, such an **addon** is listed but skipped, and its
    /// manifest is fetched once a key is saved. A pasted URL that holds the saved key is stored
    /// with the placeholder in its place.
    InstallAddon {
        url: String,
    },
    RemoveAddon {
        url: String,
    },
    DismissNotice,
    /// Fetches the catalogs of the installed **addons** again. `Core` also does this by itself
    /// at startup and whenever the installed **addons** change.
    LoadHome,
    /// Searches every catalog of the installed **addons** that supports search, all at once.
    /// Replaces the results of any earlier search. An empty or whitespace-only query is the
    /// same as [`Command::ClearSearch`].
    Search {
        query: String,
    },
    /// Forgets the latest search; results still on their way are ignored.
    ClearSearch,
    /// Opens the details of a title. Asks the first installed **addon** that offers `meta`
    /// for this type and id.
    OpenTitle {
        meta_type: String,
        meta_id: String,
    },
    CloseTitle,
    /// Lists the streams of one video of the open title: the meta id for a movie, the
    /// episode's own id for a series. Asks every installed **addon** that offers `stream` for
    /// the title's type and this id, all at once. Ignored when no title is open.
    LoadStreams {
        video_id: String,
    },
    /// Plays one stream of the open title's current stream list: `stream_index` counts within
    /// the group of the **addon** with id `addon_id`. Ignored when there is no such stream or it
    /// is not playable. Playback starts at once; the **addons** that offer `subtitles` for the
    /// video are asked in the background, and their tracks are added to
    /// [`Playback::subtitles`] as they arrive.
    Play {
        addon_id: String,
        stream_index: usize,
    },
    /// Pauses or resumes. Ignored when nothing is playing.
    SetPaused(bool),
    /// Jumps to a position, kept within the video's length. Ignored when nothing is playing.
    Seek {
        position_secs: f64,
    },
    /// Ends playback, which takes the person back to the stream list.
    StopPlayback,
    /// What the player says about itself. Only the player sends this.
    ReportPlayback(PlaybackReport),
    /// Adds the title in [`State::details`] to the library, or moves it to the front if it is
    /// already there. Ignored unless its details are ready.
    AddToLibrary,
    /// Takes a title out of the library. Ignored when it is not there.
    RemoveFromLibrary {
        meta_id: String,
    },
    /// Takes a title out of [`State::continue_watching`]: every saved position of it. Playing it
    /// again brings it back.
    DismissContinue {
        meta_id: String,
    },
    /// Saves the Real-Debrid key; `None` or a blank key clears it. A changed key clears or sets
    /// [`InstalledAddon::skipped_reason`], fetches again the manifests of the **addons** whose
    /// URL has the placeholder, and reloads the home screen.
    SetRealDebridKey(Option<String>),
    /// Saves the languages the player prefers, as ISO 639-2 codes such as `eng`.
    SetPlaybackLanguages {
        audio: Option<String>,
        subtitle: Option<String>,
    },
    /// Creates an **account** and signs in to it. Ignored unless [`State::session`] is
    /// [`Session::SignedOut`].
    SignUp {
        email: String,
        password: String,
    },
    /// Signs in to an existing **account**. Ignored unless [`State::session`] is
    /// [`Session::SignedOut`].
    SignIn {
        email: String,
        password: String,
    },
    /// Signs this device out. Ignored unless [`State::session`] is [`Session::SignedIn`].
    SignOut,
    /// Creates a **profile** with a fresh id. The name is trimmed and must have 1 to 30
    /// characters, otherwise a [`Notice`] says so.
    CreateProfile {
        name: String,
    },
    /// Renames a **profile**, by the same name rule.
    RenameProfile {
        id: String,
        name: String,
    },
    /// Deletes a **profile**. When it is the active one, [`State::active_profile`] is cleared.
    DeleteProfile {
        id: String,
    },
    /// Makes a **profile** in [`State::profiles`] the active one.
    SelectProfile {
        id: String,
    },
    /// Clears [`State::active_profile`], which takes the person back to the picker.
    SwitchProfile,
    /// Sets one **override** of a **profile**, or removes it with `None`; a blank value removes
    /// it too. The **profile** need not be the active one. The value may be a key: never log it.
    SetOverride {
        profile_id: String,
        setting: OverrideSetting,
        value: Option<String>,
    },
    /// Runs a sync pass now. `Core` also syncs by itself, after sign-in, every 20 seconds and
    /// a second after a local change.
    SyncNow,
    /// Starts a **watch party** on the video playing, which every other device of the **account**
    /// then sees in [`State::parties`]. Ignored unless something is playing under an active
    /// **profile**, and while this device is already in one.
    StartParty,
    /// Leaves the **watch party** this device is in. Stopping or ending the video, starting
    /// another one, switching **profile** and signing out leave it too.
    LeaveParty,
    /// Joins a **watch party** of [`State::parties`]: plays the same file, through this
    /// **profile**'s own key, where the party is now. [`ActiveParty::joining`] is true until
    /// it plays; if the file cannot be found, or no member answers, a [`Notice`] says so and
    /// nothing changes. Ignored unless it is in [`State::parties`] and this device is neither
    /// in a **watch party** nor joining one.
    JoinParty {
        party_id: String,
    },
}

// By hand, so that no `{:?}` of a command, in a log or a failed test, can print the key or a
// password.
impl std::fmt::Debug for Command {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let hidden = |set: bool| if set { "<hidden>" } else { "None" };
        match self {
            Command::InstallAddon { .. } => f
                .debug_struct("InstallAddon")
                .field("url", &format_args!("<hidden>"))
                .finish(),
            Command::RemoveAddon { url } => {
                f.debug_struct("RemoveAddon").field("url", url).finish()
            }
            Command::DismissNotice => f.write_str("DismissNotice"),
            Command::LoadHome => f.write_str("LoadHome"),
            Command::Search { query } => f.debug_struct("Search").field("query", query).finish(),
            Command::ClearSearch => f.write_str("ClearSearch"),
            Command::OpenTitle { meta_type, meta_id } => f
                .debug_struct("OpenTitle")
                .field("meta_type", meta_type)
                .field("meta_id", meta_id)
                .finish(),
            Command::CloseTitle => f.write_str("CloseTitle"),
            Command::LoadStreams { video_id } => f
                .debug_struct("LoadStreams")
                .field("video_id", video_id)
                .finish(),
            Command::Play {
                addon_id,
                stream_index,
            } => f
                .debug_struct("Play")
                .field("addon_id", addon_id)
                .field("stream_index", stream_index)
                .finish(),
            Command::SetPaused(paused) => f.debug_tuple("SetPaused").field(paused).finish(),
            Command::Seek { position_secs } => f
                .debug_struct("Seek")
                .field("position_secs", position_secs)
                .finish(),
            Command::StopPlayback => f.write_str("StopPlayback"),
            Command::ReportPlayback(report) => {
                f.debug_tuple("ReportPlayback").field(report).finish()
            }
            Command::AddToLibrary => f.write_str("AddToLibrary"),
            Command::RemoveFromLibrary { meta_id } => f
                .debug_struct("RemoveFromLibrary")
                .field("meta_id", meta_id)
                .finish(),
            Command::DismissContinue { meta_id } => f
                .debug_struct("DismissContinue")
                .field("meta_id", meta_id)
                .finish(),
            Command::SetRealDebridKey(key) => f
                .debug_tuple("SetRealDebridKey")
                .field(&format_args!("{}", hidden(key.is_some())))
                .finish(),
            Command::SetPlaybackLanguages { audio, subtitle } => f
                .debug_struct("SetPlaybackLanguages")
                .field("audio", audio)
                .field("subtitle", subtitle)
                .finish(),
            Command::SignUp { email, .. } => f
                .debug_struct("SignUp")
                .field("email", email)
                .field("password", &format_args!("<hidden>"))
                .finish(),
            Command::SignIn { email, .. } => f
                .debug_struct("SignIn")
                .field("email", email)
                .field("password", &format_args!("<hidden>"))
                .finish(),
            Command::SignOut => f.write_str("SignOut"),
            Command::CreateProfile { name } => {
                f.debug_struct("CreateProfile").field("name", name).finish()
            }
            Command::RenameProfile { id, name } => f
                .debug_struct("RenameProfile")
                .field("id", id)
                .field("name", name)
                .finish(),
            Command::DeleteProfile { id } => {
                f.debug_struct("DeleteProfile").field("id", id).finish()
            }
            Command::SelectProfile { id } => {
                f.debug_struct("SelectProfile").field("id", id).finish()
            }
            Command::SwitchProfile => f.write_str("SwitchProfile"),
            Command::SetOverride {
                profile_id,
                setting,
                value,
            } => {
                let shown = match setting {
                    OverrideSetting::RealDebridKey => hidden(value.is_some()).to_string(),
                    _ => format!("{value:?}"),
                };
                f.debug_struct("SetOverride")
                    .field("profile_id", profile_id)
                    .field("setting", setting)
                    .field("value", &format_args!("{shown}"))
                    .finish()
            }
            Command::SyncNow => f.write_str("SyncNow"),
            Command::StartParty => f.write_str("StartParty"),
            Command::LeaveParty => f.write_str("LeaveParty"),
            Command::JoinParty { party_id } => f
                .debug_struct("JoinParty")
                .field("party_id", party_id)
                .finish(),
        }
    }
}

/// Whether someone is signed in to an **account** on this device.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum Session {
    /// The app was built without the sync backend's address. No one can sign in; the data
    /// stored on this device is used as it is.
    #[default]
    NotConfigured,
    /// No one is signed in. `error` is text for the person: why the last attempt failed, or
    /// why they were signed out.
    SignedOut {
        error: Option<String>,
    },
    /// Waiting for the server: at startup, or while signing in, up or out.
    Working,
    SignedIn {
        email: String,
    },
}

/// Everything the UI draws. Replaced as a whole after every change.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct State {
    /// Whether someone is signed in. With a sync backend, everything below stays empty until
    /// someone is, and is emptied again when they sign out.
    pub session: Session,
    pub addons: Vec<InstalledAddon>,
    pub notice: Option<Notice>,
    /// One row for each catalog the installed **addons** offer, in **addon** order.
    pub home: Vec<CatalogRow>,
    /// The latest search, until it is cleared.
    pub search: Option<Search>,
    /// The title the person opened, until they close it.
    pub details: Option<Details>,
    /// The stream being played, until it ends or the person stops it.
    pub playback: Option<Playback>,
    /// The titles in the library, most recently added first. Empty until it is loaded from
    /// local storage at startup.
    pub library: Vec<LibraryItem>,
    /// What to pick up again, most recently watched first: unfinished videos, one for each
    /// title. Empty until it is loaded from local storage at startup.
    pub continue_watching: Vec<ContinueItem>,
    /// The **account**'s own values, loaded from local storage at startup, all unset until
    /// then. A settings command changes them at once; the save follows.
    pub account_settings: Settings,
    /// The settings in force: the active **profile**'s **overrides** over `account_settings`.
    /// Recomputed by `Core`; never set by the UI.
    pub settings: Settings,
    /// The **profiles** of the **account**, ordered by name. Empty until loaded from local
    /// storage.
    pub profiles: Vec<Profile>,
    /// The **profile** in use, by id. Not remembered between launches.
    pub active_profile: Option<String>,
    /// The sync backend could not be reached by the latest request to it.
    pub offline: bool,
    /// The **watch parties** running on the **account**'s other devices, newest first. Not the
    /// one this device is in. Empty while the channel to the other devices cannot be reached.
    pub parties: Vec<PartySummary>,
    /// The **watch party** this device is in.
    pub party: Option<ActiveParty>,
}

/// A **watch party** running on other devices of the **account**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PartySummary {
    pub party_id: String,
    /// As in [`Playback::title`].
    pub title: String,
    /// The names of the **profiles** in it, sorted.
    pub members: Vec<String>,
}

/// The **watch party** this device is in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveParty {
    pub party_id: String,
    /// The names of the **profiles** in it, sorted. While the channel cannot be reached, only
    /// this device's.
    pub members: Vec<String>,
    /// True from [`Command::JoinParty`] until the video plays.
    pub joining: bool,
}

/// One viewer under an **account**.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Profile {
    pub id: String,
    pub name: String,
    pub overrides: Overrides,
}

/// A title in the library: enough to draw its poster and open its details again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryItem {
    pub meta_type: String,
    pub meta_id: String,
    pub name: String,
    pub poster: Option<String>,
}

/// A video the person started and did not finish.
#[derive(Debug, Clone, PartialEq)]
pub struct ContinueItem {
    pub meta_type: String,
    pub meta_id: String,
    /// The meta id for a movie, the episode's own id for a series.
    pub video_id: String,
    /// As in [`Playback::title`].
    pub name: String,
    pub poster: Option<String>,
    pub position_secs: f64,
    pub duration_secs: f64,
}

/// A title the person opened, and what its **addon** said about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Details {
    pub meta_type: String,
    pub meta_id: String,
    pub meta: Load<Meta>,
    /// The streams of the video last asked for with [`Command::LoadStreams`].
    pub streams: Option<StreamList>,
    /// The title is in [`State::library`].
    pub in_library: bool,
}

/// The streams of one video, grouped by the **addon** that supplied them, in **addon** order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamList {
    pub video_id: String,
    /// A group that loaded with no streams is dropped.
    pub groups: Vec<StreamGroup>,
}

/// The streams one **addon** offers for a video.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamGroup {
    /// The id in the **addon**'s manifest.
    pub addon_id: String,
    pub addon_name: String,
    pub streams: Load<Vec<StreamItem>>,
}

/// One stream as the UI shows it. Its link stays inside `streem-core`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamItem {
    pub name: String,
    pub description: String,
    pub filename: Option<String>,
    /// True only for an `http://` or `https://` link.
    pub playable: bool,
    /// Text for the person using the app, set when `playable` is false.
    pub unplayable_reason: Option<String>,
}

/// A stream being played: what it is, what the player should be doing, and what the player
/// last said it is doing. The player makes itself match the middle part.
#[derive(Clone, PartialEq)]
pub struct Playback {
    // What is playing.
    pub meta_type: String,
    pub meta_id: String,
    pub video_id: String,
    /// "Name", or for an episode "Name · S1E2 · Episode title".
    pub title: String,
    pub poster: Option<String>,
    /// The id in the **addon**'s manifest.
    pub addon_id: String,
    pub stream_name: String,
    pub filename: Option<String>,
    /// The link to play. Only the player reads it. Never log it: later it can hold a
    /// **debrid service** key.
    pub url: String,

    // What the player should be doing.
    pub paused: bool,
    /// The latest jump asked for. The player does it once for each new `id`.
    pub seek: Option<SeekRequest>,

    // What the player last said.
    pub position_secs: f64,
    /// Zero until the player knows it.
    pub duration_secs: f64,
    pub buffering: bool,

    /// Subtitles supplied by **addons**, in the order they arrived. Starts empty and only grows
    /// while the same video plays. The tracks inside the file are not listed here.
    pub subtitles: Vec<SubtitleTrack>,
}

/// A subtitle file an **addon** offers for the video being played.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubtitleTrack {
    /// As the **addon** gave it, usually an ISO 639-2 code such as `eng`.
    pub lang: String,
    /// An `http://` or `https://` link. Only the player reads it.
    pub url: String,
    pub addon_name: String,
}

// By hand, so that no `{:?}` of the state, in a log or a failed test, can print the link or the
// links of the subtitles.
impl std::fmt::Debug for Playback {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Playback")
            .field("title", &self.title)
            .field("video_id", &self.video_id)
            .field("addon_id", &self.addon_id)
            .field("stream_name", &self.stream_name)
            .field("paused", &self.paused)
            .field("seek", &self.seek)
            .field("position_secs", &self.position_secs)
            .field("duration_secs", &self.duration_secs)
            .field("buffering", &self.buffering)
            .field("subtitles", &self.subtitles.len())
            .finish_non_exhaustive()
    }
}

/// A jump to a position. `id` grows with every request, so the player can tell a new one from
/// one it has already done.
#[derive(Debug, Clone, PartialEq)]
pub struct SeekRequest {
    pub id: u64,
    pub position_secs: f64,
}

/// What the player tells `Core` about itself, with [`Command::ReportPlayback`].
#[derive(Debug, Clone, PartialEq)]
pub struct PlaybackReport {
    pub position_secs: f64,
    pub duration_secs: f64,
    pub buffering: bool,
    /// The stream played to its end.
    pub ended: bool,
    /// The stream could not be played. The text is for the log, not for the person.
    pub failed: Option<String>,
}

/// Something that is being fetched, or has been.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Load<T> {
    Loading,
    Ready(T),
    /// Text for the person using the app.
    Failed(String),
}

/// One catalog of one **addon**, shown on the home or search screen as a row of posters.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CatalogRow {
    pub addon_name: String,
    pub catalog_name: String,
    pub meta_type: String,
    pub items: Load<Vec<MetaPreview>>,
}

/// The results of a search: one row for each catalog that supports search, in **addon** order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Search {
    /// What was searched for, without surrounding whitespace.
    pub query: String,
    pub rows: Vec<CatalogRow>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InstalledAddon {
    /// As stored: may hold the `{real_debrid_key}` placeholder, never the key itself.
    pub url: String,
    /// The fields below come from the manifest. While it has not been fetched yet, `id`,
    /// `version` and `description` are empty and `name` is the URL's host.
    pub id: String,
    pub name: String,
    pub version: String,
    pub description: String,
    /// Why the **addon** is left out of every request, for the person using the app. Set when
    /// its URL has the placeholder and no Real-Debrid key is saved.
    pub skipped_reason: Option<String>,
}

/// A message for the person using the app, such as why an install failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub id: u64,
    pub text: String,
}

/// The running engine. Dropping it stops the background thread.
pub struct Core {
    commands: mpsc::UnboundedSender<app::Message>,
    state: Arc<RwLock<Arc<State>>>,
    posters: Arc<posters::PosterCache>,
    shutdown: Option<oneshot::Sender<()>>,
    thread: Option<JoinHandle<()>>,
}

impl Core {
    /// Starts the background runtime. `on_change` is called after every state change.
    pub fn start(data_dir: PathBuf, on_change: impl Fn() + Send + Sync + 'static) -> Core {
        Core::start_with_backend(data_dir, BackendConfig::from_build(), on_change)
    }

    /// Like [`Core::start`], with the sync backend given rather than read from the build.
    /// With `None` the session is [`Session::NotConfigured`].
    pub fn start_with_backend(
        data_dir: PathBuf,
        backend: Option<BackendConfig>,
        on_change: impl Fn() + Send + Sync + 'static,
    ) -> Core {
        let defaults = vec![CINEMETA_URL.to_string()];
        Core::start_with_options(data_dir, backend, on_change, defaults)
    }

    /// Like [`Core::start`] with no sync backend, but names the **addons** to install on first
    /// launch (when the data directory has no **addon** rows at all). Tests use it to stay
    /// offline.
    pub fn start_with_defaults(
        data_dir: PathBuf,
        on_change: impl Fn() + Send + Sync + 'static,
        default_addon_urls: Vec<String>,
    ) -> Core {
        Core::start_with_options(data_dir, None, on_change, default_addon_urls)
    }

    /// Takes both the sync backend and the **addons** to install when an **account** has none.
    /// With a backend, that install happens after sign-in. Tests use it to stay offline.
    pub fn start_with_options(
        data_dir: PathBuf,
        backend: Option<BackendConfig>,
        on_change: impl Fn() + Send + Sync + 'static,
        default_addon_urls: Vec<String>,
    ) -> Core {
        // Set before the thread starts, so the UI never draws a moment of the wrong screen.
        let session = match backend {
            Some(_) => Session::Working,
            None => Session::NotConfigured,
        };
        let initial = State {
            session,
            ..State::default()
        };
        let state = Arc::new(RwLock::new(Arc::new(initial.clone())));
        let (commands, inbox) = mpsc::unbounded_channel();
        let (shutdown, shutdown_signal) = oneshot::channel();
        let posters = Arc::new(posters::PosterCache::default());

        let app = app::App {
            data_dir,
            backend,
            on_change: Arc::new(on_change),
            default_addon_urls,
            initial,
            state: state.clone(),
            posters: posters.clone(),
            sender: commands.clone(),
            inbox,
            shutdown: shutdown_signal,
        };
        let thread = std::thread::Builder::new()
            .name("streem-core".into())
            .spawn(move || {
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("the background runtime can start")
                    .block_on(app.run());
            })
            .expect("the background thread can start");

        Core {
            commands,
            state,
            posters,
            shutdown: Some(shutdown),
            thread: Some(thread),
        }
    }

    /// Queues a command. Never blocks.
    pub fn send(&self, command: Command) {
        // Fails only when the background thread has already stopped.
        let _ = self.commands.send(app::Message::Command(command));
    }

    /// Returns the decoded poster if it is ready. On the first call for a URL it starts
    /// loading in the background and returns `None`; `on_change` fires when it is ready.
    /// Never waits on the network or the disk.
    pub fn poster(&self, url: &str) -> Option<Arc<Poster>> {
        let (poster, start_loading) = self.posters.lookup(url);
        if start_loading {
            let _ = self
                .commands
                .send(app::Message::LoadPoster(url.to_string()));
        }
        poster
    }

    /// The latest published state. Never waits on the network or the disk.
    pub fn state(&self) -> Arc<State> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

impl Drop for Core {
    fn drop(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}
