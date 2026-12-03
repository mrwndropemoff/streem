//! Local SQLite storage. One file, `streem.db`, in the data directory.
//!
//! Every function here blocks; callers run them inside `tokio::task::spawn_blocking`.

use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::types::Value as Sql;
use rusqlite::{Connection, OptionalExtension, params, params_from_iter};
use serde_json::Value;

use crate::backend::sync::{Kind, Row, SyncTable};
use crate::settings::{OverrideSetting, Overrides, Settings};

use crate::{ContinueItem, LibraryItem, Profile};

/// The **account** rows belong to while the sync backend is not configured, and that rows
/// written before sign-in existed belong to.
pub const LOCAL_ACCOUNT: &str = "local";

/// Applied in order. The schema version is the number of entries already applied
/// (`PRAGMA user_version`). Append new migrations at the end; never edit an old one.
const MIGRATIONS: &[&str] = &[
    // 1: the installed **addons**. `deleted`, `dirty` and `updated_at` are used by sync.
    "CREATE TABLE addons (
        account_id    TEXT    NOT NULL,
        url           TEXT    NOT NULL,
        position      INTEGER NOT NULL,
        manifest_json TEXT    NOT NULL,
        updated_at    INTEGER NOT NULL,
        deleted       INTEGER NOT NULL DEFAULT 0,
        dirty         INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (account_id, url)
    )",
    // 2: the library. `deleted`, `dirty` and `updated_at` are used by sync.
    "CREATE TABLE library_items (
        account_id TEXT    NOT NULL,
        profile_id TEXT    NOT NULL,
        meta_id    TEXT    NOT NULL,
        meta_type  TEXT    NOT NULL,
        name       TEXT    NOT NULL,
        poster     TEXT,
        updated_at INTEGER NOT NULL,
        deleted    INTEGER NOT NULL DEFAULT 0,
        dirty      INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (profile_id, meta_id)
    )",
    // 3: the **account**'s settings, one row per **account**. `dirty` and `updated_at` are
    // used by sync.
    "CREATE TABLE account_settings (
        account_id      TEXT PRIMARY KEY,
        real_debrid_key TEXT,
        audio_lang      TEXT,
        subtitle_lang   TEXT,
        updated_at      INTEGER,
        dirty           INTEGER
    )",
    // 4: facts about this device's copy, such as which **account** its rows belong to.
    "CREATE TABLE local_state (
        key   TEXT PRIMARY KEY,
        value TEXT
    )",
    // 5: the **profiles** of the **account**, and how far each synced table was pulled.
    // `deleted`, `dirty` and `updated_at` are used by sync. The other columns are the
    // remote ones; the last three are the **profile**'s **overrides**.
    "CREATE TABLE profiles (
        id              TEXT PRIMARY KEY,
        account_id      TEXT    NOT NULL,
        name            TEXT    NOT NULL,
        real_debrid_key TEXT,
        audio_lang      TEXT,
        subtitle_lang   TEXT,
        updated_at      INTEGER NOT NULL,
        deleted         INTEGER NOT NULL DEFAULT 0,
        dirty           INTEGER NOT NULL DEFAULT 0
    );
    CREATE TABLE sync_cursor (
        table_name TEXT PRIMARY KEY,
        cursor     TEXT
    )",
    // 6: `account_settings` has one row per **account**, keyed by the signed-in user id, so the
    // row of the local **account** goes. The columns already match the remote ones.
    "DELETE FROM account_settings WHERE account_id = 'local'",
    // 7: how far each **profile** got in each video. The columns are the remote ones, plus
    // `dirty`, which is used by sync.
    "CREATE TABLE watch_progress (
        account_id    TEXT    NOT NULL,
        profile_id    TEXT    NOT NULL,
        video_id      TEXT    NOT NULL,
        meta_id       TEXT    NOT NULL,
        meta_type     TEXT    NOT NULL,
        name          TEXT    NOT NULL,
        poster        TEXT,
        position_secs REAL    NOT NULL,
        duration_secs REAL    NOT NULL,
        updated_at    INTEGER NOT NULL,
        deleted       INTEGER NOT NULL DEFAULT 0,
        dirty         INTEGER NOT NULL DEFAULT 0,
        PRIMARY KEY (profile_id, video_id)
    )",
    // 8: the history and the library of a **profile** belong to it. Rows written before
    // **profiles** existed belong to none and go. The columns already match the remote ones.
    "DELETE FROM watch_progress WHERE profile_id = 'local';
     DELETE FROM library_items WHERE profile_id = 'local'",
];

/// The tables holding an **account**'s data, emptied when another **account** signs in.
const DATA_TABLES: &[&str] = &[
    "addons",
    "library_items",
    "watch_progress",
    "account_settings",
    "profiles",
];

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("could not create the data folder: {0}")]
    Io(#[from] std::io::Error),
    #[error("local storage failed: {0}")]
    Sqlite(#[from] rusqlite::Error),
}

/// An **addon** row as saved: its URL and the manifest text the **addon** served. The manifest
/// is empty while it has not been fetched yet: an **addon** whose URL has a placeholder,
/// installed while no Real-Debrid key was saved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredAddon {
    pub url: String,
    pub manifest_json: String,
}

