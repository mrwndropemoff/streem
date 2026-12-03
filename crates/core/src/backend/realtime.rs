//! The websocket to Supabase Realtime. It joins the **account**'s private channel
//! `account:{account id}` and announces this device there with Presence, so that every device
//! of the **account** hears about every other.
//!
//! The wire format is Phoenix's, version 1.0.0: one JSON object, `{topic, event, payload, ref}`,
//! in each text frame. Nothing here logs: the frames hold the access token.

use std::collections::HashMap;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde_json::{Value, json};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{Instant, interval_at, sleep};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message as Frame;

use super::BackendConfig;

/// How often to say hello, and how long to wait before connecting again.
#[derive(Clone, Copy)]
pub(crate) struct Timing {
    pub(crate) heartbeat: Duration,
    pub(crate) first_retry: Duration,
    pub(crate) max_retry: Duration,
}

impl Timing {
    /// The server drops a socket that is silent for about a minute.
    pub(crate) const LIVE: Timing = Timing {
        heartbeat: Duration::from_secs(25),
        first_retry: Duration::from_secs(1),
        max_retry: Duration::from_secs(30),
    };
}

/// What the channel tells this device.
pub(crate) enum Heard {
    /// The presence of every device in the channel, this one included, whenever it changes, and
    /// an empty list each time the connection is lost.
    Devices(Vec<Value>),
    /// The payload of a `beacon` event another device broadcast.
    Beacon(Value),
    /// The payload of a `control` event another device broadcast.
    Control(Value),
}

/// The open (or reopening) connection. Dropping it closes the socket.
pub(crate) struct Link {
    presence: watch::Sender<Value>,
    outbox: mpsc::UnboundedSender<(&'static str, Value)>,
    task: JoinHandle<()>,
}

impl Link {
    /// Connects in the background and keeps the connection up, joining again after every drop.
    /// `announce` is this device's presence, as JSON. `on_heard` hears what the channel tells.
    /// `token` gives a valid access token, or `None`.
    pub(crate) fn start<T, F>(
        config: &BackendConfig,
        account_id: &str,
        device_id: &str,
        announce: Value,
        timing: Timing,
        token: T,
        on_heard: impl Fn(Heard) + Send + Sync + 'static,
    ) -> Link
    where
        T: Fn() -> F + Send + Sync + 'static,
        F: Future<Output = Option<String>> + Send,
    {
        let (presence, watched) = watch::channel(announce);
        let (outbox, mut queued) = mpsc::unbounded_channel();
        let channel = Channel {
            url: websocket_url(config),
            topic: format!("realtime:account:{account_id}"),
            device_id: device_id.to_string(),
            timing,
        };
        let task = tokio::spawn(async move {
            let mut retry = timing.first_retry;
            loop {
                if channel
                    .session(&token, &watched, &mut queued, &on_heard)
                    .await
                {
                    retry = timing.first_retry;
                }
                on_heard(Heard::Devices(Vec::new()));
                sleep(retry).await;
                retry = (retry * 2).min(timing.max_retry);
            }
        });
        Link {
            presence,
            outbox,
            task,
        }
    }

    /// Broadcasts `event` (`beacon` or `control`) to the other devices. Dropped while not
    /// connected: what is late is of no use.
    pub(crate) fn broadcast(&self, event: &'static str, payload: Value) {
        let _ = self.outbox.send((event, payload));
    }

