//! **Watch parties**: who is in one, and what this device announces about it. Plain values in,
//! plain values out: no sockets, no clock. Realtime carries the announcements.
//!
//! A **watch party** has no row anywhere. It exists while some device announces its id, and its
//! members are exactly those devices. An announcement names the file being played, never the
//! link to it: the link can hold a **debrid service** key.

use std::collections::HashMap;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::playback;
use crate::{ActiveParty, PartySummary, State, StreamItem};

/// How often a member says where it is.
const BEACON_EVERY: Duration = Duration::from_secs(2);
/// A beacon older than this is not used.
const BEACON_MAX_AGE: Duration = Duration::from_secs(6);
/// A member this far ahead of this device is caught up with.
const CATCH_UP_GAP_SECS: f64 = 2.0;
/// At most one catch-up seek in this time, so a weak connection does not loop.
const CATCH_UP_EVERY: Duration = Duration::from_secs(5);
/// After a control, beacons are not taken for this long: those already on their way were sent
/// before their sender heard of it, and would drag this device back to where it was.
const CONTROL_SETTLE: Duration = Duration::from_secs(1);
/// How long a joiner waits for a beacon once it knows which file to play.
const BEACON_WAIT: Duration = Duration::from_secs(5);

pub(crate) const NOT_INSTALLED: &str = "This watch party uses an addon that is not installed.";
pub(crate) const NEEDS_KEY: &str = "This profile needs a Real-Debrid key to join.";
pub(crate) const NO_MATCH: &str = "Could not find the same file for this profile.";
pub(crate) const NO_RESPONSE: &str = "The watch party is not responding.";

/// The file a **watch party** is playing, as every device announces it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PartyInfo {
    pub(crate) party_id: String,
    pub(crate) meta_type: String,
    pub(crate) meta_id: String,
    pub(crate) video_id: String,
    pub(crate) title: String,
    pub(crate) poster: Option<String>,
    pub(crate) addon_id: String,
    pub(crate) filename: Option<String>,
    pub(crate) stream_name: String,
}

/// Where a member of a **watch party** is, as it says every `BEACON_EVERY`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Beacon {
    pub(crate) party_id: String,
    pub(crate) device_id: String,
    pub(crate) position_secs: f64,
    pub(crate) paused: bool,
}

/// What a member did to the shared playback.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Action {
    Play,
    Pause,
    Seek,
}

/// A pause, play or seek by a member of a **watch party**, as it is broadcast. Anyone may
/// control it: there is no host.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub(crate) struct Control {
    pub(crate) party_id: String,
    pub(crate) device_id: String,
    pub(crate) action: Action,
    /// Where the sender is; for a seek, where it is going.
    pub(crate) position_secs: f64,
}

/// Where to start playing to join a **watch party**, once everything is known.
pub(crate) struct JoinStart {
    pub(crate) info: PartyInfo,
    /// This **profile**'s own link to the file. Never from the announcements.
    pub(crate) url: String,
    pub(crate) position_secs: f64,
    pub(crate) paused: bool,
}

pub(crate) enum JoinPoll {
    Waiting,
    Start(Box<JoinStart>),
    /// No member said where it is in time.
    TimedOut,
}

/// A join in progress: the file is being looked for, then a beacon awaited.
struct Joining {
    token: u64,
    info: PartyInfo,
    profile_id: String,
    /// The playback in progress when it began; another one starting cancels the join.
    playing: u64,
    /// The link of the file found, and when to give up waiting for a beacon.
    found: Option<(String, Instant)>,
}

/// The stream of `streams` that is the file of a **watch party**: the playable one with the
/// same filename or, when the party has none, the one playable stream with the same name. Never "the first one": a
/// wrong match puts two people on different cuts of a film.
pub(crate) fn pick_stream(
    streams: &[StreamItem],
    filename: Option<&str>,
    stream_name: &str,
) -> Option<usize> {
    let playable = || {
        streams
            .iter()
            .enumerate()
            .filter(|(_, stream)| stream.playable)
    };
    // A party that names its file is matched by that name alone: a stream name such as "4K"
    // says a quality, not a cut.
    if let Some(filename) = filename.filter(|filename| !filename.is_empty()) {
        return playable()
            .find_map(|(i, s)| (s.filename.as_deref() == Some(filename)).then_some(i));
    }
    let mut named = playable().filter(|(_, stream)| stream.name == stream_name);
    match (named.next(), named.next()) {
        (Some((index, _)), None) => Some(index),
        _ => None,
    }
}

/// What a device announces: who is using it, and the **watch party** it is in, if any.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Device {
    pub(crate) device_id: String,
    pub(crate) profile_id: String,
    pub(crate) profile_name: String,
    pub(crate) party: Option<PartyInfo>,
}

/// `device` as Realtime's presence payload.
pub(crate) fn announcement(device: &Device) -> Value {
    serde_json::to_value(device).expect("a device is plain data")
}

