//! The sync engine: one pass pushes the rows changed on this device, then pulls the rows
//! changed elsewhere. Each synced table is described by data in [`SYNC_TABLES`]; nothing here
//! knows what a **profile** is.

use serde_json::{Map, Value};

use super::rest::{Rest, RestError};
use crate::store::{Store, StoreError};

/// What a column holds. `Bool` is 0 or 1 locally and true or false remotely.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kind {
    Text,
    Integer,
    Real,
    Bool,
}

/// A synced table. The local table has the same columns plus `dirty`, and `updated_at` must be
/// one of them: it is what tells a newer change from an older one.
pub(crate) struct SyncTable {
    pub(crate) name: &'static str,
    /// The primary key columns.
    pub(crate) key: &'static [&'static str],
    pub(crate) columns: &'static [(&'static str, Kind)],
}

pub(crate) const SYNC_TABLES: &[SyncTable] = &[
    SyncTable {
        name: "profiles",
        key: &["id"],
        columns: &[
            ("id", Kind::Text),
            ("account_id", Kind::Text),
            ("name", Kind::Text),
            ("real_debrid_key", Kind::Text),
            ("audio_lang", Kind::Text),
            ("subtitle_lang", Kind::Text),
            ("updated_at", Kind::Integer),
            ("deleted", Kind::Bool),
        ],
    },
    // The `url` is the template with `{real_debrid_key}`, never the resolved URL.
    SyncTable {
        name: "addons",
        key: &["account_id", "url"],
        columns: &[
            ("account_id", Kind::Text),
            ("url", Kind::Text),
            ("position", Kind::Integer),
            ("manifest_json", Kind::Text),
            ("updated_at", Kind::Integer),
            ("deleted", Kind::Bool),
        ],
    },
    // shortcut: account settings sync as one row, split per setting if simultaneous edits get lost
    SyncTable {
        name: "account_settings",
        key: &["account_id"],
        columns: &[
            ("account_id", Kind::Text),
            ("real_debrid_key", Kind::Text),
            ("audio_lang", Kind::Text),
            ("subtitle_lang", Kind::Text),
            ("updated_at", Kind::Integer),
        ],
    },
    SyncTable {
        name: "watch_progress",
        key: &["profile_id", "video_id"],
        columns: &[
            ("account_id", Kind::Text),
            ("profile_id", Kind::Text),
            ("video_id", Kind::Text),
            ("meta_id", Kind::Text),
            ("meta_type", Kind::Text),
            ("name", Kind::Text),
            ("poster", Kind::Text),
            ("position_secs", Kind::Real),
            ("duration_secs", Kind::Real),
            ("updated_at", Kind::Integer),
            ("deleted", Kind::Bool),
        ],
    },
    SyncTable {
        name: "library_items",
        key: &["profile_id", "meta_id"],
        columns: &[
            ("account_id", Kind::Text),
            ("profile_id", Kind::Text),
            ("meta_id", Kind::Text),
            ("meta_type", Kind::Text),
            ("name", Kind::Text),
            ("poster", Kind::Text),
            ("updated_at", Kind::Integer),
            ("deleted", Kind::Bool),
        ],
    },
];

/// A row as it travels: a JSON object.
pub(crate) type Row = Map<String, Value>;

/// What one pass found out.
#[derive(Default)]
pub(crate) struct Outcome {
    /// Whether the backend could be reached, when the pass learned it.
    pub(crate) offline: Option<bool>,
    /// The tables whose local rows were changed by the pull.
    pub(crate) changed: Vec<&'static str>,
    /// The tables that were pushed and pulled without a failure.
    pub(crate) pulled: Vec<&'static str>,
    /// The server refused the saved session.
    pub(crate) rejected: bool,
}

/// Runs one pass over every table, in order. It ends early when the backend cannot be reached.
pub(crate) async fn run_pass(rest: &Rest, store: &Store, account_id: &str) -> Outcome {
    let mut outcome = Outcome::default();
    for table in SYNC_TABLES {
        match sync_table(rest, store, account_id, table).await {
            Ok(changed) => {
                outcome.offline = Some(false);
                outcome.pulled.push(table.name);
                if changed {
                    outcome.changed.push(table.name);
                }
            }
            Err(Failure::Rest(RestError::Offline)) => {
                outcome.offline = Some(true);
                break;
            }
            Err(Failure::Rest(RestError::Rejected)) => {
                outcome.rejected = true;
                break;
            }
            Err(Failure::Rest(RestError::SignedOut)) => break,
            // The server refused it, or the disk failed; the other tables may still work.
            Err(Failure::Rest(RestError::Failed) | Failure::Store) => {}
        }
    }
    outcome
}

enum Failure {
    Rest(RestError),
    Store,
}

impl From<RestError> for Failure {
    fn from(error: RestError) -> Failure {
        Failure::Rest(error)
    }
}

impl From<StoreError> for Failure {
    fn from(_: StoreError) -> Failure {
        Failure::Store
    }
}

/// Runs a disk call on a blocking thread.
async fn blocking<T: Send + 'static>(
    store: &Store,
    work: impl FnOnce(&Store) -> Result<T, StoreError> + Send + 'static,
) -> Result<T, Failure> {
    let store = store.clone();
    match tokio::task::spawn_blocking(move || work(&store)).await {
        Ok(done) => Ok(done?),
        Err(_) => Err(Failure::Store),
    }
}

/// Pushes, then pulls. Returns whether the pull changed any local row.
async fn sync_table(
    rest: &Rest,
    store: &Store,
    account_id: &str,
    table: &'static SyncTable,
) -> Result<bool, Failure> {
    let dirty = blocking(store, move |store| store.dirty_rows(table)).await?;
    if !dirty.is_empty() {
        let rows: Vec<Value> = dirty.iter().cloned().map(Value::Object).collect();
        rest.upsert(table.name, table.key, &rows).await?;
        // Only the rows still as they were sent are clean; one edited meanwhile stays dirty.
        blocking(store, move |store| store.mark_clean(table, &dirty)).await?;
    }

    let mut changed = false;
    let mut cursor = blocking(store, move |store| store.cursor(table)).await?;
    loop {
        let rows = rest.select(table.name, cursor.as_deref()).await?;
        let full_page = rows.len() >= 1000;
        let next = rows
            .iter()
            .rev()
            .find_map(|row| row.get("server_updated_at")?.as_str())
            .map(str::to_string);
        let account = account_id.to_string();
        let new_cursor = next.clone().or_else(|| cursor.clone());
        let saved = new_cursor.clone();
        changed |= blocking(store, move |store| {
            store.apply_remote(table, &account, &rows, saved.as_deref())
        })
        .await?;
        // shortcut: 1000 rows that share one server_updated_at cannot be paged past, split the
        // push into smaller batches when a table can get that many rows in one transaction
        if !full_page || new_cursor == cursor {
            return Ok(changed);
        }
        cursor = new_cursor;
    }
}
