//! The single task that owns the mutable [`State`].
//!
//! It never waits on the network or the disk. It spawns that work and gets the result back
//! as a [`Message`]. All disk work goes through one worker, so results arrive in the order the
//! writes were made.

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, oneshot};

use crate::addon::client::{
    ResolvedAddon, fetch_catalog, fetch_manifest, fetch_meta, fetch_streams, fetch_subtitles,
    http_client, normalize_url, parse_manifest,
};
use crate::addon::types::{
    Manifest, ManifestCatalog, Meta, MetaPreview, Stream, StreamSource, is_http,
};
use crate::addon::url::{has_placeholder, templatize};
use crate::backend::BackendConfig;
use crate::backend::auth::{self, Account, Auth, TokenError};
use crate::backend::realtime::{Heard, Link, Timing};
use crate::backend::rest::Rest;
use crate::backend::sync;
use crate::history;
use crate::library;
use crate::party::{self, Action, JoinPoll, Party, PartyInfo};
use crate::playback::{self, Links, Reported};
use crate::posters::{self, Poster, PosterCache};
use crate::profiles;
use crate::settings::{self, OverrideSetting, Settings};
use crate::store::{Store, StoreError, StoredAddon};
use crate::{
    CatalogRow, Command, ContinueItem, Details, InstalledAddon, LibraryItem, Load, Notice,
    Playback, Profile, Search, Session, State, StreamGroup, StreamItem, StreamList, SubtitleTrack,
};

/// Position-only reports from the player are published at most this often.
const POSITION_PUBLISH_INTERVAL: Duration = Duration::from_secs(1);
/// How long to wait before trying a refresh again after the server could not be reached.
const REFRESH_RETRY: Duration = Duration::from_secs(30);
/// A sync pass runs this long after the first of a few local changes.
const SYNC_DEBOUNCE: Duration = Duration::from_secs(1);
/// A sync pass runs this often, to hear about changes made on other devices.
const SYNC_INTERVAL: Duration = Duration::from_secs(20);

/// What the task receives: the UI's commands, and results of work it started.
pub(crate) enum Message {
    Command(Command),
    /// The install started with this id finished downloading: the valid manifest text, or text
    /// for a [`Notice`].
    Fetched(u64, Result<String, String>),
    /// A disk job finished. The error is text for a [`Notice`].
    Stored(Result<StoreOutput, String>),
    /// A position held back by `POSITION_PUBLISH_INTERVAL` may now be published. Sent by the
    /// task's own timer, not by the UI.
    PublishHeldBack,
    /// The UI asked for a poster it has not asked for before.
    LoadPoster(String),
    /// A poster finished loading, or could not be.
    PosterLoaded(String, Result<Poster, String>),
    /// A home or search row finished loading. Ignored when `generation` is not the latest one
    /// for that list, which means its rows were rebuilt (or the search was cleared) since the
    /// request was made.
    Catalog {
        list: RowList,
        generation: u64,
        row: usize,
        result: Result<Vec<MetaPreview>, String>,
    },
    /// The details of a title finished loading. Ignored when `generation` is not the latest one,
    /// which means the title was closed or another one was opened since the request was made.
    Meta {
        generation: u64,
        result: Result<Meta, String>,
    },
    /// One **addon** answered a stream request. Ignored when `generation` is not the latest
    /// one, which means other streams were asked for, or the title was closed, since then.
    Streams {
        generation: u64,
        addon_url: String,
        result: Result<Vec<Stream>, String>,
    },
    /// One **addon** answered a subtitles request with these tracks. A failing **addon** sends
    /// nothing. Ignored when `generation` is not the latest one, which means another stream
    /// started since the request was made, and also when nothing is playing any more.
    Subtitles {
        generation: u64,
        tracks: Vec<SubtitleTrack>,
    },
    /// The sync backend answered. Ignored when `generation` is not the latest one, which means
    /// the person signed in, up or out since the request was made.
    Auth {
        generation: u64,
        event: AuthEvent,
    },
    /// A sync pass is due: its timer ran out. Sent by the task's own timers, not by the UI.
    SyncDue,
    /// The devices in the channel changed: everything they announce, this device's own
    /// included, or nothing when the channel cannot be reached. Ignored when `generation` is not
    /// the latest connection's.
    Presence {
        generation: u64,
        devices: Vec<serde_json::Value>,
    },
    /// One **addon** answered the request for the file of the **watch party** being joined.
    /// Ignored when `token` is not the join in progress.
    JoinStreams {
        token: u64,
        result: Result<Vec<Stream>, String>,
    },
    /// Another device said where it is in its **watch party**. Ignored when `generation` is not
    /// the latest connection's.
    Beacon {
        generation: u64,
        beacon: serde_json::Value,
    },
    /// Another device paused, played or sought in its **watch party**. Ignored when
    /// `generation` is not the latest connection's.
    Control {
        generation: u64,
        control: serde_json::Value,
    },
    /// The **watch party** has something to do by itself: a beacon to send, or a join that has
    /// waited long enough. Sent by the task's own timer.
    PartyDue,
    /// A sync pass finished. Its result is ignored when `generation` is not the latest one of
    /// the sign-in state, which means the person signed in, up or out since it started.
    Synced {
        generation: u64,
        /// Whether the backend could be reached, if the pass found out.
        offline: Option<bool>,
        /// The synced tables whose local rows the pull changed.
        changed: Vec<&'static str>,
        /// The synced tables that were pushed and pulled without a failure.
        pulled: Vec<&'static str>,
    },
}

/// What came of a request to the sync backend's Auth API.
pub(crate) enum AuthEvent {
    /// Signed in or up, or, when `restored`, found in `session.json` at startup.
    SignedIn {
        account: Account,
        restored: bool,
    },
    /// No `session.json` at startup.
    NoSession,
    /// Signing in or up failed. Text for the person.
    Failed(String),
    SignedOut,
    /// A refresh of the access token finished.
    Refreshed(Result<(), TokenError>),
}

/// Which rows a [`Message::Catalog`] belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RowList {
    Home,
    Search,
}

/// What a disk job read back after its write.
pub(crate) enum StoreOutput {
    /// After loading at startup, installing or removing an **addon**.
    Addons(AddonList),
    /// After loading a **profile**'s library, adding to or removing from it. `written`: a row
    /// was changed, so sync has something to send.
    Library {
        profile: String,
        items: Vec<LibraryItem>,
        written: bool,
    },
    /// After loading a **profile**'s history, saving progress or dismissing: every saved video
    /// of it. `written` is as for `Library`.
    History {
        profile: String,
        rows: Vec<ContinueItem>,
        written: bool,
    },
    /// After loading at startup.
    SettingsLoaded(Settings),
    /// After a pull changed the settings: what the store holds now.
    SettingsPulled(Settings),
    /// After saving a setting. `State` already shows it.
    SettingsSaved,
    /// Every later job reads and writes the rows of the **account** signed in. On an error
    /// (text for the person) they still read and write the **account**'s before.
    AccountSwitched(Result<(), String>),
    /// After loading at startup, or any change to a **profile**.
    Profiles(Vec<Profile>),
}

/// The **addon** list as saved, after a disk job.
pub(crate) struct AddonList {
    /// `skipped_reason` is not set yet; the task sets it from its own settings.
    addons: Vec<InstalledAddon>,
    /// Set by every load: at startup, or after a pull changed the **addons**. Not set after an
    /// install or a removal.
    loaded: bool,
    /// The catalogs the home screen can show, from the saved manifests.
    catalogs: Vec<CatalogSource>,
    /// The catalogs a search asks, from the saved manifests.
    search_catalogs: Vec<CatalogSource>,
    /// The saved manifests, by **addon** URL, in **addon** order. Used to pick who answers a
    /// meta request. An **addon** whose manifest was never fetched is not here.
    manifests: Vec<(String, Manifest)>,
    /// Set by a load that was asked to look: the data directory has no **addon** rows at all,
    /// removed ones included.
    first_launch: bool,
}

/// A catalog that gets a row on the home or search screen, with the **addon** that offers it.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CatalogSource {
    addon_url: String,
    addon_name: String,
    catalog: ManifestCatalog,
}

enum StoreJob {
    /// Reads the **addons**. With `check_first_launch` it also finds out whether there are no
    /// **addon** rows at all.
    Load {
        check_first_launch: bool,
    },
    /// An empty manifest saves an **addon** whose manifest cannot be fetched until a
    /// Real-Debrid key is saved.
    Upsert {
        url: String,
        manifest_json: String,
    },
    Remove {
        url: String,
    },
    /// Reads and writes the library of this **profile**.
    Library {
        profile: String,
        job: LibraryJob,
    },
    /// Reads and writes the watch history of this **profile**.
    History {
        profile: String,
        job: HistoryJob,
    },
    Settings(SettingsJob),
    Profile(ProfileJob),
    /// Reads and writes this **account**'s rows from now on, after deleting every row of
    /// another one.
    SwitchAccount {
        account_id: String,
    },
}