/// This device's side of the rules, and the latest announcements of the other devices.
pub(crate) struct Party {
    device_id: String,
    /// The **watch party** this device is in, with the number of the playback it belongs to.
    mine: Option<(PartyInfo, u64)>,
    /// Every other device announcing itself.
    others: Vec<Device>,
    /// The ids of the **watch parties** of `others`, oldest seen first.
    // shortcut: "newest" is the order this device first saw them, announcements carry no time;
    // add a start time to the announcement if devices must agree on the order.
    seen: Vec<String>,
    /// The latest beacon of every other member, with the moment it arrived.
    beacons: HashMap<String, (Beacon, Instant)>,
    /// When this device last sent a beacon, while it is in a **watch party**.
    last_beacon: Option<Instant>,
    /// When this device last jumped forward to rejoin the others.
    last_catch_up: Option<Instant>,
    /// When the latest control, sent or received, happened.
    last_control: Option<Instant>,
    joining: Option<Joining>,
    join_count: u64,
}

impl Party {
    pub(crate) fn new(device_id: String) -> Party {
        Party {
            device_id,
            mine: None,
            others: Vec::new(),
            seen: Vec::new(),
            beacons: HashMap::new(),
            last_beacon: None,
            last_catch_up: None,
            last_control: None,
            joining: None,
            join_count: 0,
        }
    }

    /// `StartParty`: only while something plays under an active **profile**, and not while
    /// already in a **watch party**. `playing` numbers the playback, so that starting another
    /// video, even the same one, ends the **watch party**.
    pub(crate) fn start(&mut self, state: &State, playing: u64) {
        let (Some(playback), Some(_), None, None) =
            (&state.playback, self.me(state), &self.mine, &self.joining)
        else {
            return;
        };
        let info = PartyInfo {
            party_id: uuid::Uuid::new_v4().to_string(),
            meta_type: playback.meta_type.clone(),
            meta_id: playback.meta_id.clone(),
            video_id: playback.video_id.clone(),
            title: playback.title.clone(),
            poster: playback.poster.clone(),
            addon_id: playback.addon_id.clone(),
            filename: playback.filename.clone(),
            stream_name: playback.stream_name.clone(),
        };
        self.mine = Some((info, playing));
    }

    /// `LeaveParty`.
    pub(crate) fn leave(&mut self) {
        self.mine = None;
        self.joining = None;
    }

    /// `JoinParty`: only for a **watch party** another device announces, under an active
    /// **profile**, and not while in or joining one. Returns the number of this join and the
    /// file to find. `playing` is as for [`Party::start`].
    pub(crate) fn begin_join(
        &mut self,
        state: &State,
        party_id: &str,
        playing: u64,
    ) -> Option<(u64, PartyInfo)> {
        let (profile_id, _) = self.me(state)?;
        if self.mine.is_some() || self.joining.is_some() {
            return None;
        }
        let info = self
            .others
            .iter()
            .filter_map(|device| device.party.as_ref())
            .find(|party| party.party_id == party_id)?
            .clone();
        self.join_count += 1;
        let token = self.join_count;
        self.joining = Some(Joining {
            token,
            info: info.clone(),
            profile_id,
            playing,
            found: None,
        });
        Some((token, info))
    }

    /// Gives up the join in progress.
    pub(crate) fn abort_join(&mut self) {
        self.joining = None;
    }

    /// The stream name and filename of the file being joined.
    pub(crate) fn joining_file(&self) -> Option<(String, Option<String>)> {
        let info = &self.joining.as_ref()?.info;
        Some((info.stream_name.clone(), info.filename.clone()))
    }

    pub(crate) fn is_joining(&self, token: u64) -> bool {
        self.joining.as_ref().is_some_and(|j| j.token == token)
    }

    /// The file was found: its link is for this device only. A beacon is awaited from `now`.
    pub(crate) fn found(&mut self, token: u64, url: String, now: Instant) {
        if let Some(joining) = self.joining.as_mut().filter(|j| j.token == token) {
            joining.found = Some((url, now + BEACON_WAIT));
        }
    }

    /// Whether the join can start playing, must go on waiting, or has run out of time. Starting
    /// ends the join; [`Party::joined`] then makes this device a member.
    pub(crate) fn poll_join(&mut self, now: Instant) -> JoinPoll {
        let Some(Joining {
            info,
            found: Some((_, deadline)),
            ..
        }) = &self.joining
        else {
            return JoinPoll::Waiting;
        };
        if let Some((position_secs, paused)) = self.estimate(&info.party_id, now) {
            let joining = self.joining.take().expect("checked above");
            let (url, _) = joining.found.expect("checked above");
            return JoinPoll::Start(Box::new(JoinStart {
                info: joining.info,
                url,
                position_secs,
                paused,
            }));
        }
        if now >= *deadline {
            self.joining = None;
            return JoinPoll::TimedOut;
        }
        JoinPoll::Waiting
    }