    /// Announces this device's presence again, when it differs from the last one.
    pub(crate) fn announce(&self, announce: Value) {
        self.presence.send_if_modified(|current| {
            let changed = *current != announce;
            *current = announce;
            changed
        });
    }
}

impl Drop for Link {
    fn drop(&mut self) {
        self.task.abort();
    }
}

// shortcut: plain `ws://` is accepted for a `http://` project address (the tests' local server), refuse it outside tests if the app ever ships with a configurable address
fn websocket_url(config: &BackendConfig) -> String {
    let base = match config.url.split_once("://") {
        Some(("http", rest)) => format!("ws://{rest}"),
        Some(("https", rest)) => format!("wss://{rest}"),
        _ => config.url.clone(),
    };
    let key = utf8_percent_encode(&config.key, NON_ALPHANUMERIC);
    format!("{base}/realtime/v1/websocket?apikey={key}&vsn=1.0.0")
}

struct Channel {
    url: String,
    topic: String,
    device_id: String,
    timing: Timing,
}

impl Channel {
    /// One connection, from the connect to the drop. Whether the channel was joined.
    async fn session<T, F>(
        &self,
        token: &T,
        announce: &watch::Receiver<Value>,
        outbox: &mut mpsc::UnboundedReceiver<(&'static str, Value)>,
        on_heard: &impl Fn(Heard),
    ) -> bool
    where
        T: Fn() -> F,
        F: Future<Output = Option<String>>,
    {
        let mut announce = announce.clone();
        // Whatever was queued while disconnected is stale.
        while outbox.try_recv().is_ok() {}
        let Some(mut access) = token().await else {
            return false;
        };
        let Ok((mut socket, _)) = connect_async(self.url.as_str()).await else {
            return false;
        };

        let mut next_ref = 0u64;
        let mut frame = |topic: &str, event: &str, payload: Value| {
            next_ref += 1;
            let text = json!({
                "topic": topic, "event": event, "payload": payload, "ref": next_ref.to_string(),
            });
            (next_ref.to_string(), Frame::text(text.to_string()))
        };
        let join_config = json!({
            "config": {
                "broadcast": { "ack": false, "self": false },
                "presence": { "key": self.device_id },
                "postgres_changes": [],
                "private": true,
            },
            "access_token": access,
        });
        let (join_ref, join) = frame(&self.topic, "phx_join", join_config);
        if socket.send(join).await.is_err() {
            return false;
        }

        let mut joined = false;
        let mut roster = Roster::default();
        let mut heartbeat = interval_at(
            Instant::now() + self.timing.heartbeat,
            self.timing.heartbeat,
        );
        loop {
            let outgoing = tokio::select! {
                incoming = socket.next() => {
                    let Some(Ok(incoming)) = incoming else { return joined };
                    let Frame::Text(text) = incoming else {
                        if matches!(incoming, Frame::Close(_)) {
                            return joined;
                        }
                        continue;
                    };
                    let Ok(message) = serde_json::from_str::<Value>(text.as_str()) else { continue };
                    match message["event"].as_str() {
                        Some("phx_reply") if message["ref"] == join_ref => {
                            if message["payload"]["status"] != "ok" {
                                return joined;
                            }
                            joined = true;
                            Some(track(&self.topic, announce.borrow_and_update().clone(), &mut frame))
                        }
                        Some("phx_close" | "phx_error") => return joined,
                        Some("presence_state") => {
                            roster.replace(&message["payload"]);
                            on_heard(Heard::Devices(roster.devices()));
                            None
                        }
                        Some("presence_diff") => {
                            roster.apply(&message["payload"]);
                            on_heard(Heard::Devices(roster.devices()));
                            None
                        }
                        Some("broadcast") if message["payload"]["event"] == "beacon" => {
                            on_heard(Heard::Beacon(message["payload"]["payload"].clone()));
                            None
                        }
                        Some("broadcast") if message["payload"]["event"] == "control" => {
                            on_heard(Heard::Control(message["payload"]["payload"].clone()));
                            None
                        }
                        _ => None,
                    }
                }
                // shortcut: the heartbeat's reply is not checked, so a silently dead socket is only
                // noticed when a write fails; track the reply and reconnect when it is missing.
                _ = heartbeat.tick() => {
                    // Also the moment to hand the server a refreshed access token.
                    let refreshed = match token().await {
                        Some(new) if new != access => {
                            access = new;
                            let payload = json!({ "access_token": access });
                            Some(frame(&self.topic, "access_token", payload).1)
                        }
                        _ => None,
                    };
                    if let Some(refreshed) = refreshed
                        && socket.send(refreshed).await.is_err()
                    {
                        return joined;
                    }
                    Some(frame("phoenix", "heartbeat", json!({})).1)
                }
                Ok(()) = announce.changed(), if joined => {
                    Some(track(&self.topic, announce.borrow_and_update().clone(), &mut frame))
                }
                Some((event, body)) = outbox.recv() => joined.then(|| {
                    let payload = json!({ "type": "broadcast", "event": event, "payload": body });
                    frame(&self.topic, "broadcast", payload).1
                }),
            };
            if let Some(outgoing) = outgoing
                && socket.send(outgoing).await.is_err()
            {
                return joined;
            }
        }
    }
}

fn track(
    topic: &str,
    presence: Value,
    frame: &mut impl FnMut(&str, &str, Value) -> (String, Frame),
) -> Frame {
    let payload = json!({ "type": "presence", "event": "track", "payload": presence });
    frame(topic, "presence", payload).1
}

/// Who is in the channel: each presence key (a device id) with its entries, as Realtime's
/// `presence_state` and `presence_diff` events describe.
#[derive(Default)]
struct Roster(HashMap<String, Vec<Value>>);

impl Roster {
    fn replace(&mut self, state: &Value) {
        self.0.clear();
        self.join(state);
    }

    fn apply(&mut self, diff: &Value) {
        self.join(&diff["joins"]);
        let Some(leaves) = diff["leaves"].as_object() else {
            return;
        };
        for (key, left) in leaves {
            let left = left["metas"].as_array().map(Vec::as_slice).unwrap_or(&[]);
            if let Some(entries) = self.0.get_mut(key) {
                entries
                    .retain(|entry| !left.iter().any(|gone| gone["phx_ref"] == entry["phx_ref"]));
                if entries.is_empty() {
                    self.0.remove(key);
                }
            }
        }
    }

    fn join(&mut self, keyed: &Value) {
        let Some(keyed) = keyed.as_object() else {
            return;
        };
        for (key, joined) in keyed {
            if let Some(metas) = joined["metas"].as_array() {
                self.0
                    .entry(key.clone())
                    .or_default()
                    .extend(metas.iter().cloned());
            }
        }
    }