enum LibraryJob {
    Load,
    Add(LibraryItem),
    Remove { meta_id: String },
}

enum HistoryJob {
    Load,
    Save(ContinueItem),
    Dismiss { meta_id: String },
}

enum ProfileJob {
    Load,
    Create {
        id: String,
        name: String,
    },
    Rename {
        id: String,
        name: String,
    },
    Delete {
        id: String,
    },
    SetOverride {
        id: String,
        setting: OverrideSetting,
        value: Option<String>,
    },
}

enum SettingsJob {
    Load,
    /// Like `Load`, after a pull: it replaces the settings in `State` whatever was set before.
    Reload,
    SaveRealDebridKey(Option<String>),
    SaveLanguages {
        audio: Option<String>,
        subtitle: Option<String>,
    },
}

pub(crate) struct App {
    pub(crate) data_dir: PathBuf,
    /// `None`: no one signs in, and the rows stored for no **account** are used.
    pub(crate) backend: Option<BackendConfig>,
    pub(crate) on_change: Arc<dyn Fn() + Send + Sync>,
    pub(crate) default_addon_urls: Vec<String>,
    /// The state already published when the task starts.
    pub(crate) initial: State,
    pub(crate) state: Arc<RwLock<Arc<State>>>,
    pub(crate) posters: Arc<PosterCache>,
    pub(crate) sender: mpsc::UnboundedSender<Message>,
    pub(crate) inbox: mpsc::UnboundedReceiver<Message>,
    pub(crate) shutdown: oneshot::Receiver<()>,
}