    /// This device now plays the file of `info`, and so is in its **watch party**.
    pub(crate) fn joined(&mut self, info: PartyInfo, playing: u64) {
        self.joining = None;
        self.mine = Some((info, playing));
    }

    /// Takes in a beacon another device broadcast. One that is not valid is skipped.
    pub(crate) fn hear(&mut self, value: Value, now: Instant) {
        let Ok(beacon) = serde_json::from_value::<Beacon>(value) else {
            return;
        };
        let settling = self
            .last_control
            .is_some_and(|at| now.saturating_duration_since(at) < CONTROL_SETTLE);
        if beacon.device_id != self.device_id && beacon.position_secs.is_finite() && !settling {
            self.beacons.insert(beacon.device_id.clone(), (beacon, now));
        }
        self.beacons
            .retain(|_, (_, at)| now.saturating_duration_since(*at) <= BEACON_MAX_AGE);
    }

    /// The control to broadcast for what this device's own person just did to the playback:
    /// only while in a **watch party**. The position is where the playback now is.
    pub(crate) fn sent(&mut self, state: &State, action: Action, now: Instant) -> Option<Value> {
        let ((info, _), playback) = self.mine.as_ref().zip(state.playback.as_ref())?;
        let control = Control {
            party_id: info.party_id.clone(),
            device_id: self.device_id.clone(),
            action,
            position_secs: playback.position_secs,
        };
        self.controlled(now);
        Some(json!(control))
    }

    /// Applies a control another member broadcast. One for another **watch party**, or from
    /// this device, is skipped.
    pub(crate) fn hear_control(&mut self, state: &mut State, value: Value, now: Instant) {
        let Ok(control) = serde_json::from_value::<Control>(value) else {
            return;
        };
        let ours = self
            .mine
            .as_ref()
            .is_some_and(|(i, _)| i.party_id == control.party_id);
        if !ours || control.device_id == self.device_id || !control.position_secs.is_finite() {
            return;
        }
        playback::apply_party_control(state, control.action, control.position_secs);
        self.controlled(now);
    }

    /// After any control: what the others last said is out of date, and a beacon is due now.
    fn controlled(&mut self, now: Instant) {
        self.last_control = Some(now);
        self.beacons.clear();
        self.last_beacon = None;
    }

    /// Jumps forward to the furthest-ahead member that is playing, when this device is playing
    /// and more than `CATCH_UP_GAP_SECS` behind it. Never backwards, and not more than once
    /// in `CATCH_UP_EVERY`. Sends nothing: it is not a control.
    pub(crate) fn catch_up(&mut self, state: &mut State, now: Instant) {
        let (Some((info, _)), Some(playback)) = (&self.mine, &state.playback) else {
            return;
        };
        if playback.paused || playback.buffering {
            return;
        }
        let waited = self
            .last_catch_up
            .is_none_or(|last| now.saturating_duration_since(last) >= CATCH_UP_EVERY);
        let ahead = self
            .beacons
            .values()
            .filter(|(beacon, _)| beacon.party_id == info.party_id && !beacon.paused)
            .map(|(beacon, at)| {
                (
                    beacon.position_secs.max(0.0),
                    now.saturating_duration_since(*at),
                )
            })
            .filter(|(_, age)| *age <= BEACON_MAX_AGE)
            .map(|(position, age)| position + age.as_secs_f64())
            .max_by(f64::total_cmp);
        if let Some(target) = ahead
            && waited
            && target > playback.position_secs + CATCH_UP_GAP_SECS
        {
            self.last_catch_up = Some(now);
            playback::seek(state, target);
        }
    }

    /// Where the newest beacon of a **watch party** says it is now, and whether it is paused.
    fn estimate(&self, party_id: &str, now: Instant) -> Option<(f64, bool)> {
        self.beacons
            .values()
            .filter(|(beacon, _)| beacon.party_id == party_id)
            .map(|(beacon, at)| (beacon, now.saturating_duration_since(*at)))
            .filter(|(_, age)| *age <= BEACON_MAX_AGE)
            .min_by_key(|(_, age)| *age)
            .map(|(beacon, age)| {
                let moved = if beacon.paused {
                    0.0
                } else {
                    age.as_secs_f64()
                };
                (beacon.position_secs.max(0.0) + moved, beacon.paused)
            })
    }

    /// The beacon to broadcast now: only while in a **watch party**, and every `BEACON_EVERY`.
    pub(crate) fn beacon(&mut self, state: &State, now: Instant) -> Option<Value> {
        let (Some((info, _)), Some(playback)) = (&self.mine, &state.playback) else {
            self.last_beacon = None;
            return None;
        };
        if self
            .last_beacon
            .is_some_and(|last| now.saturating_duration_since(last) < BEACON_EVERY)
        {
            return None;
        }
        self.last_beacon = Some(now);
        Some(json!(Beacon {
            party_id: info.party_id.clone(),
            device_id: self.device_id.clone(),
            position_secs: playback.position_secs,
            paused: playback.paused,
        }))
    }

