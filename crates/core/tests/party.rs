//! **Watch parties**, through `Core`, against one local server that stands in for Supabase: it
//! answers Auth and the sync tables with fixed bodies, and speaks Realtime over a websocket.
//! `wiremock` cannot do websockets, so this one is hand made.

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use streem_core::{BackendConfig, Command, Core, Session, State};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio_tungstenite::tungstenite::Message as Frame;
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const ACCOUNT: &str = "user-a";
const TOPIC: &str = "realtime:account:user-a";
const LINK: &str = "https://cdn.example/files/Film.mkv?key=SECRET";

struct Supabase {
    url: String,
    /// What the client sent over the websocket.
    received: mpsc::UnboundedReceiver<Value>,
    /// What to send to the client over the websocket.
    push: broadcast::Sender<String>,
}

async fn supabase() -> Supabase {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let (sent, received) = mpsc::unbounded_channel();
    let (push, _) = broadcast::channel(16);
    let pushed = push.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            tokio::spawn(connection(stream, sent.clone(), pushed.clone()));
        }
    });
    Supabase {
        url,
        received,
        push,
    }
}

async fn connection(
    mut stream: TcpStream,
    sent: mpsc::UnboundedSender<Value>,
    push: broadcast::Sender<String>,
) {
    let mut head = vec![0; 4096];
    let mut length = 0;
    // Look at the request without taking it, to tell a websocket from plain HTTP.
    while !String::from_utf8_lossy(&head[..length]).contains("\r\n\r\n") {
        length = stream.peek(&mut head).await.unwrap();
    }
    let text = String::from_utf8_lossy(&head[..length]).to_lowercase();
    if text.contains("upgrade: websocket") {
        let mut socket = tokio_tungstenite::accept_async(stream).await.unwrap();
        let mut pushes = push.subscribe();
        loop {
            tokio::select! {
                frame = socket.next() => {
                    let Some(Ok(Frame::Text(text))) = frame else { return };
                    let message: Value = serde_json::from_str(text.as_str()).unwrap();
                    if message["event"] == "phx_join" {
                        let reply = json!({
                            "topic": TOPIC, "event": "phx_reply", "ref": message["ref"],
                            "payload": { "status": "ok", "response": {} },
                        });
                        socket.send(Frame::text(reply.to_string())).await.unwrap();
                    }
                    let _ = sent.send(message);
                }
                Ok(text) = pushes.recv() => socket.send(Frame::text(text)).await.unwrap(),
            }
        }
    }
    let mut request = vec![0; 8192];
    let mut read = 0;
    let request_path = loop {
        read += stream.read(&mut request[read..]).await.unwrap();
        let text = String::from_utf8_lossy(&request[..read]).to_string();
        if let Some((head, body)) = text.split_once("\r\n\r\n") {
            let wanted = head
                .to_lowercase()
                .split("content-length: ")
                .nth(1)
                .and_then(|rest| rest.split("\r\n").next()?.parse::<usize>().ok())
                .unwrap_or(0);
            if body.len() >= wanted {
                break head.split(' ').nth(1).unwrap().to_string();
            }
        }
    };
    let body = if request_path.starts_with("/auth/v1/") {
        json!({
            "access_token": "access-1", "token_type": "bearer", "expires_in": 3600,
            "refresh_token": "refresh-1", "user": { "id": ACCOUNT, "email": "a@example.com" },
        })
        .to_string()
    } else {
        "[]".to_string()
    };
    let response = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\
         Connection: close\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(response.as_bytes()).await.unwrap();
}

impl Supabase {
    /// The next frame the client sent that `wanted` accepts.
    async fn frame(&mut self, what: &str, wanted: impl Fn(&Value) -> bool) -> Value {
        let found = tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let frame = self.received.recv().await.expect("the server is running");
                if wanted(&frame) {
                    return frame;
                }
            }
        });
        found
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for: {what}"))
    }

    /// Tells the client who is in the channel.
    fn presence(&self, devices: &[Value]) {
        let state: serde_json::Map<String, Value> = devices
            .iter()
            .map(|device| {
                let key = device["device_id"].as_str().unwrap().to_string();
                (key, json!({ "metas": [device] }))
            })
            .collect();
        let message = json!({
            "topic": TOPIC, "event": "presence_state", "ref": null, "payload": state,
        });
        let _ = self.push.send(message.to_string());
    }
}

fn announced(device: &str, name: &str, party: Option<&str>) -> Value {
    let party = party.map(|id| {
        json!({
            "party_id": id, "meta_type": "movie", "meta_id": "tt1", "video_id": "tt1",
            "title": "A Film", "poster": null, "addon_id": "org.example.one", "filename": null,
            "stream_name": "Direct",
        })
    });
    json!({ "device_id": device, "profile_id": device, "profile_name": name, "party": party })
}