impl App {
    pub(crate) async fn run(mut self) {
        let (jobs, job_inbox) = mpsc::unbounded_channel();
        let store = open_store(self.data_dir.clone()).await;
        let worker = tokio::spawn(store_worker(store.clone(), job_inbox, self.sender.clone()));
        let client = http_client();
        // Made once and kept; a device whose storage cannot be opened is a new one each run.
        let device_id = match &store {
            Ok(store) => {
                let store = store.clone();
                tokio::task::spawn_blocking(move || store.device_id())
                    .await
                    .ok()
                    .and_then(Result::ok)
            }
            Err(_) => None,
        }
        .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let config = self.backend.take();
        let realtime = config.clone();
        let auth = config
            .clone()
            .map(|config| Arc::new(Auth::new(client.clone(), config, &self.data_dir)));
        let rest = config
            .zip(auth.clone())
            .map(|(config, auth)| Arc::new(Rest::new(client.clone(), config, auth)));
        // Which sign-in, sign-up or sign-out the running Auth requests belong to.
        let mut auth_generation = 0;
        // **Account** switches queued on the disk worker and not finished yet. Until they are,
        // what the worker reads back belongs to an **account** that is no longer signed in.
        let mut switches_pending = 0;
        // The **account** signed in, once its rows are open on the disk worker.
        let mut current_account: Option<String> = None;
        // A sync pass is running, and must finish before the next one starts.
        let mut sync_running = false;
        // A pass is wanted as soon as none is running.
        let mut sync_wanted = false;
        // When the pass that follows local changes is due.
        let mut sync_at: Option<Instant> = None;
        let mut sync_interval =
            tokio::time::interval_at(tokio::time::Instant::now() + SYNC_INTERVAL, SYNC_INTERVAL);
        sync_interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        match &auth {
            // With no sync backend there is nothing to pull, so the startup load looks.
            None => load_account(&jobs, true),
            Some(auth) => {
                let auth = auth.clone();
                spawn_auth(&self.sender, auth_generation, async move {
                    match auth.restore().await {
                        Some(account) => AuthEvent::SignedIn {
                            account,
                            restored: true,
                        },
                        None => AuthEvent::NoSession,
                    }
                });
            }
        }

        let mut state = self.initial.clone();
        let mut published = Arc::new(state.clone());
        let mut next_notice_id = 1;
        // Installs still downloading, by id, with the **addon** URL. Removing it cancels them.
        let mut downloading: HashMap<u64, String> = HashMap::new();
        // The ids in `downloading` that refresh an installed **addon**'s manifest. One whose
        // **addon** is removed on another device is dropped, so it cannot bring the **addon** back.
        let mut refreshes: HashSet<u64> = HashSet::new();
        let mut next_download_id = 1;
        // What the home rows were built from, and which build the running fetches belong to.
        let mut catalogs: Vec<CatalogSource> = Vec::new();
        let mut home_generation = 0;
        // The same for the search rows.
        let mut search_catalogs: Vec<CatalogSource> = Vec::new();
        let mut search_generation = 0;
        // The manifests of the installed **addons**, and which open title the running fetch
        // belongs to.
        let mut manifests: Vec<(String, Manifest)> = Vec::new();
        let mut details_generation = 0;
        // The **addon** URL of each stream group, in the same order as the groups, and which
        // stream request the running fetches belong to.
        let mut stream_addon_urls: Vec<String> = Vec::new();
        let mut streams_generation = 0;
        // The links of the streams in those groups. The UI never sees them.
        let mut stream_links: Links = Vec::new();
        // Which playback the running subtitles fetches belong to. Grows with every stream
        // that starts playing.
        let mut playback_generation = 0;
        // When a report from the player was last published, for `POSITION_PUBLISH_INTERVAL`.
        let mut last_report_published: Option<Instant> = None;
        // When a held-back position must be published, if the player sends nothing before then.
        let mut held_back_until: Option<Instant> = None;
        // Every saved video, finished ones included: what `Play` resumes from.
        let mut saved_progress: Vec<ContinueItem> = Vec::new();
        // When progress was last saved, for `history::save_due`.
        let mut last_saved: Option<Instant> = None;
        // The person changed the key, or the languages, before the startup load finished;
        // the saved value it brings is then older and is not used.
        let mut key_set = false;
        let mut languages_set = false;
        // The **addons** of the **account** signed in were pulled once.
        let mut addons_pulled = false;
        // The **watch party** rules, and the websocket to the other devices of the **account**
        // with the **account** it is open for. Kept while someone is signed in and a **profile**
        // is in use.
        let mut party = Party::new(device_id.clone());
        let mut link: Option<(String, Link)> = None;
        let mut link_generation = 0;

        loop {
            // The future is built even when the branch is off, so it needs some instant.
            let deadline = held_back_until.unwrap_or_else(Instant::now);
            let sync_deadline = sync_at.unwrap_or_else(Instant::now);
            let party_wake = party.next_wake();
            let party_deadline = party_wake.unwrap_or_else(Instant::now);
            let message = tokio::select! {
                message = self.inbox.recv() => message,
                () = tokio::time::sleep_until(deadline.into()), if held_back_until.is_some() => {
                    Some(Message::PublishHeldBack)
                }
                () = tokio::time::sleep_until(sync_deadline.into()), if sync_at.is_some() => {
                    Some(Message::SyncDue)
                }
                _ = sync_interval.tick(), if rest.is_some() => Some(Message::SyncDue),
                () = tokio::time::sleep_until(party_deadline.into()), if party_wake.is_some() => {
                    Some(Message::PartyDue)
                }
                _ = &mut self.shutdown => None,
            };
            let Some(message) = message else { break };

            // With a sync backend, nothing touches an **account**'s data unless someone is
            // signed in to it. A command right after sign-in is fine: its disk job queues
            // behind the switch. What the disk worker reads back before the switch is done
            // belongs to an **account** that is no longer signed in, and is dropped.
            let signed_in = auth.is_none() || matches!(state.session, Session::SignedIn { .. });
            match &message {
                Message::Command(command) if !signed_in && needs_account(command) => continue,
                Message::Stored(Ok(output))
                    if (!signed_in || switches_pending > 0) && is_account_data(output) =>
                {
                    continue;
                }
                _ => {}
            }

            let profile_before = state.active_profile.clone();
            let mut to_install = Vec::new();
            // The data of the **account** signed in until now is emptied from `State`.
            let mut forget_account = false;
            // Someone signed in to this **account**: its rows are loaded.
            let mut open_account = None;
            // Installed **addons** whose manifest is fetched again, by stored URL.
            let mut to_refresh = Vec::new();
            // A Real-Debrid key was saved: whether it differs from the one before.
            let mut key_saved = None;
            // The startup load of the settings is no change of key: nothing is fetched for it.
            let mut settings_loaded = false;
            // The startup load finished.
            let mut first_load = false;
            let mut reload_home = false;
            // Set when the state changed only by a position nobody needs to hear about yet.
            let mut hold_back = false;
            match message {
                Message::PublishHeldBack => last_report_published = Some(Instant::now()),
                Message::Command(Command::InstallAddon { url }) => to_install.push(url),
                Message::Command(Command::LoadHome) => reload_home = true,
                Message::LoadPoster(url) => {
                    spawn_poster(&client, &self.data_dir, self.sender.clone(), url);
                }
                Message::PosterLoaded(url, result) => {
                    self.posters.finish(url, result);
                    // Posters are not part of `State`, so the UI is told directly.
                    (self.on_change)();
                }
                Message::Catalog {
                    list,
                    generation,
                    row,
                    result,
                } => {
                    let rows = match list {
                        RowList::Home if generation == home_generation => Some(&mut state.home),
                        RowList::Search if generation == search_generation => {
                            state.search.as_mut().map(|search| &mut search.rows)
                        }
                        _ => None,
                    };
                    if let Some(row) = rows.and_then(|rows| rows.get_mut(row)) {
                        row.items = match result {
                            Ok(items) => Load::Ready(items),
                            Err(text) => Load::Failed(text),
                        };
                    }
                }
                Message::Command(Command::Search { query }) => {
                    search_generation += 1;
                    let query = query.trim();
                    state.search = (!query.is_empty()).then(|| Search {
                        query: query.to_string(),
                        rows: start_rows(
                            &client,
                            &self.sender,
                            &search_catalogs,
                            &state.settings,
                            Some(query),
                            RowList::Search,
                            search_generation,
                        ),
                    });
                }
                Message::Command(Command::ClearSearch) => {
                    search_generation += 1;
                    state.search = None;
                }
                Message::Command(Command::OpenTitle { meta_type, meta_id }) => {
                    details_generation += 1;
                    streams_generation += 1;
                    stream_addon_urls.clear();
                    stream_links.clear();
                    let meta = start_meta(
                        &client,
                        &self.sender,
                        &manifests,
                        &state.settings,
                        &meta_type,
                        &meta_id,
                        details_generation,
                    );
                    state.details = Some(Details {
                        meta_type,
                        meta_id,
                        meta,
                        streams: None,
                        in_library: false,
                    });
                    library::mark_details(&mut state);
                }
                Message::Command(Command::CloseTitle) => {
                    details_generation += 1;
                    streams_generation += 1;
                    stream_addon_urls.clear();
                    stream_links.clear();
                    state.details = None;
                    save_playing(&jobs, &state);
                    playback::stop(&mut state);
                }
                Message::Command(Command::LoadStreams { video_id }) => {
                    if let Some(details) = state.details.as_mut() {
                        streams_generation += 1;
                        let (sources, list) = start_streams(
                            &client,
                            &self.sender,
                            &manifests,
                            &state.settings,
                            &details.meta_type,
                            video_id,
                            streams_generation,
                        );
                        stream_addon_urls = sources;
                        stream_links = list.groups.iter().map(|_| Vec::new()).collect();
                        details.streams = Some(list);
                    }
                }
                Message::Command(Command::Play {
                    addon_id,
                    stream_index,
                }) => {
                    let leaving = state.playback.as_ref().and_then(history::progress);
                    if playback::play(&mut state, &stream_links, &addon_id, stream_index) {
                        save_progress(&jobs, state.active_profile.as_deref(), leaving);
                        last_saved = None;
                        playback_generation += 1;
                        let resume = state.playback.as_ref().and_then(|playback| {
                            history::resume_at(&saved_progress, &playback.video_id)
                        });
                        if let Some(position_secs) = resume {
                            playback::seek(&mut state, position_secs);
                        }
                        if let Some(playback) = &state.playback {
                            start_subtitles(
                                &client,
                                &self.sender,
                                &manifests,
                                &state.settings,
                                playback,
                                playback_generation,
                            );
                        }
                    }
                }
                Message::Subtitles { generation, tracks } => {
                    if generation == playback_generation {
                        playback::add_subtitles(&mut state, tracks);
                    }
                }
                Message::Command(Command::StartParty) => party.start(&state, playback_generation),
                Message::Command(Command::LeaveParty) => party.leave(),
                Message::Command(Command::JoinParty { party_id }) => {
                    if let Some((token, info)) =
                        party.begin_join(&state, &party_id, playback_generation)
                    {
                        let started = start_join(
                            &client,
                            &self.sender,
                            &manifests,
                            &state.settings,
                            &info,
                            token,
                        );
                        if let Err(text) = started {
                            party.abort_join();
                            state.notice = Some(notice(&mut next_notice_id, text.to_string()));
                        }
                    }
                }
                Message::JoinStreams { token, result } => {
                    if party.is_joining(token) {
                        let found = result.ok().and_then(|streams| {
                            let (name, filename) = party.joining_file()?;
                            let items: Vec<StreamItem> =
                                streams.iter().cloned().map(stream_item).collect();
                            let index = party::pick_stream(&items, filename.as_deref(), &name)?;
                            stream_link(&streams[index])
                        });
                        match found {
                            Some(url) => party.found(token, url, Instant::now()),
                            None => {
                                party.abort_join();
                                let text = party::NO_MATCH.to_string();
                                state.notice = Some(notice(&mut next_notice_id, text));
                            }
                        }
                    }
                }
                Message::Beacon { generation, beacon } => {
                    if generation == link_generation {
                        let now = Instant::now();
                        party.hear(beacon, now);
                        party.catch_up(&mut state, now);
                    }
                }
                Message::Control {
                    generation,
                    control,
                } => {
                    if generation == link_generation {
                        party.hear_control(&mut state, control, Instant::now());
                    }
                }
                Message::PartyDue => {}
                Message::Presence {
                    generation,
                    devices,
                } => {
                    if generation == link_generation {
                        party.snapshot(devices);
                    }
                }
                Message::Command(Command::SetPaused(paused)) => {
                    playback::set_paused(&mut state, paused);
                    let action = if paused { Action::Pause } else { Action::Play };
                    if let Some(control) = party.sent(&state, action, Instant::now())
                        && let Some((_, link)) = &link
                    {
                        link.broadcast("control", control);
                    }
                }
                Message::Command(Command::Seek { position_secs }) => {
                    playback::seek(&mut state, position_secs);
                    // `seek` ignores NaN, so nothing moved and there is nothing to tell.
                    if !position_secs.is_nan()
                        && let Some(control) = party.sent(&state, Action::Seek, Instant::now())
                        && let Some((_, link)) = &link
                    {
                        link.broadcast("control", control);
                    }
                }
                Message::Command(Command::StopPlayback) => {
                    save_playing(&jobs, &state);
                    playback::stop(&mut state);
                }
                Message::Command(Command::ReportPlayback(report)) => {
                    // The report clears what plays when the video ended or failed.
                    let last = if report.ended {
                        state.playback.as_ref().and_then(history::ended)
                    } else if report.failed.is_some() {
                        state.playback.as_ref().and_then(history::progress)
                    } else {
                        None
                    };
                    save_progress(&jobs, state.active_profile.as_deref(), last);
                    let reported = playback::report(&mut state, report);
                    party.catch_up(&mut state, Instant::now());
                    if matches!(reported, Reported::PositionOnly | Reported::Changed) {
                        let now = Instant::now();
                        if let Some(item) = state.playback.as_ref().and_then(history::progress)
                            && history::save_due(last_saved, now)
                        {
                            last_saved = Some(now);
                            save_progress(&jobs, state.active_profile.as_deref(), Some(item));
                        }
                    }
                    match reported {
                        Reported::Ignored => {}
                        Reported::Failed => {
                            let text = playback::FAILED_NOTICE.to_string();
                            state.notice = Some(notice(&mut next_notice_id, text));
                            last_report_published = Some(Instant::now());
                        }
                        Reported::Changed => last_report_published = Some(Instant::now()),
                        Reported::PositionOnly => {
                            let recent = last_report_published
                                .filter(|at| at.elapsed() < POSITION_PUBLISH_INTERVAL);
                            if let Some(at) = recent {
                                hold_back = true;
                                held_back_until = Some(at + POSITION_PUBLISH_INTERVAL);
                            } else {
                                last_report_published = Some(Instant::now());
                            }
                        }
                    }
                }
                Message::Streams {
                    generation,
                    addon_url,
                    result,
                } => {
                    if generation == streams_generation
                        && let Some(list) = state
                            .details
                            .as_mut()
                            .and_then(|details| details.streams.as_mut())
                        && let Some(index) =
                            stream_addon_urls.iter().position(|url| *url == addon_url)
                    {
                        match result {
                            Ok(streams) if streams.is_empty() => {
                                list.groups.remove(index);
                                stream_addon_urls.remove(index);
                                stream_links.remove(index);
                            }
                            Ok(streams) => {
                                stream_links[index] = streams.iter().map(stream_link).collect();
                                list.groups[index].streams =
                                    Load::Ready(streams.into_iter().map(stream_item).collect());
                            }
                            Err(text) => list.groups[index].streams = Load::Failed(text),
                        }
                    }
                }
                Message::Meta { generation, result } => {
                    if generation == details_generation
                        && let Some(details) = state.details.as_mut()
                    {
                        details.meta = match result {
                            Ok(meta) => Load::Ready(meta),
                            Err(text) => Load::Failed(text),
                        };
                    }
                }
                Message::Command(Command::RemoveAddon { url }) => {
                    downloading.retain(|_, downloading_url| *downloading_url != url);
                    let _ = jobs.send(StoreJob::Remove { url });
                }
                Message::Command(Command::DismissNotice) => state.notice = None,
                Message::Command(Command::CreateProfile { name }) => {
                    match profiles::clean_name(&name) {
                        Some(name) => {
                            let id = uuid::Uuid::new_v4().to_string();
                            let _ = jobs.send(StoreJob::Profile(ProfileJob::Create { id, name }));
                            sync_at.get_or_insert(Instant::now() + SYNC_DEBOUNCE);
                        }
                        None => {
                            let text = profiles::NAME_NOTICE.to_string();
                            state.notice = Some(notice(&mut next_notice_id, text));
                        }
                    }
                }
                Message::Command(Command::RenameProfile { id, name }) => {
                    match profiles::clean_name(&name) {
                        Some(name) => {
                            let _ = jobs.send(StoreJob::Profile(ProfileJob::Rename { id, name }));
                            sync_at.get_or_insert(Instant::now() + SYNC_DEBOUNCE);
                        }
                        None => {
                            let text = profiles::NAME_NOTICE.to_string();
                            state.notice = Some(notice(&mut next_notice_id, text));
                        }
                    }
                }
                Message::Command(Command::DeleteProfile { id }) => {
                    let _ = jobs.send(StoreJob::Profile(ProfileJob::Delete { id }));
                    sync_at.get_or_insert(Instant::now() + SYNC_DEBOUNCE);
                }
                Message::Command(Command::SelectProfile { id }) => profiles::select(&mut state, id),
                Message::Command(Command::SwitchProfile) => state.active_profile = None,
                // Changes in `State` at once, like a settings command; the save follows.
                Message::Command(Command::SetOverride {
                    profile_id,
                    setting,
                    value,
                }) => {
                    let value = settings::non_blank(value);
                    if let Some(profile) = state.profiles.iter_mut().find(|p| p.id == profile_id) {
                        profile.overrides.set(setting, value.clone());
                        let id = profile_id;
                        let _ = jobs.send(StoreJob::Profile(ProfileJob::SetOverride {
                            id,
                            setting,
                            value,
                        }));
                        sync_at.get_or_insert(Instant::now() + SYNC_DEBOUNCE);
                    }
                }
                Message::Stored(Ok(StoreOutput::Profiles(list))) => {
                    profiles::replace(&mut state, list);
                }
                Message::Command(Command::SyncNow) | Message::SyncDue => {
                    sync_at = None;
                    sync_wanted = true;
                }
                Message::Synced {
                    generation,
                    offline,
                    changed,
                    pulled,
                } => {
                    sync_running = false;
                    if generation == auth_generation {
                        state.offline = offline.unwrap_or(state.offline);
                    }
                    // Even from a stale pass: its rows were written for the **account** still
                    // open, and the answer is dropped when no one is signed in.
                    if changed.contains(&"profiles") {
                        let _ = jobs.send(StoreJob::Profile(ProfileJob::Load));
                    }
                    // Rows of another **profile** load as the list already shown, which changes
                    // nothing.
                    if let Some(profile) = state.active_profile.clone() {
                        if changed.contains(&"library_items") {
                            let job = LibraryJob::Load;
                            let profile = profile.clone();
                            let _ = jobs.send(StoreJob::Library { profile, job });
                        }
                        if changed.contains(&"watch_progress") {
                            let job = HistoryJob::Load;
                            let _ = jobs.send(StoreJob::History { profile, job });
                        }
                    }
                    if changed.contains(&"account_settings") {
                        let _ = jobs.send(StoreJob::Settings(SettingsJob::Reload));
                    }
                    // The first pull of the **addons** of this **account** also finds out
                    // whether it has none at all, and so gets the default ones.
                    let first_pull = generation == auth_generation
                        && !addons_pulled
                        && pulled.contains(&"addons");
                    addons_pulled |= first_pull;
                    if first_pull || changed.contains(&"addons") {
                        let check_first_launch = first_pull;
                        let _ = jobs.send(StoreJob::Load { check_first_launch });
                    }
                }
                Message::Command(
                    command @ (Command::AddToLibrary | Command::RemoveFromLibrary { .. }),
                ) => {
                    if let Some(job) = library_job(&state, command) {
                        let _ = jobs.send(job);
                    }
                }
                Message::Command(Command::DismissContinue { meta_id }) => {
                    if let Some(profile) = state.active_profile.clone() {
                        let job = HistoryJob::Dismiss { meta_id };
                        let _ = jobs.send(StoreJob::History { profile, job });
                    }
                }
                Message::Stored(Ok(StoreOutput::History {
                    profile,
                    rows,
                    written,
                })) => {
                    // The **profile** may have changed since the job was queued.
                    if state.active_profile.as_deref() == Some(profile.as_str()) {
                        state.continue_watching = history::continue_list(&rows);
                        saved_progress = rows;
                    }
                    if written {
                        sync_at.get_or_insert(Instant::now() + SYNC_DEBOUNCE);
                    }
                }
                // A setting changes in `State` at once, so a command right after it, such as
                // an install, already uses it; the save follows on the disk worker.
                Message::Command(
                    command @ (Command::SetRealDebridKey(_) | Command::SetPlaybackLanguages { .. }),
                ) => {
                    let Some(job) = settings_job(command) else {
                        continue;
                    };
                    match &job {
                        SettingsJob::SaveRealDebridKey(key) => {
                            key_set = true;
                            state.account_settings.real_debrid_key = key.clone();
                            // Whether the key in force changed is found out below.
                            key_saved = Some(false);
                        }
                        SettingsJob::SaveLanguages { audio, subtitle } => {
                            languages_set = true;
                            state.account_settings.audio_lang = audio.clone();
                            state.account_settings.subtitle_lang = subtitle.clone();
                        }
                        SettingsJob::Load | SettingsJob::Reload => {}
                    }
                    let _ = jobs.send(StoreJob::Settings(job));
                }
                Message::Fetched(id, result) => {
                    refreshes.remove(&id);
                    // Not in the map: the **addon** was removed while it was downloading.
                    if let Some(url) = downloading.remove(&id) {
                        match result {
                            Ok(manifest_json) => {
                                let _ = jobs.send(StoreJob::Upsert { url, manifest_json });
                            }
                            Err(text) => {
                                state.notice = Some(notice(&mut next_notice_id, text));
                            }
                        }
                    }
                }
                Message::Stored(Ok(StoreOutput::Library {
                    profile,
                    items,
                    written,
                })) => {
                    if state.active_profile.as_deref() == Some(profile.as_str()) {
                        library::replace(&mut state, items);
                    }
                    if written {
                        sync_at.get_or_insert(Instant::now() + SYNC_DEBOUNCE);
                    }
                }
                Message::Stored(Ok(StoreOutput::SettingsLoaded(saved))) => {
                    // A setting changed before the startup load finished is newer.
                    if !key_set {
                        state.account_settings.real_debrid_key = saved.real_debrid_key;
                    }
                    if !languages_set {
                        state.account_settings.audio_lang = saved.audio_lang;
                        state.account_settings.subtitle_lang = saved.subtitle_lang;
                    }
                    settings_loaded = true;
                }
                Message::Stored(Ok(StoreOutput::SettingsPulled(saved))) => {
                    // shortcut: a change made between the pull and this answer is shown until the
                    // next restart as the pulled value, fix with a count of saves still queued
                    state.account_settings = saved;
                }
                Message::Stored(Ok(StoreOutput::SettingsSaved)) => {
                    sync_at.get_or_insert(Instant::now() + SYNC_DEBOUNCE);
                }
                Message::Stored(Ok(StoreOutput::AccountSwitched(switched))) => {
                    switches_pending -= 1;
                    if switched.is_ok() {
                        sync_wanted = true;
                    }
                    // Staying signed in would write rows for the **account** before, so the
                    // person is signed out with the reason. A later switch already queued
                    // replaces this one, so its failure no longer matters.
                    if let Err(error) = switched
                        && switches_pending == 0
                        && let Some(auth) = &auth
                    {
                        auth_generation += 1;
                        state.session = Session::Working;
                        forget_account = true;
                        let auth = auth.clone();
                        let text = format!("Could not open this account on this device: {error}");
                        spawn_auth(&self.sender, auth_generation, async move {
                            auth.sign_out().await;
                            AuthEvent::Failed(text)
                        });
                    }
                }
                Message::Command(
                    Command::SignUp {
                        ref email,
                        ref password,
                    }
                    | Command::SignIn {
                        ref email,
                        ref password,
                    },
                ) => {
                    if let Some(auth) = &auth
                        && matches!(state.session, Session::SignedOut { .. })
                    {
                        auth_generation += 1;
                        state.session = Session::Working;
                        let auth = auth.clone();
                        let email = email.trim().to_string();
                        let password = password.clone();
                        let sign_up = matches!(message, Message::Command(Command::SignUp { .. }));
                        spawn_auth(&self.sender, auth_generation, async move {
                            let result = if sign_up {
                                auth.sign_up(&email, &password).await
                            } else {
                                auth.sign_in(&email, &password).await
                            };
                            match result {
                                Ok(account) => AuthEvent::SignedIn {
                                    account,
                                    restored: false,
                                },
                                Err(text) => AuthEvent::Failed(text),
                            }
                        });
                    }
                }
                Message::Command(Command::SignOut) => {
                    if let Some(auth) = &auth
                        && matches!(state.session, Session::SignedIn { .. })
                    {
                        auth_generation += 1;
                        state.session = Session::Working;
                        forget_account = true;
                        let auth = auth.clone();
                        spawn_auth(&self.sender, auth_generation, async move {
                            auth.sign_out().await;
                            AuthEvent::SignedOut
                        });
                    }
                }
                Message::Auth { generation, event } if generation == auth_generation => {
                    match event {
                        AuthEvent::SignedIn { account, restored } => {
                            state.session = Session::SignedIn {
                                email: account.email,
                            };
                            forget_account = true;
                            open_account = Some(account.account_id);
                            if restored && let Some(auth) = &auth {
                                // Signed in at once; the refresh only finds out whether the
                                // server still accepts the session.
                                spawn_refresh(auth, &self.sender, generation, Duration::ZERO);
                            }
                        }
                        AuthEvent::NoSession | AuthEvent::SignedOut => {
                            state.session = Session::SignedOut { error: None };
                        }
                        AuthEvent::Failed(text) => {
                            state.session = Session::SignedOut { error: Some(text) };
                        }
                        AuthEvent::Refreshed(Ok(()))
                        | AuthEvent::Refreshed(Err(TokenError::SignedOut)) => {}
                        AuthEvent::Refreshed(Err(TokenError::Rejected)) => {
                            auth_generation += 1;
                            state.session = Session::SignedOut {
                                error: Some(auth::SIGN_IN_AGAIN.to_string()),
                            };
                            forget_account = true;
                        }
                        AuthEvent::Refreshed(Err(TokenError::Unavailable)) => {
                            // Stays signed in, and tries again later.
                            if let Some(auth) = &auth {
                                spawn_refresh(auth, &self.sender, generation, REFRESH_RETRY);
                            }
                        }
                    }
                }
                Message::Auth { .. } => {}
                Message::Stored(Ok(StoreOutput::Addons(output))) => {
                    state.addons = output.addons;
                    refreshes.retain(|id| {
                        let listed = downloading
                            .get(id)
                            .is_some_and(|url| state.addons.iter().any(|addon| addon.url == *url));
                        if !listed {
                            downloading.remove(id);
                        }
                        listed
                    });
                    mark_skipped(&mut state.addons, &state.settings);
                    first_load = output.loaded;
                    if !output.loaded {
                        // An install or a removal.
                        sync_at.get_or_insert(Instant::now() + SYNC_DEBOUNCE);
                    }
                    // Every **addon** job is a load, an install or a removal.
                    catalogs = output.catalogs;
                    search_catalogs = output.search_catalogs;
                    manifests = output.manifests;
                    reload_home = true;
                    if output.first_launch {
                        to_install.extend(self.default_addon_urls.iter().cloned());
                    }
                }
                Message::Stored(Err(text)) => {
                    state.notice = Some(notice(&mut next_notice_id, text));
                }
            }

            if forget_account {
                // Everything from the **account** signed in until now goes, and the answers
                // still on their way for it are dropped.
                state = State {
                    session: state.session.clone(),
                    notice: state.notice.clone(),
                    ..State::default()
                };
                downloading.clear();
                catalogs.clear();
                search_catalogs.clear();
                manifests.clear();
                stream_addon_urls.clear();
                stream_links.clear();
                home_generation += 1;
                search_generation += 1;
                details_generation += 1;
                streams_generation += 1;
                playback_generation += 1;
                saved_progress.clear();
                last_saved = None;
                held_back_until = None;
                key_set = false;
                languages_set = false;
            }
            // The settings in force follow the active **profile**, its **overrides** and the
            // **account**'s values, whichever of them just changed.
            let resolved = settings::resolve_settings(
                &state.account_settings,
                profiles::active_overrides(&state),
            );
            if resolved != state.settings {
                if resolved.key() != state.settings.key() && !settings_loaded {
                    key_saved = Some(true);
                }
                state.settings = resolved;
                mark_skipped(&mut state.addons, &state.settings);
            }
            if forget_account {
                current_account = None;
                addons_pulled = false;
                sync_wanted = false;
                sync_at = None;
            }
            if let Some(account_id) = open_account {
                current_account = Some(account_id.clone());
                switches_pending += 1;
                let _ = jobs.send(StoreJob::SwitchAccount { account_id });
                // Which **addons** the **account** has is known after the first pull.
                load_account(&jobs, false);
            }

            if state.active_profile != profile_before {
                // Another **profile** has other history and another library. What was shown
                // goes at once; the answers still on their way for the one before are dropped.
                // What plays belongs to the **profile** before: its position is saved there, and
                // it stops, so no later save lands in the history of the next one.
                save_progress(
                    &jobs,
                    profile_before.as_deref(),
                    state.playback.as_ref().and_then(history::progress),
                );
                playback::stop(&mut state);
                saved_progress.clear();
                last_saved = None;
                state.continue_watching.clear();
                library::replace(&mut state, Vec::new());
                if let Some(profile) = state.active_profile.clone() {
                    let load = StoreJob::Library {
                        profile: profile.clone(),
                        job: LibraryJob::Load,
                    };
                    let _ = jobs.send(load);
                    let job = HistoryJob::Load;
                    let _ = jobs.send(StoreJob::History { profile, job });
                }
            }

            // The **watch party** ends with what it was about, and the websocket follows who is
            // signed in and which **profile** is in use.
            party.follow(&state, playback_generation);
            match party.poll_join(Instant::now()) {
                JoinPoll::Waiting => {}
                JoinPoll::TimedOut => {
                    let text = party::NO_RESPONSE.to_string();
                    state.notice = Some(notice(&mut next_notice_id, text));
                }
                JoinPoll::Start(go) => {
                    // Like `Play`, except that the saved position is not used.
                    let leaving = state.playback.as_ref().and_then(history::progress);
                    save_progress(&jobs, state.active_profile.as_deref(), leaving);
                    last_saved = None;
                    playback_generation += 1;
                    playback::join(&mut state, &go.info, go.url, go.position_secs, go.paused);
                    if let Some(playing) = &state.playback {
                        let settings = &state.settings;
                        let generation = playback_generation;
                        start_subtitles(
                            &client,
                            &self.sender,
                            &manifests,
                            settings,
                            playing,
                            generation,
                        );
                    }
                    party.joined(go.info, playback_generation);
                }
            }
            let wanted = current_account
                .clone()
                .filter(|_| state.active_profile.is_some());
            if link.as_ref().map(|(account, _)| account) != wanted.as_ref() {
                if link.take().is_some() {
                    link_generation += 1;
                    party.snapshot(Vec::new());
                }
                if let (Some(account), Some(config), Some(auth), Some(own)) =
                    (wanted, &realtime, &auth, party.presence(&state))
                {
                    link_generation += 1;
                    let generation = link_generation;
                    let sender = self.sender.clone();
                    let auth = auth.clone();
                    let started = Link::start(
                        config,
                        &account,
                        &device_id,
                        party::announcement(&own),
                        Timing::LIVE,
                        move || {
                            let auth = auth.clone();
                            async move { auth.access_token().await.ok() }
                        },
                        move |heard| {
                            let _ = sender.send(match heard {
                                Heard::Devices(devices) => Message::Presence {
                                    generation,
                                    devices,
                                },
                                Heard::Beacon(beacon) => Message::Beacon { generation, beacon },
                                Heard::Control(control) => Message::Control {
                                    generation,
                                    control,
                                },
                            });
                        },
                    );
                    link = Some((account, started));
                }
            }
            if let (Some((_, link)), Some(own)) = (&link, party.presence(&state)) {
                link.announce(party::announcement(&own));
            }
            party.apply(&mut state);
            if let Some(beacon) = party.beacon(&state, Instant::now())
                && let Some((_, link)) = &link
            {
                link.broadcast("beacon", beacon);
            }

            if let Some(changed) = key_saved {
                mark_skipped(&mut state.addons, &state.settings);
                if changed {
                    // With a key, the **addons** that need one can answer now; without one
                    // they are skipped, and there is nothing to fetch.
                    reload_home = true;
                    let templated: Vec<String> = state
                        .addons
                        .iter()
                        .filter(|addon| has_placeholder(&addon.url))
                        .map(|addon| addon.url.clone())
                        .collect();
                    // A fetch still running used the key before; its answer is dropped.
                    downloading.retain(|_, url| !templated.contains(url));
                    to_refresh.extend(templated);
                }
            }
            if key_saved.is_some() || first_load {
                // Also a retry for an **addon** whose manifest could not be fetched before.
                to_refresh.extend(
                    state
                        .addons
                        .iter()
                        .filter(|addon| !manifests.iter().any(|(url, _)| *url == addon.url))
                        .map(|addon| addon.url.clone()),
                );
            }

            if reload_home {
                home_generation += 1;
                state.home = start_rows(
                    &client,
                    &self.sender,
                    &catalogs,
                    &state.settings,
                    None,
                    RowList::Home,
                    home_generation,
                );
            }

            for input in to_install {
                // First, so that no notice below can show the key.
                let input = templatize(&input, &state.settings);
                let url = match normalize_url(&input) {
                    Ok(url) => url,
                    Err(error) => {
                        let text = format!("Could not install {}: {error}", input.trim());
                        state.notice = Some(notice(&mut next_notice_id, text));
                        continue;
                    }
                };
                match ResolvedAddon::resolve(&url, &state.settings) {
                    Ok(addon) => {
                        let id = next_download_id;
                        next_download_id += 1;
                        downloading.insert(id, url.clone());
                        let sender = self.sender.clone();
                        spawn_download(&client, sender, id, addon, Fetch::Install, url);
                    }
                    // Listed and skipped until a key is saved, which fetches its manifest.
                    Err(_) if state.addons.iter().any(|addon| addon.url == url) => {}
                    Err(_) => {
                        let manifest_json = String::new();
                        let _ = jobs.send(StoreJob::Upsert { url, manifest_json });
                    }
                }
            }
            for url in to_refresh {
                if downloading
                    .values()
                    .any(|downloading_url| *downloading_url == url)
                {
                    continue;
                }
                if let Ok(addon) = ResolvedAddon::resolve(&url, &state.settings) {
                    let id = next_download_id;
                    next_download_id += 1;
                    downloading.insert(id, url.clone());
                    refreshes.insert(id);
                    let sender = self.sender.clone();
                    spawn_download(&client, sender, id, addon, Fetch::Refresh, url);
                }
            }
            if sync_wanted
                && !sync_running
                && switches_pending == 0
                && matches!(state.session, Session::SignedIn { .. })
                && let (Some(rest), Ok(store), Some(account_id)) = (&rest, &store, &current_account)
            {
                sync_wanted = false;
                sync_running = true;
                spawn_sync(rest, store, account_id, &self.sender, auth_generation);
            }
            if !hold_back {
                // Whatever was held back goes out now with the rest of the state.
                held_back_until = None;
            }
            if !hold_back && *published != state {
                published = Arc::new(state.clone());
                *self
                    .state
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = published.clone();
                (self.on_change)();
            }
        }

        // Shutting down. Keep what the person already asked for: removals, library changes and
        // downloaded manifests still waiting in the inbox become disk jobs, then wait for the
        // disk worker to finish every queued job. Downloads still in progress are given up.
        while let Ok(message) = self.inbox.try_recv() {
            match message {
                // The last positions the player sent are saved with what was playing.
                Message::Command(Command::ReportPlayback(report)) => {
                    playback::report(&mut state, report);
                }
                Message::Command(
                    command @ (Command::AddToLibrary | Command::RemoveFromLibrary { .. }),
                ) => {
                    if let Some(job) = library_job(&state, command) {
                        let _ = jobs.send(job);
                    }
                }
                Message::Command(Command::RemoveAddon { url }) => {
                    downloading.retain(|_, downloading_url| *downloading_url != url);
                    let _ = jobs.send(StoreJob::Remove { url });
                }
                Message::Fetched(id, Ok(manifest_json)) => {
                    if let Some(url) = downloading.remove(&id) {
                        let _ = jobs.send(StoreJob::Upsert { url, manifest_json });
                    }
                }
                Message::Command(command) => {
                    if let Some(job) = settings_job(command) {
                        let _ = jobs.send(StoreJob::Settings(job));
                    }
                }
                _ => {}
            }
        }
        save_playing(&jobs, &state);
        drop(jobs);
        let _ = worker.await;
    }
}