    /// The next moment [`Party::beacon`] or [`Party::poll_join`] has something to do on its own.
    pub(crate) fn next_wake(&self) -> Option<Instant> {
        let beacon = self.last_beacon.map(|last| last + BEACON_EVERY);
        let join = self
            .joining
            .as_ref()
            .and_then(|j| j.found.as_ref())
            .map(|(_, at)| *at);
        beacon.into_iter().chain(join).min()
    }

    /// Leaves when nothing plays any more, or another playback began: the video stopped, ended
    /// or failed, another one started, the **profile** changed or the person signed out.
    pub(crate) fn follow(&mut self, state: &State, playing: u64) {
        if state.playback.is_none() || self.mine.as_ref().is_some_and(|(_, p)| *p != playing) {
            self.mine = None;
        }
        // A join also ends when the **profile** that began it is no longer in use.
        let profile = self.me(state).map(|(id, _)| id);
        let stale = |j: &Joining| j.playing != playing || profile.as_ref() != Some(&j.profile_id);
        if self.joining.as_ref().is_some_and(stale) {
            self.joining = None;
        }
    }

    /// Takes in every announcement in the channel, this device's own included. An empty list
    /// is what there is while the channel cannot be reached.
    pub(crate) fn snapshot(&mut self, announced: Vec<Value>) {
        self.others = announced
            .into_iter()
            .filter_map(|value| serde_json::from_value::<Device>(value).ok())
            .filter(|device| device.device_id != self.device_id)
            .collect();
        let mut now: Vec<&str> = self
            .others
            .iter()
            .filter_map(|device| device.party.as_ref())
            .map(|party| party.party_id.as_str())
            .collect();
        now.sort_unstable();
        now.dedup();
        self.seen.retain(|id| now.contains(&id.as_str()));
        for id in now {
            if !self.seen.iter().any(|seen| seen == id) {
                self.seen.push(id.to_string());
            }
        }
    }

    /// What this device announces. `None` with no active **profile**: there is nothing to say.
    pub(crate) fn presence(&self, state: &State) -> Option<Device> {
        let (profile_id, profile_name) = self.me(state)?;
        Some(Device {
            device_id: self.device_id.clone(),
            profile_id,
            profile_name,
            party: self.mine.as_ref().map(|(info, _)| info.clone()),
        })
    }

    /// Writes `State.party` and `State.parties`.
    pub(crate) fn apply(&self, state: &mut State) {
        let own = self.presence(state);
        let devices = || self.others.iter().chain(own.iter());
        let members = |id: &str| {
            let mut names: Vec<String> = devices()
                .filter(|device| device.party.as_ref().is_some_and(|p| p.party_id == id))
                .map(|device| device.profile_name.clone())
                .collect();
            names.sort();
            names
        };
        let mine = self.mine.as_ref().map(|(info, _)| info.party_id.as_str());
        let joining = self.joining.as_ref().map(|j| j.info.party_id.as_str());
        state.party = mine.or(joining).map(|id| ActiveParty {
            party_id: id.to_string(),
            members: members(id),
            joining: mine.is_none(),
        });
        state.parties = self
            .seen
            .iter()
            .rev()
            .filter(|id| Some(id.as_str()) != mine)
            .filter_map(|id| {
                let title = devices()
                    .find_map(|device| device.party.as_ref().filter(|p| p.party_id == *id))?;
                Some(PartySummary {
                    party_id: id.clone(),
                    title: title.title.clone(),
                    members: members(id),
                })
            })
            .collect();
    }