async fn wait_for(core: &Core, what: &str, done: impl Fn(&State) -> bool) -> Arc<State> {
    for _ in 0..500 {
        let state = core.state();
        if done(&state) {
            return state;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!(
        "timed out waiting for: {what}; state was {:?}",
        core.state()
    );
}

/// Signed in as "Sam", playing "A Film".
async fn playing(supabase: &Supabase, addons: &MockServer, dir: &Path) -> Core {
    let manifest = r#"{"id": "org.example.one", "version": "1.0.0", "name": "One",
        "types": ["movie"], "resources": ["meta", "stream"]}"#;
    for (request_path, body) in [
        ("/one/manifest.json", manifest.to_string()),
        (
            "/one/meta/movie/tt1.json",
            r#"{"meta": {"id": "tt1", "type": "movie", "name": "A Film"}}"#.to_string(),
        ),
        (
            "/one/stream/movie/tt1.json",
            format!(r#"{{"streams": [{{"name": "Direct", "url": "{LINK}"}}]}}"#),
        ),
    ] {
        Mock::given(method("GET"))
            .and(path(request_path))
            .respond_with(ResponseTemplate::new(200).set_body_string(body))
            .mount(addons)
            .await;
    }
    let backend = BackendConfig {
        url: supabase.url.clone(),
        key: "public-key".into(),
    };
    let core = Core::start_with_options(dir.to_path_buf(), Some(backend), || {}, Vec::new());
    wait_for(&core, "signed out", |s| {
        matches!(s.session, Session::SignedOut { .. })
    })
    .await;
    core.send(Command::SignIn {
        email: "a@example.com".into(),
        password: "pw".into(),
    });
    wait_for(&core, "signed in", |s| {
        matches!(s.session, Session::SignedIn { .. })
    })
    .await;

    core.send(Command::CreateProfile { name: "Sam".into() });
    let state = wait_for(&core, "the profile", |s| !s.profiles.is_empty()).await;
    core.send(Command::SelectProfile {
        id: state.profiles[0].id.clone(),
    });
    core.send(Command::InstallAddon {
        url: format!("{}/one/manifest.json", addons.uri()),
    });
    wait_for(&core, "the addon", |s| s.addons.len() == 1).await;
    core.send(Command::OpenTitle {
        meta_type: "movie".into(),
        meta_id: "tt1".into(),
    });
    core.send(Command::LoadStreams {
        video_id: "tt1".into(),
    });
    wait_for(&core, "the streams", |s| {
        s.details
            .as_ref()
            .and_then(|details| details.streams.as_ref())
            .is_some_and(|list| !list.groups.is_empty())
    })
    .await;
    core.send(Command::Play {
        addon_id: "org.example.one".into(),
        stream_index: 0,
    });
    wait_for(&core, "playback", |s| s.playback.is_some()).await;
    core
}

#[tokio::test]
async fn a_party_is_announced_to_the_account_and_others_are_shown() {
    let mut supabase = supabase().await;
    let addons = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = playing(&supabase, &addons, dir.path()).await;

    let join = supabase
        .frame("the join", |f| f["event"] == "phx_join")
        .await;
    assert_eq!(join["topic"], TOPIC);
    assert_eq!(join["payload"]["config"]["private"], true);
    assert_eq!(join["payload"]["access_token"], "access-1");
    let idle = supabase
        .frame("the first announcement", |f| f["event"] == "presence")
        .await;
    assert_eq!(idle["payload"]["payload"]["profile_name"], "Sam");
    assert!(idle["payload"]["payload"]["party"].is_null());
    let device = idle["payload"]["payload"]["device_id"].as_str().unwrap();

    // Another device runs a party: it is listed, not joined.
    supabase.presence(&[announced("other", "Alex", Some("x"))]);
    let state = wait_for(&core, "the other party", |s| !s.parties.is_empty()).await;
    assert_eq!(state.parties[0].title, "A Film");
    assert_eq!(state.parties[0].members, vec!["Alex".to_string()]);
    assert!(state.party.is_none());

    // Starting one announces the file, never the link.
    core.send(Command::StartParty);
    let track = supabase
        .frame("the party announced", |f| {
            f["event"] == "presence" && !f["payload"]["payload"]["party"].is_null()
        })
        .await;
    let party = &track["payload"]["payload"]["party"];
    assert_eq!(party["title"], "A Film");
    assert_eq!(party["addon_id"], "org.example.one");
    assert!(!track.to_string().contains("SECRET"));
    let state = wait_for(&core, "in a party", |s| s.party.is_some()).await;
    assert_eq!(
        state.party.as_ref().unwrap().members,
        vec!["Sam".to_string()]
    );
    assert_eq!(state.parties.len(), 1);

    // Alex joins it, and is gone again.
    let mine = announced(device, "Sam", party["party_id"].as_str());
    let joined = announced("other", "Alex", party["party_id"].as_str());
    supabase.presence(&[mine, joined]);
    let state = wait_for(&core, "two members", |s| {
        s.party.as_ref().is_some_and(|p| p.members.len() == 2)
    })
    .await;
    assert_eq!(state.party.as_ref().unwrap().members, ["Alex", "Sam"]);
    assert!(state.parties.is_empty());

    // Stopping the video leaves the party.
    core.send(Command::StopPlayback);
    wait_for(&core, "left the party", |s| s.party.is_none()).await;
    supabase
        .frame("the party withdrawn", |f| {
            f["event"] == "presence" && f["payload"]["payload"]["party"].is_null()
        })
        .await;
}