/// Queues the loads of the **account**'s settings, **addons** and library. Settings first, so
/// the **addons** are listed knowing which ones need a key. The **addon** load also finds out
/// whether the **account** has no **addon** rows at all, and so gets the default ones, when asked.
fn load_account(jobs: &mpsc::UnboundedSender<StoreJob>, check_first_launch: bool) {
    let _ = jobs.send(StoreJob::Settings(SettingsJob::Load));
    let _ = jobs.send(StoreJob::Load { check_first_launch });
    let _ = jobs.send(StoreJob::Profile(ProfileJob::Load));
}

/// Commands that read or change an **account**'s data, which need someone signed in.
fn needs_account(command: &Command) -> bool {
    !matches!(
        command,
        Command::SignUp { .. } | Command::SignIn { .. } | Command::SignOut | Command::DismissNotice
    )
}

/// What the disk worker read back for an **account**, as opposed to an answer about the
/// worker itself.
fn is_account_data(output: &StoreOutput) -> bool {
    !matches!(
        output,
        StoreOutput::AccountSwitched(_) | StoreOutput::SettingsSaved
    )
}

/// Runs a request to the sync backend's Auth API in the background, then reports back.
fn spawn_auth(
    sender: &mpsc::UnboundedSender<Message>,
    generation: u64,
    request: impl Future<Output = AuthEvent> + Send + 'static,
) {
    let sender = sender.clone();
    tokio::spawn(async move {
        let event = request.await;
        let _ = sender.send(Message::Auth { generation, event });
    });
}