    /// The id and name of the active **profile**.
    fn me(&self, state: &State) -> Option<(String, String)> {
        let active = state.active_profile.as_deref()?;
        let profile = state.profiles.iter().find(|profile| profile.id == active)?;
        Some((profile.id.clone(), profile.name.clone()))
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::{Overrides, Playback, Profile};

    const LINK: &str = "https://rd.example/stream?key=SECRET-KEY";

    fn state(playing: bool) -> State {
        State {
            profiles: vec![Profile {
                id: "p-sam".into(),
                name: "Sam".into(),
                overrides: Overrides::default(),
            }],
            active_profile: Some("p-sam".into()),
            playback: playing.then(|| Playback {
                meta_type: "movie".into(),
                meta_id: "tt1160419".into(),
                video_id: "tt1160419".into(),
                title: "Dune".into(),
                poster: Some("https://img.example/dune.jpg".into()),
                addon_id: "torrentio".into(),
                stream_name: "4K".into(),
                filename: Some("Dune.2021.2160p.mkv".into()),
                url: LINK.into(),
                paused: false,
                seek: None,
                position_secs: 0.0,
                duration_secs: 0.0,
                buffering: false,
                subtitles: Vec::new(),
            }),
            ..State::default()
        }
    }

    fn announced(device: &str, name: &str, party: Option<&str>) -> Value {
        let party = party.map(|id| {
            json!({
                "party_id": id, "meta_type": "movie", "meta_id": "tt1", "video_id": "tt1",
                "title": "Dune", "poster": null, "addon_id": "a", "filename": null,
                "stream_name": "s",
            })
        });
        json!({ "device_id": device, "profile_id": device, "profile_name": name, "party": party })
    }

    fn applied(party: &Party, state: &State) -> State {
        let mut state = state.clone();
        party.apply(&mut state);
        state
    }

    #[test]
    fn starting_needs_playback_and_a_profile_and_no_party_yet() {
        let mut party = Party::new("me".into());
        party.start(&state(false), 1);
        assert!(party.presence(&state(false)).unwrap().party.is_none());

        let mut nobody = state(true);
        nobody.active_profile = None;
        party.start(&nobody, 1);
        assert!(party.mine.is_none());

        let playing = state(true);
        party.start(&playing, 1);
        let first = party.presence(&playing).unwrap().party.unwrap();
        party.start(&playing, 1);
        assert_eq!(party.presence(&playing).unwrap().party.unwrap(), first);
    }

    #[test]
    fn the_announcement_describes_the_file_and_holds_no_link() {
        let mut party = Party::new("me".into());
        let playing = state(true);
        party.start(&playing, 1);

        let device = party.presence(&playing).unwrap();
        let info = device.party.as_ref().unwrap();
        assert_eq!(info.title, "Dune");
        assert_eq!(info.filename.as_deref(), Some("Dune.2021.2160p.mkv"));
        assert_eq!(info.addon_id, "torrentio");
        assert_eq!(device.profile_name, "Sam");

        let sent = serde_json::to_string(&device).unwrap();
        assert!(!sent.contains("SECRET-KEY") && !sent.contains("rd.example"));
    }

    #[test]
    fn leaving_and_the_ends_of_the_playback_clear_the_party() {
        let playing = state(true);
        let join = |party: &mut Party| party.start(&playing, 1);

        let mut party = Party::new("me".into());
        join(&mut party);
        party.leave();
        assert!(applied(&party, &playing).party.is_none());

        // StopPlayback, a video that ended or failed, SwitchProfile and SignOut: no playback.
        join(&mut party);
        party.follow(&state(false), 1);
        assert!(applied(&party, &state(false)).party.is_none());

        // Another video started, even the same one again.
        join(&mut party);
        party.follow(&playing, 2);
        assert!(applied(&party, &playing).party.is_none());

        join(&mut party);
        party.follow(&playing, 1);
        assert!(applied(&party, &playing).party.is_some());
    }

    #[test]
    fn devices_sharing_a_party_id_make_one_party_with_all_their_names() {
        let mut party = Party::new("me".into());
        party.snapshot(vec![
            announced("me", "Sam", None),
            announced("d1", "Zoe", Some("x")),
            announced("d2", "Alex", Some("x")),
            announced("d3", "Kim", None),
        ]);
        let state = applied(&party, &state(false));
        assert_eq!(
            state.parties,
            vec![PartySummary {
                party_id: "x".into(),
                title: "Dune".into(),
                members: vec!["Alex".into(), "Zoe".into()],
            }]
        );
        assert!(state.party.is_none());
    }

    #[test]
    fn the_own_party_is_in_party_and_not_in_parties() {
        let playing = state(true);
        let mut party = Party::new("me".into());
        party.start(&playing, 1);
        let mine = party.presence(&playing).unwrap();
        let id = mine.party.as_ref().unwrap().party_id.clone();

        // Alone: the own announcement has not come back yet, and still counts.
        let alone = applied(&party, &playing);
        assert_eq!(alone.party.unwrap().members, vec!["Sam".to_string()]);

        party.snapshot(vec![
            serde_json::to_value(&mine).unwrap(),
            announced("d1", "Alex", Some(&id)),
            announced("d2", "Kim", Some("other")),
        ]);
        let state = applied(&party, &playing);
        let active = state.party.unwrap();
        assert_eq!(active.party_id, id);
        assert_eq!(active.members, vec!["Alex".to_string(), "Sam".to_string()]);
        assert_eq!(state.parties.len(), 1);
        assert_eq!(state.parties[0].party_id, "other");
    }

    #[test]
    fn a_device_leaving_leaves_the_list_and_the_last_one_ends_the_party() {
        let mut party = Party::new("me".into());
        let idle = state(false);
        party.snapshot(vec![
            announced("d1", "Alex", Some("x")),
            announced("d2", "Kim", Some("x")),
        ]);
        assert_eq!(applied(&party, &idle).parties[0].members.len(), 2);

        party.snapshot(vec![announced("d1", "Alex", Some("x"))]);
        assert_eq!(applied(&party, &idle).parties[0].members, vec!["Alex"]);

        party.snapshot(vec![announced("d1", "Alex", None)]);
        assert!(applied(&party, &idle).parties.is_empty());

        // The channel cannot be reached: nothing is known of anyone else.
        party.snapshot(Vec::new());
        assert!(applied(&party, &idle).parties.is_empty());
    }

    #[test]
    fn the_newest_party_comes_first_and_garbage_is_skipped() {
        let mut party = Party::new("me".into());
        let idle = state(false);
        party.snapshot(vec![announced("d1", "Alex", Some("old"))]);
        party.snapshot(vec![
            announced("d1", "Alex", Some("old")),
            json!({ "not": "a device" }),
            announced("d2", "Kim", Some("new")),
        ]);
        let ids: Vec<_> = applied(&party, &idle)
            .parties
            .into_iter()
            .map(|p| p.party_id)
            .collect();
        assert_eq!(ids, vec!["new", "old"]);
    }

    fn stream(name: &str, filename: Option<&str>, playable: bool) -> StreamItem {
        StreamItem {
            name: name.into(),
            description: String::new(),
            filename: filename.map(str::to_string),
            playable,
            unplayable_reason: None,
        }
    }

    #[test]
    fn the_same_file_is_found_by_filename_first_then_by_a_unique_name() {
        let streams = [
            stream("4K", Some("Other.mkv"), true),
            stream("4K", Some("Dune.mkv"), true),
        ];
        // An equal filename wins even when another stream shares the name.
        assert_eq!(pick_stream(&streams, Some("Dune.mkv"), "4K"), Some(1));
        // No filename to go by: a name two streams share matches nothing.
        assert_eq!(pick_stream(&streams, None, "4K"), None);
        assert_eq!(pick_stream(&streams, Some(""), "4K"), None);
        // A party that names a file never falls back to the stream name.
        let unique_name = [stream("4K", Some("Other.mkv"), true)];
        assert_eq!(pick_stream(&unique_name, Some("Dune.mkv"), "4K"), None);
        // A unique name matches.
        let unique = [stream("1080p", None, true), stream("4K", None, true)];
        assert_eq!(pick_stream(&unique, Some(""), "4K"), Some(1));
        // Never the first stream, and never one that cannot be played.
        assert_eq!(pick_stream(&unique, Some("x.mkv"), "720p"), None);
        let unplayable = [stream("4K", Some("Dune.mkv"), false)];
        assert_eq!(pick_stream(&unplayable, Some("Dune.mkv"), "4K"), None);
        assert_eq!(pick_stream(&unplayable, None, "4K"), None);
    }

    fn beacon(device: &str, party: &str, position_secs: f64, paused: bool) -> Value {
        json!({
            "party_id": party, "device_id": device, "position_secs": position_secs,
            "paused": paused,
        })
    }

    #[test]
    fn beacons_are_sent_every_two_seconds_and_only_while_in_a_party() {
        let t0 = Instant::now();
        let at = |secs: f64| t0 + Duration::from_secs_f64(secs);
        let playing = state(true);
        let mut party = Party::new("me".into());
        assert!(party.beacon(&playing, at(0.0)).is_none());
        assert!(party.next_wake().is_none());

        party.start(&playing, 1);
        let first = party.beacon(&playing, at(1.0)).unwrap();
        assert_eq!(first["device_id"], "me");
        assert_eq!(first["paused"], false);
        assert_eq!(party.next_wake(), Some(at(3.0)));
        assert!(party.beacon(&playing, at(2.9)).is_none());
        assert!(party.beacon(&playing, at(3.0)).is_some());
        assert!(party.beacon(&playing, at(4.0)).is_none());

        party.leave();
        assert!(party.beacon(&playing, at(9.0)).is_none());
        assert!(party.next_wake().is_none());
    }

    #[test]
    fn a_joiner_starts_where_the_party_is_and_a_paused_party_stands_still() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let idle = state(false);
        let mut party = Party::new("me".into());
        party.snapshot(vec![announced("d1", "Alex", Some("x"))]);
        assert!(party.begin_join(&idle, "nope", 0).is_none());
        let (token, info) = party.begin_join(&idle, "x", 0).unwrap();
        assert_eq!(info.party_id, "x");
        assert!(party.begin_join(&idle, "x", 0).is_none(), "already joining");
        assert!(applied(&party, &idle).party.unwrap().joining);

        // The file is found, no beacon yet: waits, then gives up after five seconds.
        party.found(token, "https://mine.example/f".into(), at(1));
        assert!(matches!(party.poll_join(at(3)), JoinPoll::Waiting));
        assert_eq!(party.next_wake(), Some(at(6)));
        party.hear(beacon("d1", "x", 100.0, false), at(4));
        let JoinPoll::Start(go) = party.poll_join(at(5)) else {
            panic!("a beacon came");
        };
        assert_eq!(go.url, "https://mine.example/f");
        assert_eq!((go.position_secs, go.paused), (101.0, false));
        assert!(party.joining.is_none());

        // Paused: the position does not advance. A stale beacon, or one of another party, is not used.
        let mut party = Party::new("me".into());
        party.snapshot(vec![announced("d1", "Alex", Some("x"))]);
        let (token, _) = party.begin_join(&idle, "x", 0).unwrap();
        party.hear(beacon("d1", "x", 50.0, true), at(0));
        party.hear(beacon("d2", "other", 7.0, false), at(0));
        party.found(token, "u".into(), at(1));
        let JoinPoll::Start(go) = party.poll_join(at(6)) else {
            panic!("a beacon of 6 seconds is still good");
        };
        assert_eq!((go.position_secs, go.paused), (50.0, true));

        let mut party = Party::new("me".into());
        party.snapshot(vec![announced("d1", "Alex", Some("x"))]);
        let (token, _) = party.begin_join(&idle, "x", 0).unwrap();
        party.hear(beacon("d1", "x", 50.0, false), at(0));
        party.found(token, "u".into(), at(7));
        assert!(matches!(party.poll_join(at(7)), JoinPoll::Waiting));
        assert!(matches!(party.poll_join(at(12)), JoinPoll::TimedOut));
        assert!(applied(&party, &idle).party.is_none());
    }

