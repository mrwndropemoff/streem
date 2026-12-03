//! Watch history: which videos were started and how far they got, as plain functions. Saving is
//! done by local storage; this decides what to save and what to show.

use std::time::{Duration, Instant};

use crate::{ContinueItem, Playback};

/// Progress is saved at most this often while a video plays.
const SAVE_EVERY: Duration = Duration::from_secs(5);
/// A video that never got past this is not saved.
const MIN_SAVED_SECS: f64 = 10.0;
/// A video at or beyond this share of its length counts as finished.
const FINISHED_SHARE: f64 = 0.9;

/// Whether progress is due: nothing was saved yet, or the last save was `SAVE_EVERY` ago.
pub(crate) fn save_due(last_saved: Option<Instant>, now: Instant) -> bool {
    last_saved.is_none_or(|last| now.saturating_duration_since(last) >= SAVE_EVERY)
}

/// What to save for a video playing now, or `None` while it has not got past 10 seconds.
pub(crate) fn progress(playback: &Playback) -> Option<ContinueItem> {
    (playback.position_secs >= MIN_SAVED_SECS).then(|| ContinueItem {
        meta_type: playback.meta_type.clone(),
        meta_id: playback.meta_id.clone(),
        video_id: playback.video_id.clone(),
        name: playback.title.clone(),
        poster: playback.poster.clone(),
        position_secs: playback.position_secs,
        duration_secs: playback.duration_secs,
    })
}

/// What to save when a video played to its end: its last position is the end.
pub(crate) fn ended(playback: &Playback) -> Option<ContinueItem> {
    let mut item = progress(playback)?;
    item.position_secs = item.position_secs.max(item.duration_secs);
    Some(item)
}

fn is_finished(item: &ContinueItem) -> bool {
    item.duration_secs > 0.0 && item.position_secs >= FINISHED_SHARE * item.duration_secs
}

/// The "Continue watching" row from every saved video, newest first: the unfinished ones, and
/// of each title only the most recent.
pub(crate) fn continue_list(saved: &[ContinueItem]) -> Vec<ContinueItem> {
    let mut list: Vec<ContinueItem> = Vec::new();
    for item in saved.iter().filter(|item| !is_finished(item)) {
        if !list.iter().any(|kept| kept.meta_id == item.meta_id) {
            list.push(item.clone());
        }
    }
    list
}

/// Where playing `video_id` starts: its saved position, unless it was finished.
pub(crate) fn resume_at(saved: &[ContinueItem], video_id: &str) -> Option<f64> {
    saved
        .iter()
        .find(|item| item.video_id == video_id && !is_finished(item))
        .map(|item| item.position_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reports_a_second_apart_are_saved_at_most_once_every_5_seconds() {
        let start = Instant::now();
        let mut last_saved = None;
        let mut saves = Vec::new();
        for second in 0..20 {
            let now = start + Duration::from_secs(second);
            if save_due(last_saved, now) {
                last_saved = Some(now);
                saves.push(second);
            }
        }
        assert_eq!(saves, [0, 5, 10, 15]);
    }

    fn item(meta_id: &str, video_id: &str, position_secs: f64) -> ContinueItem {
        ContinueItem {
            meta_type: "series".into(),
            meta_id: meta_id.into(),
            video_id: video_id.into(),
            name: "Show".into(),
            poster: None,
            position_secs,
            duration_secs: 100.0,
        }
    }

    #[test]
    fn finished_means_90_percent_or_more() {
        assert!(!is_finished(&item("a", "a:1", 89.9)));
        assert!(is_finished(&item("a", "a:1", 90.0)));
        // A length not known yet is never finished.
        let mut unknown = item("a", "a:1", 500.0);
        unknown.duration_secs = 0.0;
        assert!(!is_finished(&unknown));
    }

    #[test]
    fn the_list_keeps_the_newest_unfinished_video_of_each_title() {
        // Newest first, as storage returns them.
        let saved = [
            item("a", "a:1:3", 95.0),
            item("b", "b:1:1", 20.0),
            item("a", "a:1:2", 30.0),
            item("a", "a:1:1", 40.0),
        ];
        let ids: Vec<_> = continue_list(&saved)
            .into_iter()
            .map(|item| item.video_id)
            .collect();
        assert_eq!(ids, ["b:1:1", "a:1:2"]);
    }

    #[test]
    fn a_finished_video_does_not_resume() {
        let saved = [item("a", "a:1:1", 95.0), item("a", "a:1:2", 30.0)];
        assert_eq!(resume_at(&saved, "a:1:1"), None);
        assert_eq!(resume_at(&saved, "a:1:2"), Some(30.0));
        assert_eq!(resume_at(&saved, "a:1:3"), None);
    }
}