/// Runs one sync pass in the background, then reports back.
fn spawn_sync(
    rest: &Arc<Rest>,
    store: &Store,
    account_id: &str,
    sender: &mpsc::UnboundedSender<Message>,
    generation: u64,
) {
    let rest = rest.clone();
    let store = store.clone();
    let account_id = account_id.to_string();
    let sender = sender.clone();
    tokio::spawn(async move {
        let outcome = sync::run_pass(&rest, &store, &account_id).await;
        if outcome.rejected {
            let event = AuthEvent::Refreshed(Err(TokenError::Rejected));
            let _ = sender.send(Message::Auth { generation, event });
        }
        let _ = sender.send(Message::Synced {
            generation,
            offline: outcome.offline,
            changed: outcome.changed,
            pulled: outcome.pulled,
        });
    });
}

/// Refreshes the access token after `delay`.
fn spawn_refresh(
    auth: &Arc<Auth>,
    sender: &mpsc::UnboundedSender<Message>,
    generation: u64,
    delay: Duration,
) {
    let auth = auth.clone();
    spawn_auth(sender, generation, async move {
        tokio::time::sleep(delay).await;
        AuthEvent::Refreshed(auth.access_token().await.map(drop))
    });
}

/// Saves how far the active **profile** got in a video, if there is anything to save and a
/// **profile** to save it for.
fn save_progress(
    jobs: &mpsc::UnboundedSender<StoreJob>,
    profile: Option<&str>,
    item: Option<ContinueItem>,
) {
    if let (Some(profile), Some(item)) = (profile, item) {
        let job = HistoryJob::Save(item);
        let _ = jobs.send(StoreJob::History {
            profile: profile.to_string(),
            job,
        });
    }
}