    #[test]
    fn a_join_ends_with_the_profile_or_another_playback() {
        let idle = state(false);
        let mut party = Party::new("me".into());
        party.snapshot(vec![announced("d1", "Alex", Some("x"))]);
        party.begin_join(&idle, "x", 3).unwrap();
        party.follow(&idle, 3);
        assert!(party.joining.is_some());
        party.follow(&idle, 4);
        assert!(party.joining.is_none());

        party.begin_join(&idle, "x", 4).unwrap();
        let mut other = state(false);
        other.active_profile = None;
        party.follow(&other, 4);
        assert!(party.joining.is_none());
    }

    /// A device in a **watch party** playing at `position`, and the party's id.
    fn member(position: f64) -> (Party, State, String) {
        let mut state = state(true);
        state.playback.as_mut().unwrap().position_secs = position;
        let mut party = Party::new("me".into());
        party.start(&state, 1);
        let id = party.presence(&state).unwrap().party.unwrap().party_id;
        (party, state, id)
    }

    fn control(device: &str, party: &str, action: &str, position_secs: f64) -> Value {
        json!({
            "party_id": party, "device_id": device, "action": action,
            "position_secs": position_secs,
        })
    }

    /// The latest seek asked for: its `id` and position. `(0, 0.0)` when none.
    fn seek_of(state: &State) -> (u64, f64) {
        let seek = state.playback.as_ref().unwrap().seek.as_ref();
        seek.map_or((0, 0.0), |seek| (seek.id, seek.position_secs))
    }

