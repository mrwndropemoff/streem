//! **Profiles** and the sync engine, against a `wiremock` server standing in for Supabase: Auth
//! and the `profiles` table of its REST API.

use std::net::TcpListener;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{Value, json};
use streem_core::{BackendConfig, Command, Core, OverrideSetting, Session, State};
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

const KEY: &str = "test-public-key";
const ACCOUNT: &str = "user-a";

fn backend(server: &MockServer) -> BackendConfig {
    BackendConfig {
        url: server.uri(),
        key: KEY.into(),
    }
}

fn start(dir: &Path, backend: BackendConfig) -> Core {
    Core::start_with_options(dir.to_path_buf(), Some(backend), || {}, Vec::new())
}

async fn wait_for(core: &Core, what: &str, done: impl Fn(&State) -> bool) -> Arc<State> {
    for _ in 0..300 {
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

fn names(state: &State) -> Vec<&str> {
    state.profiles.iter().map(|p| p.name.as_str()).collect()
}

fn tokens(refresh_token: &str) -> ResponseTemplate {
    ResponseTemplate::new(200).set_body_json(json!({
        "access_token": format!("access-{refresh_token}"), "token_type": "bearer",
        "expires_in": 3600, "refresh_token": refresh_token,
        "user": { "id": ACCOUNT, "email": "a@example.com" },
    }))
}

/// What a GET of `profiles` answers: whatever is in `rows`, or a status.
#[derive(Clone, Default)]
struct Remote {
    rows: Arc<Mutex<Vec<Value>>>,
    /// Statuses to answer with before the rows, one per GET.
    first_statuses: Arc<Mutex<Vec<u16>>>,
}

impl Remote {
    fn set(&self, rows: Vec<Value>) {
        *self.rows.lock().unwrap() = rows;
    }
}

impl Respond for Remote {
    fn respond(&self, _: &Request) -> ResponseTemplate {
        let mut statuses = self.first_statuses.lock().unwrap();
        if !statuses.is_empty() {
            return ResponseTemplate::new(statuses.remove(0));
        }
        ResponseTemplate::new(200).set_body_json(self.rows.lock().unwrap().clone())
    }
}

fn remote_row(id: &str, name: &str, updated_at: i64, deleted: bool, server_time: &str) -> Value {
    json!({
        "id": id, "account_id": ACCOUNT, "name": name, "real_debrid_key": null,
        "audio_lang": null, "subtitle_lang": null, "deleted": deleted,
        "updated_at": updated_at, "server_updated_at": server_time,
    })
}

/// Mounts Auth (any password signs in as [`ACCOUNT`]) and the `profiles` table.
async fn mount(server: &MockServer, remote: &Remote, push_delay: Duration) {
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "password"))
        .respond_with(tokens("refresh-1"))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/auth/v1/token"))
        .and(query_param("grant_type", "refresh_token"))
        .respond_with(tokens("refresh-next"))
        .mount(server)
        .await;
    mount_table(server, remote, push_delay).await;
}

async fn mount_table(server: &MockServer, remote: &Remote, push_delay: Duration) {
    Mock::given(method("POST"))
        .and(path("/rest/v1/profiles"))
        .respond_with(ResponseTemplate::new(201).set_delay(push_delay))
        .mount(server)
        .await;
    Mock::given(method("GET"))
        .and(path("/rest/v1/profiles"))
        .respond_with(remote.clone())
        .mount(server)
        .await;
}

async fn requests(server: &MockServer, http_method: &str) -> Vec<Request> {
    let all = server.received_requests().await.unwrap_or_default();
    all.into_iter()
        .filter(|r| r.method.as_str() == http_method && r.url.path() == "/rest/v1/profiles")
        .collect()
}