/// Saves how far the video playing now got.
fn save_playing(jobs: &mpsc::UnboundedSender<StoreJob>, state: &State) {
    let item = state.playback.as_ref().and_then(history::progress);
    save_progress(jobs, state.active_profile.as_deref(), item);
}

/// The disk job for a library command, or `None` when it is ignored: adding with no ready
/// details, or with no active **profile**. Shared by the main loop and the shutdown drain, so
/// both ignore the same commands.
fn library_job(state: &State, command: Command) -> Option<StoreJob> {
    let profile = state.active_profile.clone()?;
    let job = match command {
        Command::AddToLibrary => LibraryJob::Add(library::item_to_add(state)?),
        Command::RemoveFromLibrary { meta_id } => LibraryJob::Remove { meta_id },
        _ => return None,
    };
    Some(StoreJob::Library { profile, job })
}

/// The disk job that saves a settings command, with blank values made `None`. `None` for any
/// other command. Shared by the main loop and the shutdown drain.
fn settings_job(command: Command) -> Option<SettingsJob> {
    match command {
        Command::SetRealDebridKey(key) => {
            Some(SettingsJob::SaveRealDebridKey(settings::non_blank(key)))
        }
        Command::SetPlaybackLanguages { audio, subtitle } => Some(SettingsJob::SaveLanguages {
            audio: settings::non_blank(audio),
            subtitle: settings::non_blank(subtitle),
        }),
        _ => None,
    }
}