    #[test]
    fn a_local_pause_or_seek_is_broadcast_only_inside_a_party() {
        let (mut party, mut state, id) = member(873.4);
        playback::set_paused(&mut state, true);
        let sent = party.sent(&state, Action::Pause, Instant::now()).unwrap();
        assert_eq!(sent, control("me", &id, "pause", 873.4));

        playback::seek(&mut state, 20.0);
        let sent = party.sent(&state, Action::Seek, Instant::now()).unwrap();
        assert_eq!(sent, control("me", &id, "seek", 20.0));

        party.leave();
        assert!(party.sent(&state, Action::Pause, Instant::now()).is_none());
        assert!(
            Party::new("me".into())
                .sent(&state, Action::Play, Instant::now())
                .is_none()
        );
    }

    #[test]
    fn a_received_pause_stops_here_and_moves_here_only_when_far_away() {
        let (mut party, mut state, id) = member(100.0);
        party.hear_control(
            &mut state,
            control("d1", &id, "pause", 103.0),
            Instant::now(),
        );
        assert!(state.playback.as_ref().unwrap().paused);
        assert_eq!(seek_of(&state), (1, 103.0));

        let (mut party, mut state, id) = member(100.0);
        party.hear_control(
            &mut state,
            control("d1", &id, "pause", 100.5),
            Instant::now(),
        );
        assert!(state.playback.as_ref().unwrap().paused);
        assert_eq!(seek_of(&state).0, 0);
    }

    #[test]
    fn a_received_play_resumes_and_a_received_seek_keeps_the_paused_state() {
        let (mut party, mut state, id) = member(100.0);
        playback::set_paused(&mut state, true);
        party.hear_control(
            &mut state,
            control("d1", &id, "seek", 500.0),
            Instant::now(),
        );
        assert!(state.playback.as_ref().unwrap().paused);
        assert_eq!(seek_of(&state), (1, 500.0));

        party.hear_control(
            &mut state,
            control("d1", &id, "play", 500.0),
            Instant::now(),
        );
        assert!(!state.playback.as_ref().unwrap().paused);
    }