async fn wait_for_requests(server: &MockServer, http_method: &str, count: usize) {
    for _ in 0..300 {
        if requests(server, http_method).await.len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {count} {http_method} requests");
}

fn body(request: &Request) -> Vec<Value> {
    serde_json::from_slice(&request.body).unwrap()
}

async fn sign_in(core: &Core) {
    wait_for(core, "signed out", |s| {
        matches!(s.session, Session::SignedOut { .. })
    })
    .await;
    core.send(Command::SignIn {
        email: "a@example.com".into(),
        password: "pw".into(),
    });
    wait_for(core, "signed in", |s| {
        matches!(s.session, Session::SignedIn { .. })
    })
    .await;
}

/// Signed in to a server with an empty `profiles` table, after its first sync pass.
async fn signed_in() -> (MockServer, Remote, tempfile::TempDir, Core) {
    let server = MockServer::start().await;
    let remote = Remote::default();
    mount(&server, &remote, Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let core = start(dir.path(), backend(&server));
    sign_in(&core).await;
    wait_for_requests(&server, "GET", 1).await;
    (server, remote, dir, core)
}

/// Asks for a pass and waits until it has pulled.
async fn sync_now(server: &MockServer, core: &Core) {
    let pulls = requests(server, "GET").await.len();
    core.send(Command::SyncNow);
    wait_for_requests(server, "GET", pulls + 1).await;
}

async fn create(core: &Core, name: &str) -> String {
    core.send(Command::CreateProfile { name: name.into() });
    let name = name.trim();
    let state = wait_for(core, "the profile", |s| names(s).contains(&name)).await;
    state
        .profiles
        .iter()
        .find(|p| p.name == name)
        .unwrap()
        .id
        .clone()
}

#[tokio::test]
async fn creating_a_profile_sends_one_upsert_and_clears_dirty() {
    let (server, _remote, _dir, core) = signed_in().await;
    let id = create(&core, "  Ana  ").await;

    wait_for_requests(&server, "POST", 1).await;
    let posts = requests(&server, "POST").await;
    let post = &posts[0];
    assert_eq!(post.url.query(), Some("on_conflict=id"));
    let header_of = |name: &str| {
        post.headers
            .get(name)
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(header_of("apikey"), KEY);
    assert_eq!(header_of("authorization"), "Bearer access-refresh-1");
    assert_eq!(header_of("content-type"), "application/json");
    assert_eq!(
        header_of("prefer"),
        "resolution=merge-duplicates,return=minimal"
    );
    let rows = body(post);
    assert_eq!(rows.len(), 1);
    let row = rows[0].as_object().unwrap();
    assert_eq!(row["id"], id);
    assert_eq!(row["account_id"], ACCOUNT);
    assert_eq!(row["name"], "Ana");
    assert_eq!(row["deleted"], false);
    assert!(row["updated_at"].as_i64().unwrap() > 1_600_000_000_000);
    assert!(!row.contains_key("dirty"));

    // Nothing is dirty any more, so another pass pushes nothing.
    sync_now(&server, &core).await;
    assert_eq!(requests(&server, "POST").await.len(), 1);
}

#[tokio::test]
async fn a_rename_and_a_delete_are_pushed_as_changes_to_the_same_row() {
    let (server, _remote, _dir, core) = signed_in().await;
    let id = create(&core, "Ana").await;
    sync_now(&server, &core).await;

    core.send(Command::RenameProfile {
        id: id.clone(),
        name: "Anna".into(),
    });
    wait_for(&core, "renamed", |s| names(s) == ["Anna"]).await;
    sync_now(&server, &core).await;
    core.send(Command::DeleteProfile { id: id.clone() });
    wait_for(&core, "deleted", |s| s.profiles.is_empty()).await;
    sync_now(&server, &core).await;

    let posts = requests(&server, "POST").await;
    let sent: Vec<_> = posts.iter().map(|p| body(p)[0].clone()).collect();
    assert_eq!(sent.len(), 3);
    assert_eq!(sent[1]["name"], "Anna");
    assert_eq!(sent[2]["deleted"], true);
    assert!(sent[1]["updated_at"].as_i64() > sent[0]["updated_at"].as_i64());
}

#[tokio::test]
async fn a_row_edited_while_its_push_is_in_flight_stays_dirty() {
    let server = MockServer::start().await;
    let remote = Remote::default();
    mount(&server, &remote, Duration::from_millis(600)).await;
    let dir = tempfile::tempdir().unwrap();
    let core = start(dir.path(), backend(&server));
    sign_in(&core).await;
    wait_for_requests(&server, "GET", 1).await;

    let id = create(&core, "Ana").await;
    core.send(Command::SyncNow);
    wait_for_requests(&server, "POST", 1).await;
    core.send(Command::RenameProfile {
        id,
        name: "Anna".into(),
    });

    // The first push finishes with the old name; the edit is still to be sent.
    wait_for_requests(&server, "POST", 2).await;
    let posts = requests(&server, "POST").await;
    assert_eq!(body(&posts[0])[0]["name"], "Ana");
    assert_eq!(body(&posts[1])[0]["name"], "Anna");
}

#[tokio::test]
async fn a_pulled_row_that_is_new_appears() {
    let server = MockServer::start().await;
    let remote = Remote::default();
    remote.set(vec![remote_row(
        "p1",
        "Bo",
        5,
        false,
        "2026-01-01T00:00:00+00:00",
    )]);
    mount(&server, &remote, Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let core = start(dir.path(), backend(&server));
    sign_in(&core).await;

    wait_for(&core, "the pulled profile", |s| names(s) == ["Bo"]).await;
    assert_eq!(core.state().profiles[0].id, "p1");
    // A pulled row is not pushed back.
    sync_now(&server, &core).await;
    assert!(requests(&server, "POST").await.is_empty());
}

#[tokio::test]
async fn a_pulled_row_older_than_the_local_one_is_ignored_and_a_newer_one_replaces_it() {
    let (server, remote, _dir, core) = signed_in().await;
    let id = create(&core, "Ana").await;
    sync_now(&server, &core).await;

    remote.set(vec![remote_row(
        &id,
        "Old",
        1,
        false,
        "2026-01-01T00:00:00+00:00",
    )]);
    sync_now(&server, &core).await;
    assert_eq!(names(&core.state()), ["Ana"]);

    let later = 9_000_000_000_000;
    remote.set(vec![remote_row(
        &id,
        "New",
        later,
        false,
        "2026-01-02T00:00:00+00:00",
    )]);
    sync_now(&server, &core).await;
    wait_for(&core, "the newer name", |s| names(s) == ["New"]).await;
}

#[tokio::test]
async fn a_pulled_row_marked_deleted_disappears_and_clears_the_active_profile() {
    let (server, remote, _dir, core) = signed_in().await;
    let id = create(&core, "Ana").await;
    core.send(Command::SelectProfile { id: id.clone() });
    wait_for(&core, "selected", |s| {
        s.active_profile.as_deref() == Some(&id)
    })
    .await;
    sync_now(&server, &core).await;

    let later = 9_000_000_000_000;
    remote.set(vec![remote_row(
        &id,
        "Ana",
        later,
        true,
        "2026-01-02T00:00:00+00:00",
    )]);
    sync_now(&server, &core).await;
    let state = wait_for(&core, "no profiles", |s| s.profiles.is_empty()).await;
    assert_eq!(state.active_profile, None);
}

#[tokio::test]
async fn the_second_pull_sends_the_stored_cursor() {
    let (server, remote, _dir, core) = signed_in().await;
    let first = requests(&server, "GET").await;
    let query = first[0].url.query().unwrap();
    assert!(query.contains("select=*"), "{query}");
    assert!(query.contains("order=server_updated_at.asc"), "{query}");
    assert!(query.contains("limit=1000"), "{query}");
    assert!(!query.contains("server_updated_at=gte"), "{query}");

    let cursor = "2026-01-02T03:04:05.5+00:00";
    remote.set(vec![
        remote_row("p1", "Bo", 5, false, "2026-01-01T00:00:00+00:00"),
        remote_row("p2", "Cy", 6, false, cursor),
    ]);
    sync_now(&server, &core).await;
    sync_now(&server, &core).await;

    let gets = requests(&server, "GET").await;
    let sent: Vec<_> = gets[2]
        .url
        .query_pairs()
        .filter(|(name, _)| name == "server_updated_at")
        .map(|(_, value)| value.into_owned())
        .collect();
    assert_eq!(sent, [format!("gte.{cursor}")]);
}

#[tokio::test]
async fn a_server_error_sets_offline_and_a_later_success_clears_it() {
    let (server, remote, _dir, core) = signed_in().await;
    assert!(!core.state().offline);

    remote.first_statuses.lock().unwrap().push(503);
    core.send(Command::SyncNow);
    wait_for(&core, "offline", |s| s.offline).await;

    // Creating a profile still works, and is pushed once the server is back.
    create(&core, "Ana").await;
    core.send(Command::SyncNow);
    wait_for(&core, "online", |s| !s.offline).await;
    wait_for_requests(&server, "POST", 1).await;
}

#[tokio::test]
async fn a_connection_failure_sets_offline_and_a_later_success_clears_it() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let address = listener.local_addr().unwrap();
    let server = MockServer::builder().listener(listener).start().await;
    let remote = Remote::default();
    mount(&server, &remote, Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let core = start(dir.path(), backend(&server));
    sign_in(&core).await;
    wait_for_requests(&server, "GET", 1).await;

    drop(server);
    core.send(Command::SyncNow);
    wait_for(&core, "offline", |s| s.offline).await;
    create(&core, "Ana").await;

    let server = MockServer::builder()
        .listener(TcpListener::bind(address).unwrap())
        .start()
        .await;
    mount_table(&server, &remote, Duration::ZERO).await;
    core.send(Command::SyncNow);
    wait_for(&core, "online", |s| !s.offline).await;
    wait_for_requests(&server, "POST", 1).await;
    assert_eq!(names(&core.state()), ["Ana"]);
}

#[tokio::test]
async fn a_401_refreshes_the_token_once_and_retries() {
    let server = MockServer::start().await;
    let remote = Remote::default();
    remote.first_statuses.lock().unwrap().push(401);
    mount(&server, &remote, Duration::ZERO).await;
    let dir = tempfile::tempdir().unwrap();
    let core = start(dir.path(), backend(&server));
    sign_in(&core).await;

    wait_for_requests(&server, "GET", 2).await;
    let all = server.received_requests().await.unwrap();
    let refreshes = all
        .iter()
        .filter(|r| r.url.query() == Some("grant_type=refresh_token"))
        .count();
    assert_eq!(refreshes, 1);
    let gets = requests(&server, "GET").await;
    assert_eq!(gets.len(), 2);
    let token = |r: &Request| {
        r.headers
            .get("authorization")
            .unwrap()
            .to_str()
            .unwrap()
            .to_string()
    };
    assert_eq!(token(&gets[0]), "Bearer access-refresh-1");
    assert_eq!(token(&gets[1]), "Bearer access-refresh-next");
    assert!(!core.state().offline);
}

#[tokio::test]
async fn three_quick_local_writes_cause_one_pass() {
    let (server, _remote, _dir, core) = signed_in().await;
    for name in ["Ana", "Bo", "Cy"] {
        core.send(Command::CreateProfile { name: name.into() });
    }
    wait_for(&core, "three profiles", |s| s.profiles.len() == 3).await;
    wait_for_requests(&server, "POST", 1).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    assert_eq!(requests(&server, "POST").await.len(), 1);
    assert_eq!(body(&requests(&server, "POST").await[0]).len(), 3);
    // The sign-in pass, and the one after the writes.
    assert_eq!(requests(&server, "GET").await.len(), 2);
}

#[tokio::test]
async fn deleting_the_active_profile_clears_it() {
    let (_server, _remote, _dir, core) = signed_in().await;
    let ana = create(&core, "Ana").await;
    let bo = create(&core, "Bo").await;

    core.send(Command::SelectProfile { id: ana.clone() });
    wait_for(&core, "Ana active", |s| {
        s.active_profile.as_deref() == Some(&ana)
    })
    .await;
    core.send(Command::SwitchProfile);
    wait_for(&core, "no active profile", |s| s.active_profile.is_none()).await;
    core.send(Command::SelectProfile { id: bo.clone() });
    wait_for(&core, "Bo active", |s| {
        s.active_profile.as_deref() == Some(&bo)
    })
    .await;

    // Deleting another profile leaves the active one.
    core.send(Command::DeleteProfile { id: ana });
    wait_for(&core, "Ana gone", |s| names(s) == ["Bo"]).await;
    assert_eq!(core.state().active_profile.as_deref(), Some(bo.as_str()));

    core.send(Command::DeleteProfile { id: bo });
    let state = wait_for(&core, "none left", |s| s.profiles.is_empty()).await;
    assert_eq!(state.active_profile, None);
}

#[tokio::test]
async fn profiles_are_listed_by_name() {
    let (_server, _remote, _dir, core) = signed_in().await;
    for name in ["cy", "Bo", "Ana"] {
        create(&core, name).await;
    }
    assert_eq!(names(&core.state()), ["Ana", "Bo", "cy"]);
}

#[tokio::test]
async fn an_empty_name_and_a_31_character_name_are_rejected() {
    let (server, _remote, _dir, core) = signed_in().await;
    let long = "x".repeat(31);
    for name in ["", "   ", long.as_str()] {
        core.send(Command::CreateProfile { name: name.into() });
        wait_for(&core, "a notice", |s| s.notice.is_some()).await;
        core.send(Command::DismissNotice);
        wait_for(&core, "no notice", |s| s.notice.is_none()).await;
    }
    assert!(core.state().profiles.is_empty());

    let ok = "x".repeat(30);
    let id = create(&core, &ok).await;
    core.send(Command::RenameProfile {
        id,
        name: long.clone(),
    });
    wait_for(&core, "a notice", |s| s.notice.is_some()).await;
    assert_eq!(names(&core.state()), [ok.as_str()]);

    tokio::time::sleep(Duration::from_millis(1500)).await;
    let posted: usize = requests(&server, "POST")
        .await
        .iter()
        .map(|r| body(r).len())
        .sum();
    assert_eq!(posted, 1);
}

#[tokio::test]
async fn a_profile_created_on_one_device_reaches_another_signed_in_to_the_account() {
    let (server, remote, _dir, core) = signed_in().await;
    create(&core, "Ana").await;
    wait_for_requests(&server, "POST", 1).await;
    // The server keeps what was pushed, and the other device pulls it.
    let mut pushed = body(&requests(&server, "POST").await[0]);
    pushed[0]["server_updated_at"] = json!("2026-01-01T00:00:00+00:00");
    remote.set(pushed);

    let other_dir = tempfile::tempdir().unwrap();
    let other = start(other_dir.path(), backend(&server));
    sign_in(&other).await;
    wait_for(&other, "Ana on the other device", |s| names(s) == ["Ana"]).await;
}

// The `addons` and `account_settings` tables.

const MANIFEST: &str = r#"{"id": "org.example.one", "version": "1.0.0", "name": "Example One",
    "types": ["movie"], "resources": ["catalog"], "catalogs": []}"#;

/// Everything the `addons` and `account_settings` tables of a server answer and receive.
struct Tables {
    addons: Remote,
    settings: Remote,
}

async fn table_requests(server: &MockServer, http_method: &str, table: &str) -> Vec<Request> {
    let all = server.received_requests().await.unwrap_or_default();
    let endpoint = format!("/rest/v1/{table}");
    all.into_iter()
        .filter(|r| r.method.as_str() == http_method && r.url.path() == endpoint)
        .collect()
}

async fn wait_for_table(server: &MockServer, http_method: &str, table: &str, count: usize) {
    for _ in 0..300 {
        if table_requests(server, http_method, table).await.len() >= count {
            return;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    panic!("timed out waiting for {count} {http_method} requests to {table}");
}

/// Auth, the three tables, and an **addon** at each of the given paths.
async fn mount_all(server: &MockServer, manifests: &[&str]) -> Tables {
    mount(server, &Remote::default(), Duration::ZERO).await;
    let tables = Tables {
        addons: Remote::default(),
        settings: Remote::default(),
    };
    for (name, remote) in [
        ("addons", &tables.addons),
        ("account_settings", &tables.settings),
    ] {
        Mock::given(method("POST"))
            .and(path(format!("/rest/v1/{name}")))
            .respond_with(ResponseTemplate::new(201))
            .mount(server)
            .await;
        Mock::given(method("GET"))
            .and(path(format!("/rest/v1/{name}")))
            .respond_with(remote.clone())
            .mount(server)
            .await;
    }
    for manifest in manifests {
        Mock::given(method("GET"))
            .and(path(*manifest))
            .respond_with(ResponseTemplate::new(200).set_body_string(MANIFEST))
            .mount(server)
            .await;
    }
    tables
}

/// Signed in after the first pass of the three tables, with these **addons** as defaults.
async fn signed_in_with(
    manifests: &[&str],
    defaults: Vec<String>,
    addons: Vec<Value>,
) -> (MockServer, Tables, tempfile::TempDir, Core) {
    let server = MockServer::start().await;
    let tables = mount_all(&server, manifests).await;
    tables.addons.set(addons);
    let dir = tempfile::tempdir().unwrap();
    let core = Core::start_with_options(
        dir.path().to_path_buf(),
        Some(backend(&server)),
        || {},
        defaults,
    );
    sign_in(&core).await;
    wait_for_table(&server, "GET", "account_settings", 1).await;
    (server, tables, dir, core)
}

fn addon_row(url: &str, deleted: bool, updated_at: i64, server_time: &str) -> Value {
    json!({
        "account_id": ACCOUNT, "url": url, "position": 0, "manifest_json": MANIFEST,
        "deleted": deleted, "updated_at": updated_at, "server_updated_at": server_time,
    })
}

fn settings_row(key: &str, updated_at: i64, server_time: &str) -> Value {
    json!({
        "account_id": ACCOUNT, "real_debrid_key": key, "audio_lang": "fra",
        "subtitle_lang": null, "updated_at": updated_at, "server_updated_at": server_time,
    })
}

async fn sync_tables(server: &MockServer, core: &Core) {
    let pulls = table_requests(server, "GET", "account_settings")
        .await
        .len();
    core.send(Command::SyncNow);
    wait_for_table(server, "GET", "account_settings", pulls + 1).await;
}

#[tokio::test]
async fn installing_an_addon_pushes_a_row_with_the_composite_conflict_key() {
    let (server, _tables, _dir, core) = signed_in_with(&["/a/manifest.json"], vec![], vec![]).await;
    let url = format!("{}/a/manifest.json", server.uri());
    core.send(Command::InstallAddon { url: url.clone() });
    wait_for(&core, "the addon", |s| s.addons.len() == 1).await;

    wait_for_table(&server, "POST", "addons", 1).await;
    let post = &table_requests(&server, "POST", "addons").await[0];
    let conflict: Vec<_> = post
        .url
        .query_pairs()
        .filter(|(k, _)| k == "on_conflict")
        .collect();
    assert_eq!(conflict[0].1, "account_id,url");
    let row = body(post).remove(0);
    assert_eq!(row["account_id"], ACCOUNT);
    assert_eq!(row["url"], url);
    assert_eq!(row["deleted"], false);
    assert_eq!(row["position"], 0);
    assert!(
        row["manifest_json"]
            .as_str()
            .unwrap()
            .contains("org.example.one")
    );
    assert!(!row.as_object().unwrap().contains_key("dirty"));
}

#[tokio::test]
async fn a_pulled_addon_appears_without_a_request_to_it_and_a_deleted_one_goes() {
    let url = "http://127.0.0.1:9/other/manifest.json";
    let (server, tables, _dir, core) = signed_in_with(
        &[],
        vec![],
        vec![addon_row(url, false, 5, "2026-01-01T00:00:00+00:00")],
    )
    .await;
    let state = wait_for(&core, "the pulled addon", |s| s.addons.len() == 1).await;
    assert_eq!(state.addons[0].url, url);
    assert_eq!(state.addons[0].name, "Example One");
    // A pulled row is not pushed back.
    sync_tables(&server, &core).await;
    assert!(table_requests(&server, "POST", "addons").await.is_empty());

    tables.addons.set(vec![addon_row(
        url,
        true,
        9_000_000_000_000,
        "2026-01-02T00:00:00+00:00",
    )]);
    sync_tables(&server, &core).await;
    wait_for(&core, "the addon gone", |s| s.addons.is_empty()).await;
}

#[tokio::test]
async fn removing_an_addon_pushes_it_as_deleted() {
    let (server, _tables, _dir, core) = signed_in_with(&["/a/manifest.json"], vec![], vec![]).await;
    let url = format!("{}/a/manifest.json", server.uri());
    core.send(Command::InstallAddon { url: url.clone() });
    wait_for(&core, "the addon", |s| s.addons.len() == 1).await;
    wait_for_table(&server, "POST", "addons", 1).await;
    core.send(Command::RemoveAddon { url });
    wait_for(&core, "no addon", |s| s.addons.is_empty()).await;

    wait_for_table(&server, "POST", "addons", 2).await;
    let post = &table_requests(&server, "POST", "addons").await[1];
    assert_eq!(body(post)[0]["deleted"], true);
}

#[tokio::test]
async fn saving_the_key_pushes_account_settings() {
    let (server, _tables, _dir, core) = signed_in_with(&[], vec![], vec![]).await;
    core.send(Command::SetRealDebridKey(Some("abc".into())));

    wait_for_table(&server, "POST", "account_settings", 1).await;
    let post = &table_requests(&server, "POST", "account_settings").await[0];
    let conflict: Vec<_> = post
        .url
        .query_pairs()
        .filter(|(k, _)| k == "on_conflict")
        .collect();
    assert_eq!(conflict[0].1, "account_id");
    let row = body(post).remove(0);
    assert_eq!(row["account_id"], ACCOUNT);
    assert_eq!(row["real_debrid_key"], "abc");
}

#[tokio::test]
async fn a_pulled_key_updates_the_settings_and_wakes_a_placeholder_addon() {
    let (server, tables, _dir, core) =
        signed_in_with(&["/abc/manifest.json"], vec![], vec![]).await;
    let template = format!("{}/{{real_debrid_key}}/manifest.json", server.uri());
    core.send(Command::InstallAddon {
        url: template.clone(),
    });
    let state = wait_for(&core, "a skipped addon", |s| {
        s.addons.len() == 1 && s.addons[0].skipped_reason.is_some()
    })
    .await;
    assert_eq!(state.addons[0].url, template);

    tables.settings.set(vec![settings_row(
        "abc",
        9_000_000_000_000,
        "2026-01-01T00:00:00+00:00",
    )]);
    sync_tables(&server, &core).await;
    let state = wait_for(&core, "the pulled key", |s| s.settings.key() == Some("abc")).await;
    assert_eq!(state.settings.audio_lang.as_deref(), Some("fra"));
    // Its manifest is fetched with the key, and the stored URL still has the placeholder.
    let state = wait_for(&core, "the addon woken", |s| {
        s.addons.len() == 1
            && s.addons[0].skipped_reason.is_none()
            && s.addons[0].name == "Example One"
    })
    .await;
    assert_eq!(state.addons[0].url, template);
}

#[tokio::test]
async fn a_first_pull_with_no_addon_rows_installs_the_default_addon() {
    let (server, _tables, _dir, core) = {
        let manifest = "/cinemeta/manifest.json";
        // The server's address is only known once it runs.
        let server = MockServer::start().await;
        let tables = mount_all(&server, &[manifest]).await;
        let dir = tempfile::tempdir().unwrap();
        let defaults = vec![format!("{}{manifest}", server.uri())];
        let core = Core::start_with_options(
            dir.path().to_path_buf(),
            Some(backend(&server)),
            || {},
            defaults,
        );
        sign_in(&core).await;
        (server, tables, dir, core)
    };
    wait_for(&core, "the default addon", |s| s.addons.len() == 1).await;
    wait_for_table(&server, "POST", "addons", 1).await;
}

#[tokio::test]
async fn a_first_pull_with_only_a_deleted_default_addon_installs_nothing() {
    let server = MockServer::start().await;
    let manifest = "/cinemeta/manifest.json";
    let tables = mount_all(&server, &[manifest]).await;
    let url = format!("{}{manifest}", server.uri());
    tables
        .addons
        .set(vec![addon_row(&url, true, 5, "2026-01-01T00:00:00+00:00")]);
    let dir = tempfile::tempdir().unwrap();
    let core = Core::start_with_options(
        dir.path().to_path_buf(),
        Some(backend(&server)),
        || {},
        vec![url],
    );
    sign_in(&core).await;
    wait_for_table(&server, "GET", "addons", 1).await;
    tokio::time::sleep(Duration::from_millis(500)).await;

    assert!(core.state().addons.is_empty());
    let asked = server.received_requests().await.unwrap();
    assert!(asked.iter().all(|r| r.url.path() != manifest));
    assert!(table_requests(&server, "POST", "addons").await.is_empty());
}

#[tokio::test]
async fn a_pushed_addon_url_never_holds_the_key() {
    let (server, _tables, _dir, core) =
        signed_in_with(&["/SECRET/manifest.json"], vec![], vec![]).await;
    core.send(Command::SetRealDebridKey(Some("SECRET".into())));
    // Once as the placeholder, once pasted with the key in it.
    let template = format!("{}/{{real_debrid_key}}/manifest.json", server.uri());
    core.send(Command::InstallAddon { url: template });
    core.send(Command::InstallAddon {
        url: format!("{}/SECRET/manifest.json", server.uri()),
    });
    wait_for(&core, "the addon", |s| s.addons.len() == 1).await;
    wait_for_table(&server, "POST", "addons", 1).await;
    tokio::time::sleep(Duration::from_millis(1500)).await;

    for post in table_requests(&server, "POST", "addons").await {
        for row in body(&post) {
            let url = row["url"].as_str().unwrap();
            assert!(!url.contains("SECRET"), "{url}");
            assert!(url.contains("{real_debrid_key}"), "{url}");
        }
    }
}

#[tokio::test]
async fn a_pulled_removal_is_not_undone_by_a_refresh_still_running() {
    let (server, tables, _dir, core) = {
        let server = MockServer::start().await;
        let tables = mount_all(&server, &[]).await;
        // The manifest of the placeholder **addon** answers late.
        Mock::given(method("GET"))
            .and(path("/abc/manifest.json"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_string(MANIFEST)
                    .set_delay(Duration::from_millis(800)),
            )
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let core = Core::start_with_options(
            dir.path().to_path_buf(),
            Some(backend(&server)),
            || {},
            Vec::new(),
        );
        sign_in(&core).await;
        wait_for_table(&server, "GET", "account_settings", 1).await;
        (server, tables, dir, core)
    };
    let template = format!("{}/{{real_debrid_key}}/manifest.json", server.uri());
    core.send(Command::InstallAddon {
        url: template.clone(),
    });
    wait_for(&core, "a skipped addon", |s| s.addons.len() == 1).await;

    // The key arrives and starts the slow refresh; then the **addon** is removed elsewhere.
    tables.settings.set(vec![settings_row(
        "abc",
        9_000_000_000_000,
        "2026-01-01T00:00:00+00:00",
    )]);
    sync_tables(&server, &core).await;
    wait_for(&core, "the key", |s| s.settings.key() == Some("abc")).await;
    tables.addons.set(vec![addon_row(
        &template,
        true,
        9_000_000_000_001,
        "2026-01-02T00:00:00+00:00",
    )]);
    sync_tables(&server, &core).await;
    wait_for(&core, "the addon gone", |s| s.addons.is_empty()).await;

    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert!(core.state().addons.is_empty());
}

// Per-profile history and library: the `watch_progress` and `library_items` tables.

use std::sync::atomic::{AtomicU64, Ordering};

/// One table of a fake Supabase: answers a GET with its rows and merges what a POST sends, as
/// the server's row guard does: a row older than the stored one is ignored. Every change is
/// stamped with a later `server_updated_at`.
#[derive(Clone)]
struct Fake {
    rows: Arc<Mutex<Vec<Value>>>,
    key: &'static [&'static str],
}

static STAMP: AtomicU64 = AtomicU64::new(1);

impl Fake {
    fn new(key: &'static [&'static str]) -> Fake {
        Fake {
            rows: Arc::default(),
            key,
        }
    }

    fn put(&self, mut row: Value) {
        let same = |a: &Value, b: &Value| self.key.iter().all(|name| a[*name] == b[*name]);
        let mut rows = self.rows.lock().unwrap();
        if let Some(index) = rows.iter().position(|old| same(old, &row)) {
            if row["updated_at"].as_i64() < rows[index]["updated_at"].as_i64() {
                return;
            }
            rows.remove(index);
        }
        let stamp = STAMP.fetch_add(1, Ordering::SeqCst);
        row["server_updated_at"] = json!(format!("2026-01-01T00:00:00.{stamp:06}+00:00"));
        rows.push(row);
    }

    fn rows(&self) -> Vec<Value> {
        self.rows.lock().unwrap().clone()
    }
}

impl Respond for Fake {
    fn respond(&self, request: &Request) -> ResponseTemplate {
        if request.method.as_str() == "POST" {
            for row in body(request) {
                self.put(row);
            }
            return ResponseTemplate::new(201);
        }
        ResponseTemplate::new(200).set_body_json(self.rows())
    }
}

struct Fakes {
    profiles: Fake,
    addons: Fake,
    progress: Fake,
    library: Fake,
}

const FILM_MANIFEST: &str = r#"{"id": "org.example.film", "version": "1.0.0", "name": "Film",
    "types": ["movie"], "resources": ["meta", "stream"], "catalogs": []}"#;

/// A server with Auth, the `profiles`, `addons`, `watch_progress` and `library_items` tables,
/// and an **addon** that knows the film `tt1`.
async fn film_server() -> (MockServer, Fakes) {
    let server = MockServer::start().await;
    for (grant, refresh_token) in [("password", "refresh-1"), ("refresh_token", "refresh-next")] {
        Mock::given(method("POST"))
            .and(path("/auth/v1/token"))
            .and(query_param("grant_type", grant))
            .respond_with(tokens(refresh_token))
            .mount(&server)
            .await;
    }
    let fakes = Fakes {
        profiles: Fake::new(&["id"]),
        addons: Fake::new(&["account_id", "url"]),
        progress: Fake::new(&["profile_id", "video_id"]),
        library: Fake::new(&["profile_id", "meta_id"]),
    };
    for (name, fake) in [
        ("profiles", &fakes.profiles),
        ("addons", &fakes.addons),
        ("watch_progress", &fakes.progress),
        ("library_items", &fakes.library),
    ] {
        for http_method in ["GET", "POST"] {
            Mock::given(method(http_method))
                .and(path(format!("/rest/v1/{name}")))
                .respond_with(fake.clone())
                .mount(&server)
                .await;
        }
    }
    let answers = [
        ("/film/manifest.json", FILM_MANIFEST),
        (
            "/film/meta/movie/tt1.json",
            r#"{"meta": {"id": "tt1", "type": "movie", "name": "A Film"}}"#,
        ),
        (
            "/film/stream/movie/tt1.json",
            r#"{"streams": [{"name": "Direct", "url": "https://cdn.example/Film.mkv"}]}"#,
        ),
    ];
    for (request_path, answer) in answers {
        Mock::given(method("GET"))
            .and(path(request_path))
            .respond_with(ResponseTemplate::new(200).set_body_string(answer))
            .mount(&server)
            .await;
    }
    (server, fakes)
}

/// Signed in to the account of `film_server`, with the film **addon** installed.
async fn film_device(server: &MockServer, dir: &Path) -> Core {
    let defaults = vec![format!("{}/film/manifest.json", server.uri())];
    let core = Core::start_with_options(dir.to_path_buf(), Some(backend(server)), || {}, defaults);
    sign_in(&core).await;
    wait_for(&core, "the film addon", |s| s.addons.len() == 1).await;
    core
}

async fn select(core: &Core, id: &str) {
    wait_for(core, "the profile is listed", |s| {
        s.profiles.iter().any(|p| p.id == id)
    })
    .await;
    core.send(Command::SelectProfile { id: id.into() });
    wait_for(core, "the profile is active", |s| {
        s.active_profile.as_deref() == Some(id)
    })
    .await;
}

/// A device with two **profiles**, the first active, and the film open.
async fn device_with_two_profiles() -> (MockServer, Fakes, tempfile::TempDir, Core, String, String)
{
    let (server, fakes) = film_server().await;
    let dir = tempfile::tempdir().unwrap();
    let core = film_device(&server, dir.path()).await;
    let ana = create(&core, "Ana").await;
    let bo = create(&core, "Bo").await;
    select(&core, &ana).await;
    core.send(Command::OpenTitle {
        meta_type: "movie".into(),
        meta_id: "tt1".into(),
    });
    wait_for(&core, "the film", |s| {
        s.details
            .as_ref()
            .is_some_and(|d| matches!(d.meta, streem_core::Load::Ready(_)))
    })
    .await;
    (server, fakes, dir, core, ana, bo)
}

async fn start_playing(core: &Core) -> Arc<State> {
    // The streams of an earlier `start_playing` are still listed.
    if core
        .state()
        .details
        .as_ref()
        .is_some_and(|d| d.streams.is_none())
    {
        core.send(Command::LoadStreams {
            video_id: "tt1".into(),
        });
    }
    wait_for(core, "the streams", |s| {
        s.details
            .as_ref()
            .and_then(|d| d.streams.as_ref())
            .is_some_and(|list| {
                list.groups.iter().any(|group| {
                    matches!(&group.streams, streem_core::Load::Ready(items) if !items.is_empty())
                })
            })
    })
    .await;
    core.send(Command::Play {
        addon_id: "org.example.film".into(),
        stream_index: 0,
    });
    wait_for(core, "playback", |s| s.playback.is_some()).await
}

fn report(position_secs: f64) -> Command {
    Command::ReportPlayback(streem_core::PlaybackReport {
        position_secs,
        duration_secs: 1000.0,
        buffering: false,
        ended: false,
        failed: None,
    })
}

/// Plays the film up to `position_secs` and stops.
async fn watch(core: &Core, position_secs: f64) {
    start_playing(core).await;
    core.send(report(position_secs));
    core.send(Command::StopPlayback);
    wait_for(core, "stopped", |s| s.playback.is_none()).await;
}

fn continue_positions(state: &State) -> Vec<f64> {
    state
        .continue_watching
        .iter()
        .map(|item| item.position_secs)
        .collect()
}

fn progress_row(profile: &str, position_secs: f64, updated_at: i64) -> Value {
    json!({
        "account_id": ACCOUNT, "profile_id": profile, "video_id": "tt1", "meta_id": "tt1",
        "meta_type": "movie", "name": "A Film", "poster": null,
        "position_secs": position_secs, "duration_secs": 1000.0, "deleted": false,
        "updated_at": updated_at,
    })
}

fn library_row(profile: &str, updated_at: i64) -> Value {
    json!({
        "account_id": ACCOUNT, "profile_id": profile, "meta_id": "tt1", "meta_type": "movie",
        "name": "A Film", "poster": null, "deleted": false, "updated_at": updated_at,
    })
}

/// Asks for a pass and waits until it has pulled the last table.
async fn sync_all(server: &MockServer, core: &Core) {
    let pulls = table_requests(server, "GET", "library_items").await.len();
    core.send(Command::SyncNow);
    wait_for_table(server, "GET", "library_items", pulls + 1).await;
}

/// Long enough for the answer of the disk to a pull to have come.
async fn settle() {
    tokio::time::sleep(Duration::from_millis(300)).await;
}

const LATER: i64 = 9_000_000_000_000;

#[tokio::test]
async fn progress_saved_under_one_profile_is_not_continued_under_another() {
    let (_server, _fakes, _dir, core, ana, bo) = device_with_two_profiles().await;
    watch(&core, 600.0).await;
    wait_for(&core, "Ana continues", |s| continue_positions(s) == [600.0]).await;

    select(&core, &bo).await;
    settle().await;
    assert!(core.state().continue_watching.is_empty());

    select(&core, &ana).await;
    wait_for(&core, "Ana continues again", |s| {
        continue_positions(s) == [600.0]
    })
    .await;
}

#[tokio::test]
async fn a_library_item_added_under_one_profile_is_not_in_the_library_of_another() {
    let (_server, _fakes, _dir, core, ana, bo) = device_with_two_profiles().await;
    core.send(Command::AddToLibrary);
    wait_for(&core, "in Ana's library", |s| {
        s.library.len() == 1 && s.details.as_ref().is_some_and(|d| d.in_library)
    })
    .await;

    select(&core, &bo).await;
    let state = core.state();
    assert!(state.library.is_empty());
    assert!(!state.details.as_ref().unwrap().in_library);
    settle().await;
    let state = core.state();
    assert!(state.library.is_empty());
    assert!(!state.details.as_ref().unwrap().in_library);

    select(&core, &ana).await;
    wait_for(&core, "in Ana's library again", |s| {
        s.library.len() == 1 && s.details.as_ref().is_some_and(|d| d.in_library)
    })
    .await;
}

#[tokio::test]
async fn with_no_active_profile_both_lists_are_empty_and_nothing_is_saved() {
    let (server, fakes, _dir, core, _ana, _bo) = device_with_two_profiles().await;
    watch(&core, 600.0).await;
    core.send(Command::AddToLibrary);
    wait_for(&core, "both lists filled", |s| {
        s.library.len() == 1 && s.continue_watching.len() == 1
    })
    .await;
    sync_all(&server, &core).await;
    let (progress, library) = (fakes.progress.rows().len(), fakes.library.rows().len());

    core.send(Command::SwitchProfile);
    let state = wait_for(&core, "no profile", |s| s.active_profile.is_none()).await;
    assert!(state.library.is_empty() && state.continue_watching.is_empty());

    // Nothing is saved: neither a library change nor what plays.
    core.send(Command::RemoveFromLibrary {
        meta_id: "tt1".into(),
    });
    core.send(Command::DismissContinue {
        meta_id: "tt1".into(),
    });
    watch(&core, 700.0).await;
    core.send(Command::AddToLibrary);
    sync_all(&server, &core).await;
    sync_all(&server, &core).await;
    let state = core.state();
    assert!(state.library.is_empty() && state.continue_watching.is_empty());
    assert_eq!(fakes.progress.rows().len(), progress);
    assert_eq!(fakes.library.rows().len(), library);
    assert_eq!(fakes.progress.rows()[0]["position_secs"], 600.0);
    assert_eq!(fakes.progress.rows()[0]["deleted"], false);
    assert_eq!(fakes.library.rows()[0]["deleted"], false);
}

#[tokio::test]
async fn a_save_pushes_a_row_with_the_active_profile_and_the_composite_conflict_key() {
    let (server, _fakes, _dir, core, ana, _bo) = device_with_two_profiles().await;
    watch(&core, 600.0).await;
    core.send(Command::AddToLibrary);

    wait_for_table(&server, "POST", "watch_progress", 1).await;
    wait_for_table(&server, "POST", "library_items", 1).await;
    let conflict = |request: &Request| {
        request
            .url
            .query_pairs()
            .find(|(name, _)| name == "on_conflict")
            .map(|(_, value)| value.into_owned())
    };
    let post = table_requests(&server, "POST", "watch_progress")
        .await
        .remove(0);
    assert_eq!(conflict(&post).as_deref(), Some("profile_id,video_id"));
    let row = body(&post).remove(0);
    assert_eq!(row["profile_id"], ana);
    assert_eq!(row["account_id"], ACCOUNT);
    assert_eq!(row["video_id"], "tt1");
    assert_eq!(row["position_secs"], 600.0);
    assert_eq!(row["deleted"], false);
    assert!(!row.as_object().unwrap().contains_key("dirty"));
    let post = table_requests(&server, "POST", "library_items")
        .await
        .remove(0);
    assert_eq!(conflict(&post).as_deref(), Some("profile_id,meta_id"));
    assert_eq!(body(&post)[0]["profile_id"], ana);
}

#[tokio::test]
async fn a_pulled_row_of_the_active_profile_appears_and_one_of_another_does_not_change_state() {
    let (server, fakes, _dir, core, ana, bo) = device_with_two_profiles().await;
    let before = core.state();

    fakes.progress.put(progress_row(&bo, 300.0, LATER));
    fakes.library.put(library_row(&bo, LATER));
    sync_all(&server, &core).await;
    settle().await;
    assert_eq!(*core.state(), *before);

    fakes.progress.put(progress_row(&ana, 400.0, LATER));
    fakes.library.put(library_row(&ana, LATER));
    sync_all(&server, &core).await;
    wait_for(&core, "Ana's rows", |s| {
        continue_positions(s) == [400.0] && s.library.len() == 1
    })
    .await;
    assert!(core.state().details.as_ref().unwrap().in_library);

    // Bo's rows were kept, and show once Bo is chosen.
    select(&core, &bo).await;
    wait_for(&core, "Bo's rows", |s| {
        continue_positions(s) == [300.0] && s.library.len() == 1
    })
    .await;
}

#[tokio::test]
async fn a_pulled_row_replaces_the_local_position_only_when_it_is_newer() {
    let (server, fakes, _dir, core, ana, _bo) = device_with_two_profiles().await;
    watch(&core, 600.0).await;
    wait_for(&core, "saved", |s| continue_positions(s) == [600.0]).await;
    wait_for_table(&server, "POST", "watch_progress", 1).await;

    fakes.progress.rows.lock().unwrap().clear();
    fakes.progress.put(progress_row(&ana, 100.0, 1));
    sync_all(&server, &core).await;
    settle().await;
    assert_eq!(continue_positions(&core.state()), [600.0]);

    fakes.progress.rows.lock().unwrap().clear();
    fakes.progress.put(progress_row(&ana, 200.0, LATER));
    sync_all(&server, &core).await;
    wait_for(&core, "the newer position", |s| {
        continue_positions(s) == [200.0]
    })
    .await;
}

#[tokio::test]
async fn play_resumes_from_a_position_that_arrived_by_sync() {
    let (server, fakes, _dir, core, ana, _bo) = device_with_two_profiles().await;
    fakes.progress.put(progress_row(&ana, 400.0, LATER));
    sync_all(&server, &core).await;
    wait_for(&core, "the pulled position", |s| {
        continue_positions(s) == [400.0]
    })
    .await;

    let state = start_playing(&core).await;

    assert_eq!(
        state
            .playback
            .as_ref()
            .unwrap()
            .seek
            .as_ref()
            .unwrap()
            .position_secs,
        400.0
    );
}

#[tokio::test]
async fn a_pull_during_playback_of_the_same_video_causes_no_seek() {
    let (server, fakes, _dir, core, ana, _bo) = device_with_two_profiles().await;
    start_playing(&core).await;
    core.send(report(50.0));

    fakes.progress.put(progress_row(&ana, 700.0, LATER));
    sync_all(&server, &core).await;
    wait_for(&core, "the pulled position listed", |s| {
        continue_positions(s) == [700.0]
    })
    .await;
    let playing = core.state().playback.clone().unwrap();
    assert_eq!(playing.seek, None);
    assert_eq!(playing.position_secs, 50.0);

    // The player's next save is the most recent change, so it wins everywhere.
    core.send(report(800.0));
    core.send(Command::StopPlayback);
    wait_for(&core, "the local position", |s| {
        continue_positions(s) == [800.0]
    })
    .await;
    for _ in 0..300 {
        if fakes.progress.rows()[0]["position_secs"] == 800.0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    let pushed = fakes.progress.rows().remove(0);
    assert_eq!(pushed["position_secs"], 800.0);
    assert!(pushed["updated_at"].as_i64().unwrap() > LATER);
}

#[tokio::test]
async fn the_same_profile_on_two_devices_keeps_the_most_recent_save() {
    let (server, fakes, _dir, one, ana, _bo) = device_with_two_profiles().await;
    wait_for_table(&server, "POST", "profiles", 1).await;
    let other_dir = tempfile::tempdir().unwrap();
    let two = film_device(&server, other_dir.path()).await;
    sync_all(&server, &two).await;
    select(&two, &ana).await;
    for core in [&one, &two] {
        core.send(Command::OpenTitle {
            meta_type: "movie".into(),
            meta_id: "tt1".into(),
        });
    }
    wait_for(&two, "the film", |s| {
        s.details
            .as_ref()
            .is_some_and(|d| matches!(d.meta, streem_core::Load::Ready(_)))
    })
    .await;

    watch(&one, 300.0).await;
    wait_for_table(&server, "POST", "watch_progress", 1).await;
    sync_all(&server, &two).await;
    wait_for(&two, "the first save", |s| continue_positions(s) == [300.0]).await;

    watch(&two, 500.0).await;
    wait_for(&two, "the second save", |s| {
        continue_positions(s) == [500.0]
    })
    .await;
    for _ in 0..300 {
        if fakes.progress.rows()[0]["position_secs"] == 500.0 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(fakes.progress.rows()[0]["position_secs"], 500.0);
    sync_all(&server, &one).await;
    wait_for(&one, "the second save", |s| {
        continue_positions(s) == [500.0]
    })
    .await;
}

#[tokio::test]
async fn choosing_another_profile_while_playing_stops_and_saves_under_the_first() {
    let (_server, _fakes, _dir, core, ana, bo) = device_with_two_profiles().await;
    start_playing(&core).await;
    core.send(report(600.0));

    core.send(Command::SelectProfile { id: bo.clone() });
    wait_for(&core, "Bo active and nothing playing", |s| {
        s.active_profile.as_deref() == Some(bo.as_str()) && s.playback.is_none()
    })
    .await;
    settle().await;
    assert!(core.state().continue_watching.is_empty());

    select(&core, &ana).await;
    wait_for(&core, "Ana continues", |s| continue_positions(s) == [600.0]).await;
}

#[tokio::test]
async fn an_override_is_pushed_with_its_profile_row() {
    let (server, _remote, _dir, core) = signed_in().await;
    let id = create(&core, "Ana").await;
    sync_now(&server, &core).await;
    let posts = requests(&server, "POST").await.len();

    core.send(Command::SetOverride {
        profile_id: id.clone(),
        setting: OverrideSetting::AudioLang,
        value: Some("jpn".into()),
    });
    wait_for_requests(&server, "POST", posts + 1).await;
    let posts = requests(&server, "POST").await;
    let row = &body(posts.last().unwrap())[0];
    assert_eq!(row["id"], id);
    assert_eq!(row["audio_lang"], "jpn");
    assert_eq!(row["real_debrid_key"], Value::Null);
}

#[tokio::test]
async fn a_pulled_override_changes_the_settings_of_the_active_profile() {
    let (server, remote, _dir, core) = signed_in().await;
    let id = create(&core, "Ana").await;
    core.send(Command::SelectProfile { id: id.clone() });
    sync_now(&server, &core).await;

    let mut row = remote_row(&id, "Ana", i64::MAX / 2, false, "2030-01-01T00:00:00+00:00");
    row["real_debrid_key"] = json!("PULLEDKEY");
    row["subtitle_lang"] = json!("off");
    remote.set(vec![row]);
    sync_now(&server, &core).await;
    let state = wait_for(&core, "the pulled override", |s| {
        s.settings.key() == Some("PULLEDKEY")
    })
    .await;
    assert_eq!(state.account_settings.key(), None);
    assert_eq!(state.settings.subtitle_lang, None);
}