/// Sets each **addon**'s `skipped_reason`: whether its URL needs a key that is not saved.
fn mark_skipped(addons: &mut [InstalledAddon], settings: &Settings) {
    for addon in addons {
        addon.skipped_reason = ResolvedAddon::resolve(&addon.url, settings)
            .err()
            .map(|missing| missing.to_string());
    }
}

/// Why a manifest is downloaded, for the notice when it fails.
#[derive(Clone, Copy)]
enum Fetch {
    Install,
    /// An installed **addon**, after the Real-Debrid key changed or when its manifest was
    /// never fetched.
    Refresh,
}

impl Fetch {
    fn verb(self) -> &'static str {
        match self {
            Fetch::Install => "install",
            Fetch::Refresh => "refresh",
        }
    }
}

fn notice(next_id: &mut u64, text: String) -> Notice {
    let id = *next_id;
    *next_id += 1;
    Notice { id, text }
}

/// Downloads and checks the manifest in the background, then reports back. A failure says
/// "Could not {verb} {url}", where `url` is the stored one, never the resolved one.
fn spawn_download(
    client: &reqwest::Client,
    sender: mpsc::UnboundedSender<Message>,
    id: u64,
    addon: ResolvedAddon,
    fetch: Fetch,
    url: String,
) {
    let client = client.clone();
    tokio::spawn(async move {
        let result = fetch_manifest(&client, &addon)
            .await
            .map(|(_manifest, text)| text)
            .map_err(|error| format!("Could not {} {url}: {error}", fetch.verb()));
        let _ = sender.send(Message::Fetched(id, result));
    });
}

/// Builds a `Loading` row for each catalog and fetches them all at once: the catalog itself,
/// or with a `query` a search in it. Each row is answered on its own, so one failing **addon**
/// never touches the others. An **addon** that is skipped for want of a key gets no row.
fn start_rows(
    client: &reqwest::Client,
    sender: &mpsc::UnboundedSender<Message>,
    catalogs: &[CatalogSource],
    settings: &Settings,
    query: Option<&str>,
    list: RowList,
    generation: u64,
) -> Vec<CatalogRow> {
    let mut rows = Vec::with_capacity(catalogs.len());
    for source in catalogs {
        let Ok(addon) = ResolvedAddon::resolve(&source.addon_url, settings) else {
            continue;
        };
        let row = rows.len();
        rows.push(CatalogRow {
            addon_name: source.addon_name.clone(),
            catalog_name: source.catalog.display_name().to_string(),
            meta_type: source.catalog.kind.clone(),
            items: Load::Loading,
        });

        let client = client.clone();
        let sender = sender.clone();
        let catalog = source.catalog.clone();
        let query = query.map(str::to_string);
        tokio::spawn(async move {
            let result = fetch_catalog(
                &client,
                &addon,
                &catalog.kind,
                &catalog.id,
                query.as_deref(),
            )
            .await;
            let result = result.map_err(|error| error.to_string());
            let _ = sender.send(Message::Catalog {
                list,
                generation,
                row,
                result,
            });
        });
    }
    rows
}

/// Picks the **addon** to ask about a title: the first installed one that offers `meta` for
/// the type and id and is not skipped for want of a key. Fetches in the background and
/// returns `Loading`, or `Failed` when no **addon** matches.
fn start_meta(
    client: &reqwest::Client,
    sender: &mpsc::UnboundedSender<Message>,
    manifests: &[(String, Manifest)],
    settings: &Settings,
    meta_type: &str,
    meta_id: &str,
    generation: u64,
) -> Load<Meta> {
    let Some(addon) = manifests
        .iter()
        .filter(|(_, manifest)| manifest.offers("meta", meta_type, meta_id))
        .find_map(|(addon_url, _)| ResolvedAddon::resolve(addon_url, settings).ok())
    else {
        return Load::Failed(format!(
            "No installed addon can describe {meta_type} {meta_id}."
        ));
    };

    let client = client.clone();
    let sender = sender.clone();
    let meta_type = meta_type.to_string();
    let meta_id = meta_id.to_string();
    tokio::spawn(async move {
        let result = fetch_meta(&client, &addon, &meta_type, &meta_id).await;
        let result = result.map_err(|error| error.to_string());
        let _ = sender.send(Message::Meta { generation, result });
    });
    Load::Loading
}

/// Builds a `Loading` group for every installed **addon** that offers `stream` for the type and
/// video id, and fetches them all at once. Each group is answered on its own, so one failing
/// **addon** never touches the others. An **addon** that is skipped for want of a key gets no
/// group. Returns the stored **addon** URL of each group with the list.
fn start_streams(
    client: &reqwest::Client,
    sender: &mpsc::UnboundedSender<Message>,
    manifests: &[(String, Manifest)],
    settings: &Settings,
    meta_type: &str,
    video_id: String,
    generation: u64,
) -> (Vec<String>, StreamList) {
    let mut sources = Vec::new();
    let mut groups = Vec::new();
    for (addon_url, manifest) in manifests {
        if !manifest.offers("stream", meta_type, &video_id) {
            continue;
        }
        let Ok(addon) = ResolvedAddon::resolve(addon_url, settings) else {
            continue;
        };
        sources.push(addon_url.clone());
        groups.push(StreamGroup {
            addon_id: manifest.id.clone(),
            addon_name: manifest.name.clone(),
            streams: Load::Loading,
        });

        let client = client.clone();
        let sender = sender.clone();
        let addon_url = addon_url.clone();
        let meta_type = meta_type.to_string();
        let video_id = video_id.clone();
        tokio::spawn(async move {
            let result = fetch_streams(&client, &addon, &meta_type, &video_id).await;
            let result = result.map_err(|error| error.to_string());
            let _ = sender.send(Message::Streams {
                generation,
                addon_url,
                result,
            });
        });
    }
    (sources, StreamList { video_id, groups })
}

/// Asks the **addon** of a **watch party**'s file for the streams of its video, with this
/// **profile**'s own settings, so the answer holds this **profile**'s links. The error is the
/// text of the [`Notice`] for an **addon** that cannot be asked.
fn start_join(
    client: &reqwest::Client,
    sender: &mpsc::UnboundedSender<Message>,
    manifests: &[(String, Manifest)],
    settings: &Settings,
    info: &PartyInfo,
    token: u64,
) -> Result<(), &'static str> {
    let (addon_url, _) = manifests
        .iter()
        .find(|(_, manifest)| manifest.id == info.addon_id)
        .ok_or(party::NOT_INSTALLED)?;
    let addon = ResolvedAddon::resolve(addon_url, settings).map_err(|_| party::NEEDS_KEY)?;
    let client = client.clone();
    let sender = sender.clone();
    let (meta_type, video_id) = (info.meta_type.clone(), info.video_id.clone());
    tokio::spawn(async move {
        let result = fetch_streams(&client, &addon, &meta_type, &video_id).await;
        let result = result.map_err(|error| error.to_string());
        let _ = sender.send(Message::JoinStreams { token, result });
    });
    Ok(())
}

/// Asks every installed **addon** that offers `subtitles` for the playing video, all at once.
/// Each answer comes back on its own; a failing **addon** is ignored silently, because missing
/// subtitles must never stop playback or raise a notice. Only `http://` and `https://` links
/// are kept, since the player opens whatever it is given. An **addon** that is skipped for
/// want of a key is not asked.
fn start_subtitles(
    client: &reqwest::Client,
    sender: &mpsc::UnboundedSender<Message>,
    manifests: &[(String, Manifest)],
    settings: &Settings,
    playback: &Playback,
    generation: u64,
) {
    for (addon_url, manifest) in manifests {
        if !manifest.offers("subtitles", &playback.meta_type, &playback.video_id) {
            continue;
        }
        let Ok(addon) = ResolvedAddon::resolve(addon_url, settings) else {
            continue;
        };
        let client = client.clone();
        let sender = sender.clone();
        let meta_type = playback.meta_type.clone();
        let video_id = playback.video_id.clone();
        let addon_name = manifest.name.clone();
        tokio::spawn(async move {
            let Ok(subtitles) = fetch_subtitles(&client, &addon, &meta_type, &video_id).await
            else {
                return;
            };
            let tracks = subtitles
                .into_iter()
                .filter(|subtitle| is_http(&subtitle.url))
                .map(|subtitle| SubtitleTrack {
                    lang: subtitle.lang.unwrap_or_default(),
                    url: subtitle.url,
                    addon_name: addon_name.clone(),
                })
                .collect();
            let _ = sender.send(Message::Subtitles { generation, tracks });
        });
    }
}