    #[test]
    fn a_control_of_another_party_or_of_this_device_is_ignored() {
        let (mut party, mut state, id) = member(100.0);
        let before = state.clone();
        party.hear_control(
            &mut state,
            control("d1", "other", "pause", 100.0),
            Instant::now(),
        );
        party.hear_control(
            &mut state,
            control("me", &id, "pause", 100.0),
            Instant::now(),
        );
        party.hear_control(&mut state, json!({ "garbage": true }), Instant::now());
        assert_eq!(state, before);

        // Not in a party at all.
        Party::new("me".into()).hear_control(
            &mut state,
            control("d1", &id, "pause", 100.0),
            Instant::now(),
        );
        assert_eq!(state, before);
    }

    #[test]
    fn a_control_makes_a_beacon_due_at_once_and_beacons_in_flight_are_not_taken() {
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let (mut party, mut state, id) = member(100.0);
        assert!(party.beacon(&state, t0).is_some());
        assert!(party.beacon(&state, t0).is_none());
        party.hear(beacon("d1", &id, 500.0, false), t0);

        party.hear_control(&mut state, control("d1", &id, "seek", 10.0), at(100));
        assert!(party.beacon(&state, at(100)).is_some());
        // Beacons from before the seek, stored or still on their way, say nothing about where
        // the others are now.
        party.hear(beacon("d2", &id, 500.0, false), at(600));
        party.catch_up(&mut state, at(600));
        assert_eq!(seek_of(&state), (1, 10.0));
        // After the settling time they count again.
        party.hear(beacon("d2", &id, 500.0, false), at(1200));
        party.catch_up(&mut state, at(1200));
        assert_eq!(seek_of(&state), (2, 500.0));
    }

    #[test]
    fn a_device_behind_jumps_to_the_furthest_ahead_playing_member() {
        let t0 = Instant::now();
        let (mut party, mut state, id) = member(100.0);
        party.hear(beacon("d1", &id, 103.0, false), t0);
        party.hear(beacon("d2", &id, 102.0, false), t0);
        party.catch_up(&mut state, t0);
        assert_eq!(seek_of(&state), (1, 103.0));

        // The estimate moves on with the clock: a beacon 4 seconds old is 4 seconds further.
        let (mut party, mut state, id) = member(100.0);
        party.hear(beacon("d1", &id, 100.0, false), t0);
        party.catch_up(&mut state, t0 + Duration::from_secs(4));
        assert_eq!(seek_of(&state), (1, 104.0));
    }

    #[test]
    fn nothing_moves_for_a_small_gap_or_a_member_behind() {
        let t0 = Instant::now();
        for position in [101.5, 97.0] {
            let (mut party, mut state, id) = member(100.0);
            party.hear(beacon("d1", &id, position, false), t0);
            party.catch_up(&mut state, t0);
            assert_eq!(seek_of(&state).0, 0, "member at {position}");
        }
    }

    #[test]
    fn no_catch_up_while_buffering_or_paused_or_for_a_target_that_does_not_count() {
        let t0 = Instant::now();
        // A member 10 seconds ahead; `change` makes this device or the beacon unfit, `later`
        // is how long after the beacon this device looks.
        let seeks = |change: &dyn Fn(&mut State, &mut Value), later: u64| {
            let (mut party, mut state, id) = member(100.0);
            let mut ahead = beacon("d1", &id, 110.0, false);
            change(&mut state, &mut ahead);
            party.hear(ahead, t0);
            party.catch_up(&mut state, t0 + Duration::from_secs(later));
            seek_of(&state).0
        };
        assert_eq!(seeks(&|_, _| {}, 0), 1, "the same setup does catch up");
        assert_eq!(
            seeks(&|s, _| s.playback.as_mut().unwrap().buffering = true, 0),
            0
        );
        assert_eq!(
            seeks(&|s, _| s.playback.as_mut().unwrap().paused = true, 0),
            0
        );
        assert_eq!(seeks(&|_, b| b["paused"] = json!(true), 0), 0);
        assert_eq!(seeks(&|_, b| b["party_id"] = json!("other"), 0), 0);
        assert_eq!(seeks(&|_, _| {}, 7), 0, "a beacon older than six seconds");
    }

    #[test]
    fn at_most_one_catch_up_every_five_seconds() {
        let t0 = Instant::now();
        let at = |secs: u64| t0 + Duration::from_secs(secs);
        let (mut party, mut state, id) = member(100.0);
        party.hear(beacon("d1", &id, 110.0, false), t0);
        party.catch_up(&mut state, t0);
        assert_eq!(seek_of(&state), (1, 110.0));

        // Still behind two seconds later: too soon.
        state.playback.as_mut().unwrap().position_secs = 100.0;
        party.hear(beacon("d1", &id, 112.0, false), at(2));
        party.catch_up(&mut state, at(2));
        assert_eq!(seek_of(&state).0, 1);

        party.hear(beacon("d1", &id, 115.0, false), at(5));
        party.catch_up(&mut state, at(5));
        assert_eq!(seek_of(&state), (2, 115.0));
    }
}
