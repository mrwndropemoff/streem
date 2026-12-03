//! **Watch parties**: who is in one, and what this device announces about it. Plain values in,
//! plain values out: no sockets, no clock. Realtime carries the announcements.
//!
//! A **watch party** has no row anywhere. It exists while some device announces its id, and its
//! members are exactly those devices. An announcement names the file being played, never the
//! link to it: the link can hold a **debrid service** key.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::{ActiveParty, PartySummary, State};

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
}

impl Party {
    pub(crate) fn new(device_id: String) -> Party {
        Party {
            device_id,
            mine: None,
            others: Vec::new(),
            seen: Vec::new(),
        }
    }

    /// `StartParty`: only while something plays under an active **profile**, and not while
    /// already in a **watch party**. `playing` numbers the playback, so that starting another
    /// video, even the same one, ends the **watch party**.
    pub(crate) fn start(&mut self, state: &State, playing: u64) {
        let (Some(playback), Some(_), None) = (&state.playback, self.me(state), &self.mine) else {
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
    }

    /// Leaves when nothing plays any more, or another playback began: the video stopped, ended
    /// or failed, another one started, the **profile** changed or the person signed out.
    pub(crate) fn follow(&mut self, state: &State, playing: u64) {
        if state.playback.is_none() || self.mine.as_ref().is_some_and(|(_, p)| *p != playing) {
            self.mine = None;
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
        state.party = mine.map(|id| ActiveParty {
            party_id: id.to_string(),
            members: members(id),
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
}