/// The link to play a stream from, kept inside `Core`. Only `http://` and `https://` links can
/// be played, which is also what [`stream_item`] reports as `playable`.
fn stream_link(stream: &Stream) -> Option<String> {
    match &stream.source {
        StreamSource::Url(url) if is_http(url) => Some(url.clone()),
        _ => None,
    }
}

/// What the UI is told about a stream. Only `http://` and `https://` links can be played.
fn stream_item(stream: Stream) -> StreamItem {
    let unplayable_reason = match &stream.source {
        StreamSource::Url(url) if is_http(url) => None,
        StreamSource::Torrent => Some("Torrent streams are not supported"),
        StreamSource::Url(_) | StreamSource::Other => Some("This kind of stream is not supported"),
    };
    StreamItem {
        name: stream.name,
        description: stream.description,
        filename: stream.filename,
        playable: unplayable_reason.is_none(),
        unplayable_reason: unplayable_reason.map(str::to_string),
    }
}

/// Loads a poster in the background, then reports back.
fn spawn_poster(
    client: &reqwest::Client,
    data_dir: &std::path::Path,
    sender: mpsc::UnboundedSender<Message>,
    url: String,
) {
    let client = client.clone();
    let data_dir = data_dir.to_path_buf();
    tokio::spawn(async move {
        let result = posters::load(&client, &data_dir, &url).await;
        let _ = sender.send(Message::PosterLoaded(url, result));
    });
}

/// Opens the local storage. The error is text for a [`Notice`].
async fn open_store(data_dir: PathBuf) -> Result<Store, String> {
    match tokio::task::spawn_blocking(move || Store::open(&data_dir)).await {
        Ok(Ok(store)) => Ok(store),
        Ok(Err(error)) => Err(error.to_string()),
        Err(error) => Err(error.to_string()),
    }
}

/// Runs disk jobs one at a time, each on a blocking thread.
async fn store_worker(
    store: Result<Store, String>,
    mut jobs: mpsc::UnboundedReceiver<StoreJob>,
    results: mpsc::UnboundedSender<Message>,
) {
    while let Some(job) = jobs.recv().await {
        let result = match &store {
            Ok(store) => {
                let store = store.clone();
                match tokio::task::spawn_blocking(move || run_job(&store, job)).await {
                    Ok(done) => done.map_err(|error| error.to_string()),
                    Err(error) => Err(error.to_string()),
                }
            }
            Err(error) => Err(error.clone()),
        };
        if results.send(Message::Stored(result)).is_err() {
            break;
        }
    }
}

/// Writes the library change, if any, then reads the **profile**'s whole library back.
fn run_library_job(
    store: &Store,
    profile: String,
    job: LibraryJob,
) -> Result<StoreOutput, StoreError> {
    let written = !matches!(job, LibraryJob::Load);
    match job {
        LibraryJob::Load => {}
        LibraryJob::Add(item) => store.add_to_library(&profile, &item)?,
        LibraryJob::Remove { meta_id } => store.remove_from_library(&profile, &meta_id)?,
    }
    let items = store.list_library(&profile)?;
    Ok(StoreOutput::Library {
        profile,
        items,
        written,
    })
}

/// Writes the history change, if any, then reads every saved video of the **profile** back.
fn run_history_job(
    store: &Store,
    profile: String,
    job: HistoryJob,
) -> Result<StoreOutput, StoreError> {
    let written = !matches!(job, HistoryJob::Load);
    match job {
        HistoryJob::Load => {}
        HistoryJob::Save(item) => store.save_progress(&profile, &item)?,
        HistoryJob::Dismiss { meta_id } => store.dismiss_progress(&profile, &meta_id)?,
    }
    let rows = store.list_progress(&profile)?;
    Ok(StoreOutput::History {
        profile,
        rows,
        written,
    })
}

/// Writes the **profile** change, if any, then reads all the **profiles** back.
fn run_profile_job(store: &Store, job: ProfileJob) -> Result<StoreOutput, StoreError> {
    match job {
        ProfileJob::Load => {}
        ProfileJob::Create { id, name } => store.create_profile(&id, &name)?,
        ProfileJob::Rename { id, name } => store.rename_profile(&id, &name)?,
        ProfileJob::Delete { id } => store.delete_profile(&id)?,
        ProfileJob::SetOverride { id, setting, value } => {
            store.set_override(&id, setting, value.as_deref())?;
        }
    }
    Ok(StoreOutput::Profiles(store.list_profiles()?))
}

/// Loads the settings, or saves one change to them.
fn run_settings_job(store: &Store, job: SettingsJob) -> Result<StoreOutput, StoreError> {
    match job {
        SettingsJob::Load => return Ok(StoreOutput::SettingsLoaded(store.load_settings()?)),
        SettingsJob::Reload => return Ok(StoreOutput::SettingsPulled(store.load_settings()?)),
        SettingsJob::SaveRealDebridKey(key) => store.save_real_debrid_key(key.as_deref())?,
        SettingsJob::SaveLanguages { audio, subtitle } => {
            store.save_languages(audio.as_deref(), subtitle.as_deref())?;
        }
    }
    Ok(StoreOutput::SettingsSaved)
}

fn run_job(store: &Store, job: StoreJob) -> Result<StoreOutput, StoreError> {
    let mut first_launch = false;
    let mut loaded = false;
    match job {
        StoreJob::Load { check_first_launch } => {
            first_launch = check_first_launch && store.has_no_addon_rows()?;
            loaded = true;
        }
        StoreJob::Upsert { url, manifest_json } => store.upsert_addon(&url, &manifest_json)?,
        StoreJob::Remove { url } => store.remove_addon(&url)?,
        StoreJob::Library { profile, job } => return run_library_job(store, profile, job),
        StoreJob::History { profile, job } => return run_history_job(store, profile, job),
        StoreJob::Settings(job) => return run_settings_job(store, job),
        StoreJob::Profile(job) => return run_profile_job(store, job),
        StoreJob::SwitchAccount { account_id } => {
            let switched = store
                .switch_account(&account_id)
                .map(drop)
                .map_err(|error| error.to_string());
            return Ok(StoreOutput::AccountSwitched(switched));
        }
    }
    let mut addons = Vec::new();
    let mut catalogs = Vec::new();
    let mut search_catalogs = Vec::new();
    let mut manifests = Vec::new();
    for stored in store.list_addons()? {
        let Some((addon, manifest)) = installed_addon(stored) else {
            continue;
        };
        let Some(manifest) = manifest else {
            addons.push(addon);
            continue;
        };
        for catalog in &manifest.catalogs {
            let source = || CatalogSource {
                addon_url: addon.url.clone(),
                addon_name: addon.name.clone(),
                catalog: catalog.clone(),
            };
            if !catalog.has_required_extra() {
                catalogs.push(source());
            }
            if catalog.supports_search() {
                search_catalogs.push(source());
            }
        }
        manifests.push((addon.url.clone(), manifest));
        addons.push(addon);
    }
    Ok(StoreOutput::Addons(AddonList {
        addons,
        loaded,
        catalogs,
        search_catalogs,
        manifests,
        first_launch,
    }))
}

/// Returns the **addon** with its manifest, or with none when the manifest was never fetched.
/// A saved row whose manifest can no longer be read is left out of the list.
fn installed_addon(stored: StoredAddon) -> Option<(InstalledAddon, Option<Manifest>)> {
    if stored.manifest_json.is_empty() {
        let name = reqwest::Url::parse(&stored.url)
            .ok()
            .and_then(|url| url.host_str().map(str::to_string))
            .unwrap_or_else(|| stored.url.clone());
        let addon = InstalledAddon {
            url: stored.url,
            id: String::new(),
            name,
            version: String::new(),
            description: String::new(),
            skipped_reason: None,
        };
        return Some((addon, None));
    }
    let manifest = parse_manifest(&stored.manifest_json).ok()?;
    let addon = InstalledAddon {
        url: stored.url,
        id: manifest.id.clone(),
        name: manifest.name.clone(),
        version: manifest.version.clone(),
        description: manifest.description.clone().unwrap_or_default(),
        skipped_reason: None,
    };
    Some((addon, Some(manifest)))
}