#[derive(Clone)]
pub struct Store {
    connection: Arc<Mutex<Connection>>,
    /// The **account** every row is read and written for: [`LOCAL_ACCOUNT`] until
    /// [`Store::switch_account`] is called.
    account_id: Arc<Mutex<String>>,
}

impl Store {
    /// Opens `streem.db` in `data_dir`, creating the folder and the tables if needed.
    pub fn open(data_dir: &Path) -> Result<Store, StoreError> {
        std::fs::create_dir_all(data_dir)?;
        let mut connection = Connection::open(data_dir.join("streem.db"))?;
        migrate(&mut connection)?;
        Ok(Store {
            connection: Arc::new(Mutex::new(connection)),
            account_id: Arc::new(Mutex::new(LOCAL_ACCOUNT.to_string())),
        })
    }

    /// Makes `account_id` the **account** every later read and write is for. When the rows
    /// stored here belong to another **account**, or to none (development data from before
    /// sign-in existed), every row of every data table is deleted first. Returns whether rows
    /// were deleted.
    pub fn switch_account(&self, account_id: &str) -> Result<bool, StoreError> {
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let stored: Option<String> = transaction
            .query_row(
                "SELECT value FROM local_state WHERE key = 'account_id'",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        let other = stored.as_deref() != Some(account_id);
        if other {
            for table in DATA_TABLES {
                transaction.execute(&format!("DELETE FROM {table}"), [])?;
            }
            // The next **account** pulls everything, not from where this one stopped.
            transaction.execute("DELETE FROM sync_cursor", [])?;
            transaction.execute(
                "INSERT INTO local_state (key, value) VALUES ('account_id', ?1)
                 ON CONFLICT (key) DO UPDATE SET value = excluded.value",
                params![account_id],
            )?;
        }
        transaction.commit()?;
        *self
            .account_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = account_id.to_string();
        Ok(other)
    }

    /// This device's id: a uuid made the first time it is asked for, then kept. It belongs to
    /// the device, not to an **account**, so it survives signing out.
    pub fn device_id(&self) -> Result<String, StoreError> {
        let connection = self.lock();
        let stored: Option<String> = connection
            .query_row(
                "SELECT value FROM local_state WHERE key = 'device_id'",
                [],
                |row| row.get(0),
            )
            .optional()?
            .flatten();
        if let Some(id) = stored {
            return Ok(id);
        }
        let id = uuid::Uuid::new_v4().to_string();
        connection.execute(
            "INSERT INTO local_state (key, value) VALUES ('device_id', ?1)",
            params![id],
        )?;
        Ok(id)
    }

    fn account_id(&self) -> String {
        self.account_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn lock(&self) -> MutexGuard<'_, Connection> {
        self.connection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// True when no **addon** row exists at all, removed ones included.
    pub fn has_no_addon_rows(&self) -> Result<bool, StoreError> {
        let count: i64 = self
            .lock()
            .query_row("SELECT COUNT(*) FROM addons", [], |row| row.get(0))?;
        Ok(count == 0)
    }

    /// Installed (not removed) **addons** in display order.
    pub fn list_addons(&self) -> Result<Vec<StoredAddon>, StoreError> {
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT url, manifest_json FROM addons
             WHERE account_id = ?1 AND deleted = 0 ORDER BY position, url",
        )?;
        let rows = statement.query_map(params![self.account_id()], |row| {
            Ok(StoredAddon {
                url: row.get(0)?,
                manifest_json: row.get(1)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Saves an **addon**. A new one goes to the end of the list; installing an
    /// **addon** that was removed brings its row back, at the end. An empty manifest (not
    /// fetched yet) never replaces one already saved.
    pub fn upsert_addon(&self, url: &str, manifest_json: &str) -> Result<(), StoreError> {
        self.lock().execute(
            "INSERT INTO addons
                 (account_id, url, position, manifest_json, updated_at, deleted, dirty)
             VALUES (?1, ?2,
                 (SELECT COALESCE(MAX(position) + 1, 0) FROM addons WHERE account_id = ?1),
                 ?3, ?4, 0, 1)
             ON CONFLICT (account_id, url) DO UPDATE SET
                 position = CASE WHEN addons.deleted = 1 THEN excluded.position
                                 ELSE addons.position END,
                 manifest_json = CASE WHEN excluded.manifest_json = '' THEN addons.manifest_json
                                      ELSE excluded.manifest_json END,
                 updated_at = MAX(excluded.updated_at, addons.updated_at + 1),
                 deleted = 0,
                 dirty = 1",
            params![self.account_id(), url, manifest_json, now_millis()],
        )?;
        Ok(())
    }

    /// The **account**'s settings; all unset when none were ever saved.
    pub fn load_settings(&self) -> Result<Settings, StoreError> {
        let settings = self
            .lock()
            .query_row(
                "SELECT real_debrid_key, audio_lang, subtitle_lang FROM account_settings
                 WHERE account_id = ?1",
                params![self.account_id()],
                |row| {
                    Ok(Settings {
                        real_debrid_key: row.get(0)?,
                        audio_lang: row.get(1)?,
                        subtitle_lang: row.get(2)?,
                    })
                },
            )
            .optional()?;
        Ok(settings.unwrap_or_default())
    }

    /// Saves the Real-Debrid key, leaving the other settings as they are.
    pub fn save_real_debrid_key(&self, key: Option<&str>) -> Result<(), StoreError> {
        self.lock().execute(
            "INSERT INTO account_settings (account_id, real_debrid_key, updated_at, dirty)
             VALUES (?1, ?2, ?3, 1)
             ON CONFLICT (account_id) DO UPDATE SET
                 real_debrid_key = excluded.real_debrid_key,
                 updated_at = MAX(excluded.updated_at, account_settings.updated_at + 1),
                 dirty = 1",
            params![self.account_id(), key, now_millis()],
        )?;
        Ok(())
    }

    /// Saves the preferred audio and subtitle languages, leaving the key as it is.
    pub fn save_languages(
        &self,
        audio: Option<&str>,
        subtitle: Option<&str>,
    ) -> Result<(), StoreError> {
        self.lock().execute(
            "INSERT INTO account_settings
                 (account_id, audio_lang, subtitle_lang, updated_at, dirty)
             VALUES (?1, ?2, ?3, ?4, 1)
             ON CONFLICT (account_id) DO UPDATE SET
                 audio_lang = excluded.audio_lang,
                 subtitle_lang = excluded.subtitle_lang,
                 updated_at = MAX(excluded.updated_at, account_settings.updated_at + 1),
                 dirty = 1",
            params![self.account_id(), audio, subtitle, now_millis()],
        )?;
        Ok(())
    }

    /// Marks an **addon** as removed. The row stays so sync can tell other devices.
    pub fn remove_addon(&self, url: &str) -> Result<(), StoreError> {
        self.lock().execute(
            "UPDATE addons SET deleted = 1, dirty = 1, updated_at = MAX(?3, updated_at + 1)
             WHERE account_id = ?1 AND url = ?2",
            params![self.account_id(), url, now_millis()],
        )?;
        Ok(())
    }

    /// The **profiles** of the **account**, not deleted, ordered by name.
    pub fn list_profiles(&self) -> Result<Vec<Profile>, StoreError> {
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT id, name, real_debrid_key, audio_lang, subtitle_lang FROM profiles
             WHERE account_id = ?1 AND deleted = 0 ORDER BY name COLLATE NOCASE, name, id",
        )?;
        let rows = statement.query_map(params![self.account_id()], |row| {
            Ok(Profile {
                id: row.get(0)?,
                name: row.get(1)?,
                overrides: Overrides {
                    real_debrid_key: row.get(2)?,
                    audio_lang: row.get(3)?,
                    subtitle_lang: row.get(4)?,
                },
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Saves a new **profile** of the **account**.
    pub fn create_profile(&self, id: &str, name: &str) -> Result<(), StoreError> {
        self.lock().execute(
            "INSERT INTO profiles (id, account_id, name, updated_at, deleted, dirty)
             VALUES (?1, ?2, ?3, ?4, 0, 1)",
            params![id, self.account_id(), name, now_millis()],
        )?;
        Ok(())
    }

    /// Renames a **profile**. A change is always later than the one before it, even within the
    /// same millisecond, so the server never takes it for a stale write.
    pub fn rename_profile(&self, id: &str, name: &str) -> Result<(), StoreError> {
        self.lock().execute(
            "UPDATE profiles SET name = ?3, dirty = 1, updated_at = MAX(?4, updated_at + 1)
             WHERE account_id = ?1 AND id = ?2 AND deleted = 0",
            params![self.account_id(), id, name, now_millis()],
        )?;
        Ok(())
    }

    /// Sets one **override** of a **profile**, or removes it with `None`. Always later than the
    /// change before it, like a rename.
    pub fn set_override(
        &self,
        id: &str,
        setting: OverrideSetting,
        value: Option<&str>,
    ) -> Result<(), StoreError> {
        // The column comes from a fixed list, never from the caller's text.
        self.lock().execute(
            &format!(
                "UPDATE profiles SET {} = ?3, dirty = 1, updated_at = MAX(?4, updated_at + 1)
                 WHERE account_id = ?1 AND id = ?2 AND deleted = 0",
                setting.column()
            ),
            params![self.account_id(), id, value, now_millis()],
        )?;
        Ok(())
    }

    /// Marks a **profile** as deleted. The row stays so sync can tell other devices.
    pub fn delete_profile(&self, id: &str) -> Result<(), StoreError> {
        // shortcut: rows of deleted profiles are kept, purge them if storage grows
        self.lock().execute(
            "UPDATE profiles SET deleted = 1, dirty = 1, updated_at = MAX(?3, updated_at + 1)
             WHERE account_id = ?1 AND id = ?2 AND deleted = 0",
            params![self.account_id(), id, now_millis()],
        )?;
        Ok(())
    }

    /// The rows of a synced table changed here and not sent yet, as they travel.
    pub(crate) fn dirty_rows(&self, table: &SyncTable) -> Result<Vec<Row>, StoreError> {
        let columns: Vec<&str> = table.columns.iter().map(|(name, _)| *name).collect();
        let connection = self.lock();
        let mut statement = connection.prepare(&format!(
            "SELECT {} FROM {} WHERE dirty = 1",
            columns.join(", "),
            table.name
        ))?;
        let rows = statement.query_map([], |row| {
            let mut json = Row::new();
            for (index, (name, kind)) in table.columns.iter().enumerate() {
                json.insert((*name).to_string(), to_json(*kind, row.get(index)?));
            }
            Ok(json)
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Clears `dirty` on the rows that were sent, but only those whose `updated_at` is still
    /// the one sent: a row edited since stays dirty.
    pub(crate) fn mark_clean(&self, table: &SyncTable, sent: &[Row]) -> Result<(), StoreError> {
        let mut conditions: Vec<String> = table
            .key
            .iter()
            .enumerate()
            .map(|(index, name)| format!("{name} = ?{}", index + 1))
            .collect();
        conditions.push(format!("updated_at = ?{}", table.key.len() + 1));
        let sql = format!(
            "UPDATE {} SET dirty = 0 WHERE {}",
            table.name,
            conditions.join(" AND ")
        );
        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        for row in sent {
            let values = table
                .key
                .iter()
                .chain(["updated_at"].iter())
                .map(|name| from_json(column_kind(table, name), row.get(*name)))
                .collect::<Option<Vec<_>>>();
            if let Some(values) = values {
                transaction.execute(&sql, params_from_iter(values))?;
            }
        }
        Ok(transaction.commit()?)
    }

    /// Where the pull of a table stopped: the `server_updated_at` of its last row.
    pub(crate) fn cursor(&self, table: &SyncTable) -> Result<Option<String>, StoreError> {
        Ok(self
            .lock()
            .query_row(
                "SELECT cursor FROM sync_cursor WHERE table_name = ?1",
                [table.name],
                |row| row.get(0),
            )
            .optional()?
            .flatten())
    }

    /// Writes the rows pulled from the server that are new here, or newer than the local row,
    /// as clean rows, and stores the new cursor with them. Does nothing when `account_id` is
    /// no longer the **account** of this copy: the pass belongs to one signed out meanwhile.
    /// Returns whether a local row changed.
    pub(crate) fn apply_remote(
        &self,
        table: &SyncTable,
        account_id: &str,
        rows: &[Value],
        cursor: Option<&str>,
    ) -> Result<bool, StoreError> {
        if self.account_id() != account_id {
            return Ok(false);
        }
        let names: Vec<&str> = table.columns.iter().map(|(name, _)| *name).collect();
        let placeholders: Vec<String> = (1..=names.len() + 1).map(|i| format!("?{i}")).collect();
        let write = format!(
            "INSERT OR REPLACE INTO {} ({}, dirty) VALUES ({})",
            table.name,
            names.join(", "),
            placeholders.join(", ")
        );
        let lookup = format!(
            "SELECT updated_at FROM {} WHERE {}",
            table.name,
            table
                .key
                .iter()
                .enumerate()
                .map(|(index, name)| format!("{name} = ?{}", index + 1))
                .collect::<Vec<_>>()
                .join(" AND ")
        );

        let mut connection = self.lock();
        let transaction = connection.transaction()?;
        let mut changed = false;
        for row in rows {
            let Some(row) = row.as_object() else { continue };
            let values = table
                .columns
                .iter()
                .map(|(name, kind)| from_json(*kind, row.get(*name)))
                .collect::<Option<Vec<_>>>();
            let keys = table
                .key
                .iter()
                .map(|name| from_json(column_kind(table, name), row.get(*name)))
                .collect::<Option<Vec<_>>>();
            let (Some(mut values), Some(keys), Some(remote_at)) =
                (values, keys, row.get("updated_at").and_then(Value::as_i64))
            else {
                continue;
            };
            let local_at: Option<i64> = transaction
                .query_row(&lookup, params_from_iter(keys), |row| row.get(0))
                .optional()?;
            // shortcut: "most recent" compares device clocks, switch to server time if devices with wrong clocks cause lost changes
            if local_at.is_some_and(|local_at| remote_at <= local_at) {
                continue;
            }
            values.push(Sql::Integer(0));
            // A row the local table cannot hold must not stop the others.
            if transaction
                .execute(&write, params_from_iter(values))
                .is_ok()
            {
                changed = true;
            }
        }
        if let Some(cursor) = cursor {
            transaction.execute(
                "INSERT INTO sync_cursor (table_name, cursor) VALUES (?1, ?2)
                 ON CONFLICT (table_name) DO UPDATE SET cursor = excluded.cursor",
                params![table.name, cursor],
            )?;
        }
        transaction.commit()?;
        Ok(changed)
    }

    /// The videos of a **profile** with a saved position (not dismissed ones), most recently
    /// watched first.
    pub fn list_progress(&self, profile_id: &str) -> Result<Vec<ContinueItem>, StoreError> {
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT meta_type, meta_id, video_id, name, poster, position_secs, duration_secs
             FROM watch_progress
             WHERE profile_id = ?1 AND deleted = 0 ORDER BY updated_at DESC, video_id",
        )?;
        let rows = statement.query_map(params![profile_id], |row| {
            Ok(ContinueItem {
                meta_type: row.get(0)?,
                meta_id: row.get(1)?,
                video_id: row.get(2)?,
                name: row.get(3)?,
                poster: row.get(4)?,
                position_secs: row.get(5)?,
                duration_secs: row.get(6)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Saves how far a **profile** got in a video. Saving a dismissed video brings its row back.
    /// A save is always later than the one before it, even within the same millisecond, so it
    /// wins over a position another device saved first.
    pub fn save_progress(&self, profile_id: &str, item: &ContinueItem) -> Result<(), StoreError> {
        self.lock().execute(
            "INSERT INTO watch_progress
                 (account_id, profile_id, video_id, meta_id, meta_type, name, poster,
                  position_secs, duration_secs, updated_at, deleted, dirty)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, 0, 1)
             ON CONFLICT (profile_id, video_id) DO UPDATE SET
                 meta_id = excluded.meta_id,
                 meta_type = excluded.meta_type,
                 name = excluded.name,
                 poster = excluded.poster,
                 position_secs = excluded.position_secs,
                 duration_secs = excluded.duration_secs,
                 updated_at = MAX(excluded.updated_at, watch_progress.updated_at + 1),
                 deleted = 0,
                 dirty = 1",
            params![
                self.account_id(),
                profile_id,
                item.video_id,
                item.meta_id,
                item.meta_type,
                item.name,
                item.poster,
                item.position_secs,
                item.duration_secs,
                now_millis(),
            ],
        )?;
        Ok(())
    }

    /// Marks every saved video of a title as dismissed. The rows stay so sync can tell other
    /// devices.
    pub fn dismiss_progress(&self, profile_id: &str, meta_id: &str) -> Result<(), StoreError> {
        self.lock().execute(
            "UPDATE watch_progress
             SET deleted = 1, dirty = 1, updated_at = MAX(?3, updated_at + 1)
             WHERE profile_id = ?1 AND meta_id = ?2 AND deleted = 0",
            params![profile_id, meta_id, now_millis()],
        )?;
        Ok(())
    }

    /// The titles in a **profile**'s library (not removed ones), most recently added first.
    pub fn list_library(&self, profile_id: &str) -> Result<Vec<LibraryItem>, StoreError> {
        let connection = self.lock();
        let mut statement = connection.prepare(
            "SELECT meta_type, meta_id, name, poster FROM library_items
             WHERE profile_id = ?1 AND deleted = 0 ORDER BY updated_at DESC, meta_id",
        )?;
        let rows = statement.query_map(params![profile_id], |row| {
            Ok(LibraryItem {
                meta_type: row.get(0)?,
                meta_id: row.get(1)?,
                name: row.get(2)?,
                poster: row.get(3)?,
            })
        })?;
        Ok(rows.collect::<Result<_, _>>()?)
    }

    /// Saves a title to a **profile**'s library, at the front. Adding a removed title brings its
    /// row back.
    pub fn add_to_library(&self, profile_id: &str, item: &LibraryItem) -> Result<(), StoreError> {
        let connection = self.lock();
        let updated_at = next_library_time(&connection, profile_id)?;
        connection.execute(
            "INSERT INTO library_items
                 (account_id, profile_id, meta_id, meta_type, name, poster,
                  updated_at, deleted, dirty)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, 0, 1)
             ON CONFLICT (profile_id, meta_id) DO UPDATE SET
                 meta_type = excluded.meta_type,
                 name = excluded.name,
                 poster = excluded.poster,
                 updated_at = excluded.updated_at,
                 deleted = 0,
                 dirty = 1",
            params![
                self.account_id(),
                profile_id,
                item.meta_id,
                item.meta_type,
                item.name,
                item.poster,
                updated_at,
            ],
        )?;
        Ok(())
    }

    /// Marks a title as removed from the library. The row stays so sync can tell other devices.
    pub fn remove_from_library(&self, profile_id: &str, meta_id: &str) -> Result<(), StoreError> {
        let connection = self.lock();
        let updated_at = next_library_time(&connection, profile_id)?;
        connection.execute(
            "UPDATE library_items SET deleted = 1, dirty = 1, updated_at = ?3
             WHERE profile_id = ?1 AND meta_id = ?2 AND deleted = 0",
            params![profile_id, meta_id, updated_at],
        )?;
        Ok(())
    }
}

/// The `updated_at` for a library write: now, but always later than every earlier write, so
/// two titles added within the same millisecond still list in the order they were added.
fn next_library_time(connection: &Connection, profile_id: &str) -> Result<i64, StoreError> {
    let latest: Option<i64> = connection.query_row(
        "SELECT MAX(updated_at) FROM library_items WHERE profile_id = ?1",
        params![profile_id],
        |row| row.get(0),
    )?;
    Ok(latest.map_or(now_millis(), |latest| now_millis().max(latest + 1)))
}

fn migrate(connection: &mut Connection) -> Result<(), StoreError> {
    let applied: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    for (index, sql) in MIGRATIONS.iter().enumerate().skip(applied as usize) {
        let transaction = connection.transaction()?;
        transaction.execute_batch(sql)?;
        transaction.pragma_update(None, "user_version", index as i64 + 1)?;
        transaction.commit()?;
    }
    Ok(())
}

fn column_kind(table: &SyncTable, name: &str) -> Kind {
    table
        .columns
        .iter()
        .find(|(column, _)| *column == name)
        .map_or(Kind::Text, |(_, kind)| *kind)
}

/// A column as it travels. `Bool` is 0 or 1 here and true or false there.
fn to_json(kind: Kind, value: Sql) -> Value {
    match value {
        Sql::Integer(number) if kind == Kind::Bool => Value::Bool(number != 0),
        Sql::Integer(number) => number.into(),
        Sql::Real(number) => number.into(),
        Sql::Text(text) => text.into(),
        Sql::Null | Sql::Blob(_) => Value::Null,
    }
}

/// A value that travelled, as a column. `None` when it is not the kind the column holds; a
/// missing value is null.
fn from_json(kind: Kind, value: Option<&Value>) -> Option<Sql> {
    let value = match value {
        None | Some(Value::Null) => return Some(Sql::Null),
        Some(value) => value,
    };
    match kind {
        Kind::Text => value.as_str().map(|text| Sql::Text(text.to_string())),
        Kind::Integer => value.as_i64().map(Sql::Integer),
        Kind::Real => value.as_f64().map(Sql::Real),
        Kind::Bool => value.as_bool().map(|flag| Sql::Integer(flag.into())),
    }
}

/// Milliseconds since 1970.
fn now_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as i64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        (dir, store)
    }

    #[test]
    fn the_device_id_is_made_once_and_survives_another_account() {
        let (dir, store) = open();
        let id = store.device_id().unwrap();
        store.switch_account("user-a").unwrap();
        store.switch_account("user-b").unwrap();
        assert_eq!(store.device_id().unwrap(), id);
        assert_eq!(Store::open(dir.path()).unwrap().device_id().unwrap(), id);
    }

    fn flags(store: &Store, url: &str) -> (i64, i64) {
        store
            .lock()
            .query_row(
                "SELECT deleted, dirty FROM addons WHERE url = ?1",
                [url],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap()
    }

    #[test]
    fn new_addons_are_listed_in_install_order() {
        let (_dir, store) = open();
        store.upsert_addon("https://b/manifest.json", "{}").unwrap();
        store.upsert_addon("https://a/manifest.json", "{}").unwrap();
        let urls: Vec<_> = store
            .list_addons()
            .unwrap()
            .into_iter()
            .map(|a| a.url)
            .collect();
        assert_eq!(urls, ["https://b/manifest.json", "https://a/manifest.json"]);
    }

    #[test]
    fn removing_keeps_the_row_and_marks_it() {
        let (_dir, store) = open();
        let url = "https://a/manifest.json";
        store.upsert_addon(url, "{}").unwrap();
        store
            .lock()
            .execute("UPDATE addons SET dirty = 0", [])
            .unwrap();

        store.remove_addon(url).unwrap();

        assert!(store.list_addons().unwrap().is_empty());
        assert!(!store.has_no_addon_rows().unwrap());
        assert_eq!(flags(&store, url), (1, 1));
    }

    #[test]
    fn an_empty_manifest_never_replaces_a_saved_one() {
        let (_dir, store) = open();
        store.upsert_addon("https://a/manifest.json", "{}").unwrap();
        store.upsert_addon("https://a/manifest.json", "").unwrap();
        assert_eq!(store.list_addons().unwrap()[0].manifest_json, "{}");
    }

    #[test]
    fn installing_again_brings_the_row_back_at_the_end() {
        let (_dir, store) = open();
        store.upsert_addon("https://a/manifest.json", "{}").unwrap();
        store.upsert_addon("https://b/manifest.json", "{}").unwrap();
        store.remove_addon("https://a/manifest.json").unwrap();
        store.upsert_addon("https://a/manifest.json", "{}").unwrap();

        let urls: Vec<_> = store
            .list_addons()
            .unwrap()
            .into_iter()
            .map(|a| a.url)
            .collect();
        assert_eq!(urls, ["https://b/manifest.json", "https://a/manifest.json"]);
        assert_eq!(flags(&store, "https://a/manifest.json"), (0, 1));
    }

    #[test]
    fn schema_version_is_recorded_and_reopening_keeps_data() {
        let dir = tempfile::tempdir().unwrap();
        Store::open(dir.path())
            .unwrap()
            .upsert_addon("https://a/manifest.json", "{}")
            .unwrap();

        let store = Store::open(dir.path()).unwrap();
        let version: i64 = store
            .lock()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, MIGRATIONS.len() as i64);
        assert_eq!(store.list_addons().unwrap().len(), 1);
    }

    #[test]
    fn a_database_from_the_library_build_gets_the_settings_table() {
        let dir = tempfile::tempdir().unwrap();
        {
            // What the build before account settings left: migrations 1 and 2.
            let mut connection = Connection::open(dir.path().join("streem.db")).unwrap();
            let transaction = connection.transaction().unwrap();
            for sql in &MIGRATIONS[..2] {
                transaction.execute_batch(sql).unwrap();
            }
            transaction.pragma_update(None, "user_version", 2).unwrap();
            transaction.commit().unwrap();
        }

        let store = Store::open(dir.path()).unwrap();
        store.save_real_debrid_key(Some("KEY")).unwrap();
        assert_eq!(
            store.load_settings().unwrap().real_debrid_key.as_deref(),
            Some("KEY")
        );
    }

    #[test]
    fn settings_start_unset_and_each_save_keeps_the_other_columns() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        assert_eq!(store.load_settings().unwrap(), Settings::default());

        store.save_languages(Some("eng"), Some("fre")).unwrap();
        store.save_real_debrid_key(Some("KEY")).unwrap();
        store.save_languages(Some("jpn"), None).unwrap();

        let reopened = Store::open(dir.path()).unwrap();
        let expected = Settings {
            real_debrid_key: Some("KEY".into()),
            audio_lang: Some("jpn".into()),
            subtitle_lang: None,
        };
        assert_eq!(reopened.load_settings().unwrap(), expected);
        let dirty: i64 = reopened
            .lock()
            .query_row("SELECT dirty FROM account_settings", [], |row| row.get(0))
            .unwrap();
        assert_eq!(dirty, 1);

        reopened.save_real_debrid_key(None).unwrap();
        assert_eq!(reopened.load_settings().unwrap().real_debrid_key, None);
    }

    fn film(meta_id: &str) -> LibraryItem {
        LibraryItem {
            meta_type: "movie".into(),
            meta_id: meta_id.into(),
            name: format!("Film {meta_id}"),
            poster: None,
        }
    }

    /// `(account_id, profile_id, deleted, dirty, updated_at)` of a library row.
    fn library_row(store: &Store, meta_id: &str) -> (String, String, i64, i64, i64) {
        store
            .lock()
            .query_row(
                "SELECT account_id, profile_id, deleted, dirty, updated_at
                 FROM library_items WHERE meta_id = ?1",
                [meta_id],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get(2)?,
                        row.get(3)?,
                        row.get(4)?,
                    ))
                },
            )
            .unwrap()
    }

    #[test]
    fn adding_to_the_library_saves_a_dirty_local_row() {
        let (_dir, store) = open();
        store.add_to_library("p1", &film("tt1")).unwrap();

        let (account, profile, deleted, dirty, updated_at) = library_row(&store, "tt1");
        assert_eq!((account.as_str(), profile.as_str()), ("local", "p1"));
        assert_eq!((deleted, dirty), (0, 1));
        assert!(
            updated_at > 1_600_000_000_000,
            "{updated_at} is not in milliseconds"
        );
    }

    #[test]
    fn removing_from_the_library_keeps_the_row_and_marks_it() {
        let (_dir, store) = open();
        store.add_to_library("p1", &film("tt1")).unwrap();
        let (.., added_at) = library_row(&store, "tt1");
        store
            .lock()
            .execute("UPDATE library_items SET dirty = 0", [])
            .unwrap();

        store.remove_from_library("p1", "tt1").unwrap();

        assert!(store.list_library("p1").unwrap().is_empty());
        let (_, _, deleted, dirty, removed_at) = library_row(&store, "tt1");
        assert_eq!((deleted, dirty), (1, 1));
        assert!(removed_at > added_at);
    }

    #[test]
    fn adding_a_removed_title_again_brings_its_row_back_at_the_front() {
        let (_dir, store) = open();
        store.add_to_library("p1", &film("tt1")).unwrap();
        store.add_to_library("p1", &film("tt2")).unwrap();
        store.remove_from_library("p1", "tt1").unwrap();
        store.add_to_library("p1", &film("tt1")).unwrap();

        let ids: Vec<_> = store
            .list_library("p1")
            .unwrap()
            .into_iter()
            .map(|item| item.meta_id)
            .collect();
        assert_eq!(ids, ["tt1", "tt2"]);
        let (_, _, deleted, dirty, _) = library_row(&store, "tt1");
        assert_eq!((deleted, dirty), (0, 1));
    }

    #[test]
    fn a_database_from_before_profiles_loses_the_rows_of_the_local_profile() {
        let dir = tempfile::tempdir().unwrap();
        {
            // What the build before ticket 18 left: migrations 1 to 7, with rows of `local`.
            let mut connection = Connection::open(dir.path().join("streem.db")).unwrap();
            let transaction = connection.transaction().unwrap();
            for sql in &MIGRATIONS[..7] {
                transaction.execute_batch(sql).unwrap();
            }
            for profile in ["local", "p1"] {
                transaction
                    .execute(
                        "INSERT INTO library_items
                             (account_id, profile_id, meta_id, meta_type, name, updated_at)
                         VALUES ('a', ?1, 'tt1', 'movie', 'Film', 1)",
                        [profile],
                    )
                    .unwrap();
                transaction
                    .execute(
                        "INSERT INTO watch_progress
                             (account_id, profile_id, video_id, meta_id, meta_type, name,
                              position_secs, duration_secs, updated_at)
                         VALUES ('a', ?1, 'tt1', 'tt1', 'movie', 'Film', 20, 100, 1)",
                        [profile],
                    )
                    .unwrap();
            }
            transaction.pragma_update(None, "user_version", 7).unwrap();
            transaction.commit().unwrap();
        }

        let store = Store::open(dir.path()).unwrap();

        for table in ["library_items", "watch_progress"] {
            let profiles: Vec<String> = store
                .lock()
                .prepare(&format!("SELECT profile_id FROM {table}"))
                .unwrap()
                .query_map([], |row| row.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(profiles, ["p1"], "{table}");
        }
    }

    fn count(store: &Store, table: &str) -> i64 {
        store
            .lock()
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap()
    }

    #[test]
    fn the_first_account_empties_the_data_from_before_sign_in() {
        let (_dir, store) = open();
        store.upsert_addon("https://a/manifest.json", "{}").unwrap();
        store.add_to_library("p1", &film("tt1")).unwrap();
        store.save_real_debrid_key(Some("KEY")).unwrap();

        assert!(store.switch_account("user-a").unwrap());

        for table in DATA_TABLES {
            assert_eq!(count(&store, table), 0, "{table}");
        }
    }

    #[test]
    fn rows_are_written_and_read_for_the_signed_in_account() {
        let (_dir, store) = open();
        store.switch_account("user-a").unwrap();
        store.upsert_addon("https://a/manifest.json", "{}").unwrap();
        store.add_to_library("p1", &film("tt1")).unwrap();
        store.save_real_debrid_key(Some("KEY")).unwrap();

        assert_eq!(store.list_addons().unwrap().len(), 1);
        assert_eq!(store.load_settings().unwrap().key(), Some("KEY"));
        let (account, profile, ..) = library_row(&store, "tt1");
        assert_eq!((account.as_str(), profile.as_str()), ("user-a", "p1"));
        for table in DATA_TABLES {
            let others: i64 = store
                .lock()
                .query_row(
                    &format!("SELECT COUNT(*) FROM {table} WHERE account_id <> 'user-a'"),
                    [],
                    |row| row.get(0),
                )
                .unwrap();
            assert_eq!(others, 0, "{table}");
        }
    }

    #[test]
    fn the_same_account_again_keeps_its_rows_even_after_reopening() {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(dir.path()).unwrap();
        store.switch_account("user-a").unwrap();
        store.upsert_addon("https://a/manifest.json", "{}").unwrap();

        let reopened = Store::open(dir.path()).unwrap();
        assert!(!reopened.switch_account("user-a").unwrap());
        assert_eq!(reopened.list_addons().unwrap().len(), 1);
    }

    #[test]
    fn another_account_empties_every_data_table() {
        let (_dir, store) = open();
        store.switch_account("user-a").unwrap();
        store.upsert_addon("https://a/manifest.json", "{}").unwrap();
        store.add_to_library("p1", &film("tt1")).unwrap();
        store.save_languages(Some("eng"), None).unwrap();

        assert!(store.switch_account("user-b").unwrap());

        for table in DATA_TABLES {
            assert_eq!(count(&store, table), 0, "{table}");
        }
        assert!(store.has_no_addon_rows().unwrap());
    }

    #[test]
    fn a_pull_for_an_account_no_longer_signed_in_writes_nothing() {
        use crate::backend::sync::SYNC_TABLES;
        let (_dir, store) = open();
        store.switch_account("user-b").unwrap();
        let row = serde_json::json!({
            "id": "p1", "account_id": "user-a", "name": "Ana", "deleted": false, "updated_at": 5,
        });

        let changed = store
            .apply_remote(&SYNC_TABLES[0], "user-a", &[row], Some("t"))
            .unwrap();

        assert!(!changed);
        assert_eq!(count(&store, "profiles"), 0);
        assert_eq!(store.cursor(&SYNC_TABLES[0]).unwrap(), None);
    }
}