    /// The latest entry of each key, in key order.
    fn devices(&self) -> Vec<Value> {
        let mut keys: Vec<&String> = self.0.keys().collect();
        keys.sort();
        keys.into_iter()
            .filter_map(|key| self.0[key].last().cloned())
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::Mutex;

    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::*;

    const FAST: Timing = Timing {
        heartbeat: Duration::from_millis(100),
        first_retry: Duration::from_millis(50),
        max_retry: Duration::from_millis(200),
    };

    /// A server that answers the join, tells of one other device, and reports every frame it
    /// gets with the number of the connection it came on. It drops the first connection once
    /// it has heard a heartbeat.
    async fn serve() -> (String, mpsc::UnboundedReceiver<(usize, Value)>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let (seen, frames) = mpsc::unbounded_channel();
        tokio::spawn(async move {
            for connection in 1..=usize::MAX {
                let (stream, _) = listener.accept().await.unwrap();
                let seen = seen.clone();
                tokio::spawn(async move {
                    let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
                    while let Some(Ok(Frame::Text(text))) = socket.next().await {
                        let message: Value = serde_json::from_str(text.as_str()).unwrap();
                        let event = message["event"].as_str().unwrap().to_string();
                        let _ = seen.send((connection, message.clone()));
                        if event == "phx_join" {
                            let reply = json!({
                                "topic": message["topic"], "event": "phx_reply", "ref": message["ref"],
                                "payload": { "status": "ok", "response": {} },
                            });
                            socket.send(Frame::text(reply.to_string())).await.unwrap();
                            let state = json!({
                                "topic": message["topic"], "event": "presence_state", "ref": null,
                                "payload": { "other": { "metas": [{ "phx_ref": "1", "device_id": "other" }] } },
                            });
                            socket.send(Frame::text(state.to_string())).await.unwrap();
                        }
                        if event == "heartbeat" && connection == 1 {
                            return;
                        }
                    }
                });
            }
        });
        (url, frames)
    }

    #[tokio::test]
    async fn joins_the_private_channel_beats_and_joins_again_after_a_drop() {
        let (url, mut frames) = serve().await;
        let config = BackendConfig {
            url,
            key: "public key".into(),
        };
        let heard = Arc::new(Mutex::new(Vec::<Vec<Value>>::new()));
        let record = heard.clone();
        let _link = Link::start(
            &config,
            "acct",
            "dev",
            json!({ "device_id": "dev" }),
            FAST,
            || async { Some("token-1".to_string()) },
            move |heard| {
                if let Heard::Devices(devices) = heard {
                    record.lock().unwrap().push(devices);
                }
            },
        );

        let (connection, join) = frames.recv().await.unwrap();
        assert_eq!(connection, 1);
        assert_eq!(join["topic"], "realtime:account:acct");
        assert_eq!(join["event"], "phx_join");
        assert_eq!(join["payload"]["config"]["private"], true);
        assert_eq!(join["payload"]["config"]["presence"]["key"], "dev");
        assert_eq!(join["payload"]["access_token"], "token-1");

        let (_, track) = frames.recv().await.unwrap();
        assert_eq!(track["event"], "presence");
        assert_eq!(track["payload"]["event"], "track");
        assert_eq!(track["payload"]["payload"]["device_id"], "dev");

        let (_, beat) = frames.recv().await.unwrap();
        assert_eq!(
            (beat["topic"].as_str(), beat["event"].as_str()),
            (Some("phoenix"), Some("heartbeat"))
        );

        // The server dropped the connection: a new one joins again.
        let (connection, join) = frames.recv().await.unwrap();
        assert_eq!((connection, join["event"].as_str()), (2, Some("phx_join")));

        let heard = heard.lock().unwrap();
        assert_eq!(
            heard[0],
            vec![json!({ "phx_ref": "1", "device_id": "other" })]
        );
        assert!(
            heard.iter().any(Vec::is_empty),
            "told of the lost connection"
        );
    }

    #[test]
    fn the_roster_follows_state_and_diffs() {
        let mut roster = Roster::default();
        roster.replace(&json!({ "a": { "metas": [{ "phx_ref": "1", "n": 1 }] } }));
        // Tracking again: the new entry joins and the old one leaves in the same diff.
        roster.apply(&json!({
            "joins": { "a": { "metas": [{ "phx_ref": "2", "n": 2 }] }, "b": { "metas": [{ "phx_ref": "3" }] } },
            "leaves": { "a": { "metas": [{ "phx_ref": "1" }] } },
        }));
        assert_eq!(
            roster.devices(),
            vec![json!({ "phx_ref": "2", "n": 2 }), json!({ "phx_ref": "3" })]
        );
        roster.apply(&json!({ "joins": {}, "leaves": { "a": { "metas": [{ "phx_ref": "2" }] } } }));
        assert_eq!(roster.devices(), vec![json!({ "phx_ref": "3" })]);
    }

    #[test]
    fn the_address_is_the_projects_realtime_endpoint() {
        let config = BackendConfig {
            url: "https://p.supabase.co".into(),
            key: "k/1".into(),
        };
        assert_eq!(
            websocket_url(&config),
            "wss://p.supabase.co/realtime/v1/websocket?apikey=k%2F1&vsn=1.0.0"
        );
    }
}
