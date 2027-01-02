//! xgobjects.sqlite as XG's SqliteStore writes it: same schema version, same pragmas, same values.

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::io::Read;
use std::mem::take;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use rusqlite::backup::{Backup, StepResult};
use rusqlite::limits::Limit;
use rusqlite::types::{Value, ValueRef};
use rusqlite::{
    Connection, ErrorCode, OpenFlags, OptionalExtension, Row, Transaction, TransactionBehavior, params,
    params_from_iter,
};
use uuid::Uuid;

use crate::log::{Level, log};
use crate::model::{
    ApiKey, Bot, BotId, Channel, Choice, Common, File, Grab, Key, Model, NetDate, Packet, Search, Server,
};
use crate::names;
use crate::search::Indexed;
use crate::settings::Settings;

/// Kept in the store and in each backup. Cargo.toml and publish.yml have the same.
pub const XG_VERSION: &str = "4.3.1";
pub const SCHEMA_VERSION: i64 = 1;
const SCHEMA: &str = include_str!("schema.sql");
/// XG 3.4 and 3.5 have the same schema version without it.
const HISTORY_SCHEMA: &str = include_str!("history.sql");
/// XG 4.1 has the same schema version without it.
const NETWORK_SCHEMA: &str = include_str!("network.sql");
/// The same.
const GRAB_SCHEMA: &str = include_str!("grab.sql");

pub type Result<T> = std::result::Result<T, Box<dyn Error + Send + Sync>>;
type Text = Option<Box<str>>;

/// A table of objects: every one starts with the columns of `Common`, then the parent's GUID, if any.
struct Table {
    name: &'static str,
    columns: &'static str,
}

const SERVER: Table = Table {
    name: "server",
    columns: "name, enabled, enabled_time, connected_time, port",
};
const CHANNEL: Table = Table {
    name: "channel",
    columns: "name, enabled, enabled_time, connected_time, server_guid, topic, user_count, ask_for_version, \
              message_after_connect",
};
const BOT: Table = Table {
    name: "bot",
    columns: "name, enabled, enabled_time, connected_time, channel_guid, last_message, last_message_time, \
              last_contact, info_speed_max, info_speed_current, info_slot_total, info_slot_current, \
              info_queue_total, info_queue_current, passive_dcc_time",
};
const PACKET: Table = Table {
    name: "packet",
    columns: "name, enabled, enabled_time, connected_time, bot_guid, id, size, real_size, real_name, \
              last_updated, last_mentioned",
};
const FILE: Table = Table {
    name: "file",
    columns: "name, enabled, enabled_time, connected_time, tmp_name, size, current_size",
};
const SEARCH: Table = Table {
    name: "search",
    columns: "name, enabled, enabled_time, connected_time, size",
};
const API_KEY: Table = Table {
    name: "api_key",
    columns: "name, enabled, enabled_time, connected_time, error_count, success_count",
};

/// A download that ended, finished or failed.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Download {
    /// of its SABnzbd job; none for one started in XG's own pages
    pub nzo_id: Text,
    pub name: Text,
    pub manual: bool,
    pub client: Text,
    pub category: Text,
    pub bot: Text,
    pub network: Text,
    pub size: i64,
    pub started: Option<NetDate>,
    pub finished: NetDate,
    pub completed: bool,
    /// why it failed
    pub message: Text,
    pub path: Text,
}

/// What the history can be sorted by, as SQL.
pub const DOWNLOAD_SORT_KEYS: [(&str, &[&str]); 7] = [
    ("completed", &["finished"]),
    ("name", &["name COLLATE NOCASE"]),
    ("client", &["manual", "client COLLATE NOCASE"]),
    ("bot", &["bot COLLATE NOCASE"]),
    ("network", &["network COLLATE NOCASE"]),
    ("size", &["size"]),
    ("duration", &["finished - started"]),
];

pub const DOWNLOAD_FILTERS: [(&str, &str); 4] = [
    ("all", ""),
    ("completed", " AND completed = 1"),
    ("failed", " AND completed = 0"),
    ("manual", " AND manual = 1"),
];

/// A sample of the statistics.
#[derive(Clone, Debug, PartialEq)]
pub struct Snapshot {
    /// seconds since 1970
    pub time: i64,
    /// since the sample before
    pub bytes_received: i64,
    pub bots_online: i32,
    pub packets: i32,
    pub networks: Vec<Network>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Network {
    pub server: Uuid,
    /// the one it had in the last sample
    pub name: Text,
    pub connected: bool,
}

/// for who else has the store open
const PATIENCE: Duration = Duration::from_secs(30);

pub struct Store {
    connection: Connection,
    /// this start made the table of the history
    pub history_is_new: bool,
    /// how many days a download stays in the history, 0 for always
    pub history_age: i64,
    /// in a row
    failed_writes: u32,
}

fn insert_download(transaction: &Transaction, download: &Download, oldest: NetDate) -> rusqlite::Result<()> {
    transaction.execute(
        "INSERT INTO download (nzo_id, name, manual, client, category, bot, network, size, started, finished,
                completed, message, path)
            VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
        params![
            download.nzo_id,
            download.name,
            download.manual,
            download.client,
            download.category,
            download.bot,
            download.network,
            download.size,
            download.started.map(NetDate::ticks),
            download.finished.ticks(),
            download.completed,
            download.message,
            download.path,
        ],
    )?;
    transaction.execute("DELETE FROM download WHERE finished < ?1", [oldest.ticks()])?;
    Ok(())
}

/// `SQLite Error 26: 'file is not a database'.`
pub fn describe(error: &rusqlite::Error) -> String {
    let (code, message) = match error {
        // rusqlite adds the path, which the log has already
        rusqlite::Error::SqliteFailure(code, _) if code.code == ErrorCode::CannotOpen => {
            (code, "unable to open database file")
        }
        rusqlite::Error::SqliteFailure(code, Some(message)) => (code, message.as_str()),
        rusqlite::Error::SqlInputError { error, msg, .. } => (error, msg.as_str()),
        _ => return error.to_string(),
    };
    format!("SQLite Error {}: '{message}'.", code.extended_code.get() & 0xff)
}

/// The notes in a store file, before it is opened as a store.
pub fn read_meta(path: &str) -> rusqlite::Result<HashMap<String, Option<String>>> {
    let connection = Connection::open(path)?;
    let mut query = connection.prepare("SELECT name, value FROM meta")?;
    query.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?.collect()
}

/// Copies the store while XG uses it, as it is on the disk now, to a file of its own without a WAL. A
/// connection of its own: nobody waits for it.
pub fn copy(path: &str, target: &str) -> rusqlite::Result<()> {
    let store = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    store.busy_timeout(Duration::from_secs(30))?;
    let mut copy = Connection::open(target)?;
    // in one step: SQLite starts again when the store changes between two
    let step = Backup::new(&store, &mut copy)?.step(-1)?;
    if step != StepResult::Done {
        return Err(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            Some("the store is locked".into()),
        ));
    }
    copy.query_row("PRAGMA journal_mode = DELETE", [], |_| Ok(()))
}

/// The longest row that a restore takes: a line of IRC has 16 KB at most, a request of the pages 64 KB.
const LONGEST_ROW: i32 = 1024 * 1024;
/// Names are shorter. What the longer texts of a store have above it is this much at most, together.
const LONG_TEXT: usize = 1024;
const MOST_LONG_TEXT: usize = 32 * 1024 * 1024;

/// Why a file of a stranger is no store that this XG can use. It is changed: XG opens it, as at a start.
pub fn check(path: &str) -> std::result::Result<(), String> {
    let mut header = Vec::new();
    std::fs::File::open(path)
        .and_then(|file| file.take(16).read_to_end(&mut header))
        .map_err(|error| format!("it can not be read: {error}"))?;
    if header != b"SQLite format 3\0" {
        return Err("it is no SQLite database".into());
    }
    let unreadable = |error: &rusqlite::Error| match error.sqlite_error_code() {
        Some(ErrorCode::TooBig) => "it has a row of more than 1 MB".into(),
        _ => format!("it can not be read: {}", describe(error)),
    };
    if let Some(problem) = problem_of(path).map_err(|error| unreadable(&error))? {
        return Err(problem);
    }
    let load = || Store::open(path)?.load();
    load().map(drop).map_err(|error| match error.downcast_ref() {
        Some(error) => unreadable(error),
        None => format!("it can not be read: {}", error.to_string().replace(path, "it")),
    })
}

fn problem_of(path: &str) -> rusqlite::Result<Option<String>> {
    let store = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    // SQLite reads no longer one
    store.set_limit(Limit::SQLITE_LIMIT_LENGTH, LONGEST_ROW)?;
    // no function of its schema runs while it is read
    store.execute_batch("PRAGMA trusted_schema = OFF")?;
    let result: String = store.query_row("PRAGMA quick_check", [], |row| row.get(0))?;
    if result != "ok" {
        return Ok(Some(format!("SQLite finds it damaged: {result}")));
    }
    let own = Connection::open_in_memory()?;
    own.execute_batch(SCHEMA)?;
    let (found, needed) = (objects(&store)?, objects(&own)?);
    own.execute_batch(HISTORY_SCHEMA)?;
    own.execute_batch(NETWORK_SCHEMA)?;
    own.execute_batch(GRAB_SCHEMA)?;
    let known = objects(&own)?;
    let missing = needed.keys().filter(|name| !found.contains_key(*name));
    let missing: Vec<&str> = missing.filter_map(|name| name.strip_prefix("table ")).collect();
    if !missing.is_empty() {
        return Ok(Some(format!("it is no XG store: no table {}", missing.join(", "))));
    }
    // a trigger, a view or another rule of a table would run in XG's own statements
    let foreign = found.iter().filter(|(name, sql)| known.get(*name) != Some(sql));
    let foreign: Vec<&str> = foreign.map(|(name, _)| name.as_str()).take(5).collect();
    if !foreign.is_empty() {
        return Ok(Some(format!("it holds what XG does not make: {}", foreign.join(", "))));
    }
    // not every table is read at the start: a row that is too long shows here
    let mut long = 0;
    for table in found.keys().filter_map(|name| name.strip_prefix("table ")) {
        let mut query = store.prepare(&format!("SELECT * FROM {table}"))?;
        let columns = query.column_count();
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            for column in 0..columns {
                if let ValueRef::Text(bytes) | ValueRef::Blob(bytes) = row.get_ref(column)? {
                    long += bytes.len().saturating_sub(LONG_TEXT);
                }
            }
            if long > MOST_LONG_TEXT {
                return Ok(Some("it has more long texts than XG can have".into()));
            }
        }
    }
    let version: Option<Value> = store
        .query_row("SELECT value FROM meta WHERE name = 'schema_version'", [], |row| {
            row.get(0)
        })
        .optional()?;
    let version = match version {
        Some(Value::Text(version)) => version.trim().parse().ok(),
        Some(Value::Integer(version)) => Some(version),
        _ => None,
    };
    Ok(match version {
        None => Some("it is no XG store: no schema version".into()),
        Some(version) if version > SCHEMA_VERSION => Some(format!(
            "it has schema version {version}, this XG knows up to {SCHEMA_VERSION}: it was written by a newer XG"
        )),
        Some(_) => None,
    })
}

/// What a schema makes, `table server` or `index bot_channel`, and its SQL. Every version of XG wrote the
/// same. Without what SQLite adds: its statistics, and the indexes that have no SQL.
fn objects(store: &Connection) -> rusqlite::Result<BTreeMap<String, String>> {
    let mut query = store.prepare(
        "SELECT type || ' ' || name, sql FROM sqlite_master WHERE sql IS NOT NULL \
         AND name NOT IN ('sqlite_stat1', 'sqlite_stat4', 'sqlite_sequence')",
    )?;
    let object = |row: &Row| {
        let sql: String = row.get(1)?;
        let words: Vec<&str> = sql.split_whitespace().collect();
        Ok((row.get(0)?, words.join(" ")))
    };
    query.query_map([], object)?.collect()
}

/// Seconds. The page shows 30 days.
const MAX_SAMPLE_AGE: i64 = 365 * 24 * 60 * 60;

impl Store {
    pub fn path(folder: &str) -> String {
        format!("{folder}xgobjects.sqlite")
    }

    /// As long as the settings say the history stays.
    pub fn keep(&mut self, settings: &Settings) {
        self.history_age = i64::from(settings.number("HistoryMaxAge")).max(0);
    }

    /// The store that is open already, once more and only to read.
    pub fn read(path: &str) -> Result<Store> {
        Ok(Store::again(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?)
    }

    /// The store that is open already, once more: it waits while the other one writes.
    pub fn beside(path: &str) -> rusqlite::Result<Store> {
        let store = Store::again(path, OpenFlags::SQLITE_OPEN_READ_WRITE)?;
        store.connection.busy_timeout(PATIENCE)?;
        Ok(store)
    }

    fn again(path: &str, flags: OpenFlags) -> rusqlite::Result<Store> {
        Ok(Store {
            connection: Connection::open_with_flags(path, flags | OpenFlags::SQLITE_OPEN_NO_MUTEX)?,
            history_is_new: false,
            history_age: 0,
            failed_writes: 0,
        })
    }

    /// Opens the store, makes a new one when there is none.
    pub fn open(path: &str) -> Result<Store> {
        let mut connection = Connection::open(path)?;
        connection.busy_timeout(PATIENCE)?;
        let mode: String = connection.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if mode != "wal" {
            return Err(format!("SQLite refused WAL mode ({mode}) for {path}").into());
        }
        // a big batch would need a folder for temporary files, which the image does not have
        connection
            .execute_batch("PRAGMA synchronous = NORMAL; PRAGMA foreign_keys = ON; PRAGMA temp_store = MEMORY")?;
        let version: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(format!(
                "{path} has schema version {version}, this XG knows up to {SCHEMA_VERSION}: it was written by a newer XG"
            )
            .into());
        }

        let transaction = connection.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let note = |name: &str, value: &str| {
            transaction.execute(
                "INSERT INTO meta (name, value) VALUES (?1, ?2) ON CONFLICT (name) DO UPDATE SET value = ?2",
                (name, value),
            )
        };
        if version == 0 {
            transaction.execute_batch(SCHEMA)?;
            transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
            note("created_by", XG_VERSION)?;
        }
        let history_is_new = !transaction.table_exists(None, "download")?;
        if history_is_new {
            transaction.execute_batch(HISTORY_SCHEMA)?;
        }
        if !transaction.table_exists(None, "network")? {
            transaction.execute_batch(NETWORK_SCHEMA)?;
        }
        // for a few hours it had the size
        if transaction.column_exists(None, "grab", "size")? {
            transaction.execute_batch("DROP TABLE grab")?;
        }
        if !transaction.table_exists(None, "grab")? {
            transaction.execute_batch(GRAB_SCHEMA)?;
        }
        note("schema_version", &SCHEMA_VERSION.to_string())?;
        note("xg_version", XG_VERSION)?;
        // the GUIDs of four lists, which stay what they were: XG 3.4 to 4.0 need them
        for name in ["servers_guid", "files_guid", "searches_guid", "api_keys_guid"] {
            let query = "SELECT value FROM meta WHERE name = ?1";
            let value: Option<Option<String>> = transaction.query_row(query, [name], |row| row.get(0)).optional()?;
            match value.flatten() {
                Some(value) => drop(Uuid::try_parse(&value)?),
                None => drop(note(name, &Uuid::new_v4().to_string())?),
            }
        }
        transaction.commit()?;

        let message = format!("Open() {path} SQLite {}, schema {SCHEMA_VERSION}", rusqlite::version());
        log(Level::Info, "SqliteStore", &message);
        Ok(Store {
            connection,
            history_is_new,
            history_age: 0,
            failed_writes: 0,
        })
    }

    pub fn load(&self) -> Result<Model> {
        let started = Instant::now();
        let mut model = Model::default();
        // the parents' GUIDs, and where they are
        let mut servers = HashMap::new();
        let mut channels = HashMap::new();
        let mut bots = HashMap::new();

        let mut count = self.each(&SERVER, |row, common| {
            servers.insert(common.guid, model.servers.len());
            model.servers.push(Server {
                common,
                port: row.get(5)?,
                choice: None,
                error: None,
                channels: Vec::new(),
            });
            Ok(())
        })?;
        let mut query = self
            .connection
            .prepare("SELECT server_guid, definition, engine, season FROM network")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let server = Uuid::try_parse(row.get_ref(0)?.as_str()?)?;
            if let Some(&s) = servers.get(&server) {
                model.servers[s].choice = Some(Choice {
                    definition: text(row, 1)?,
                    engine: text(row, 2)?,
                    season: text(row, 3)?,
                });
            }
        }
        count += self.each(&CHANNEL, |row, common| {
            let s = parent(&servers, row)?;
            let list = &mut model.servers[s].channels;
            channels.insert(common.guid, (s, list.len()));
            list.push(Channel {
                common,
                topic: text(row, 6)?,
                user_count: row.get(7)?,
                ask_for_version: row.get(8)?,
                message_after_connect: text(row, 9)?,
                error_code: 0,
                bots: Vec::new(),
            });
            Ok(())
        })?;
        count += self.each(&BOT, |row, common| {
            let (s, c) = parent(&channels, row)?;
            let list = &mut model.servers[s].channels[c].bots;
            bots.insert(common.guid, (s, c, list.len()));
            list.push(Bot {
                last_message: text(row, 6)?,
                last_message_time: date(row, 7)?,
                last_contact: date(row, 8)?,
                info_speed_max: row.get(9)?,
                info_speed_current: row.get(10)?,
                info_slot_total: row.get(11)?,
                info_slot_current: row.get(12)?,
                info_queue_total: row.get(13)?,
                info_queue_current: row.get(14)?,
                passive_dcc_time: date(row, 15)?,
                ..Bot::new(common)
            });
            Ok(())
        })?;
        count += self.each(&PACKET, |row, common| {
            let (s, c, b) = parent(&bots, row)?;
            model.servers[s].channels[c].bots[b].packets.push(Packet {
                common,
                id: row.get(6)?,
                size: row.get(7)?,
                real_size: row.get(8)?,
                real_name: text(row, 9)?,
                last_updated: date(row, 10)?,
                last_mentioned: date(row, 11)?,
                indexed: Indexed::default(),
            });
            Ok(())
        })?;
        let mut dropped: Vec<String> = Vec::new();
        count += self.each(&FILE, |row, common| {
            let tmp_name = text(row, 5)?;
            // it is put behind the Temporary Folder
            if !tmp_name.as_deref().is_some_and(names::is_plain) {
                let message = format!(
                    "Load() drops the file {}: the name of its part is no plain file name",
                    common.name()
                );
                log(Level::Warn, "SqliteStore", &message);
                dropped.push(row.get(0)?);
                return Ok(());
            }
            model.files.push(File {
                common,
                tmp_name,
                size: row.get(6)?,
                current_size: row.get(7)?,
                speed: 0,
                packet: None,
                bot: BotId::default(),
                origin: None,
            });
            Ok(())
        })?;
        count -= dropped.len();
        for file in dropped {
            self.connection.execute("DELETE FROM file WHERE guid = ?", [file])?;
        }
        count += self.each(&SEARCH, |row, common| {
            model.searches.push(Search {
                common,
                size: row.get(5)?,
            });
            Ok(())
        })?;
        count += self.each(&API_KEY, |row, common| {
            model.api_keys.push(ApiKey {
                common,
                error_count: row.get(5)?,
                success_count: row.get(6)?,
            });
            Ok(())
        })?;
        let mut query = self.connection.prepare("SELECT network, bot, name, date FROM grab")?;
        let mut rows = query.query([])?;
        while let Some(row) = rows.next()? {
            let text = |column| Ok::<_, Box<dyn Error + Send + Sync>>(text(row, column)?.unwrap_or_default().into());
            let grab = Grab {
                network: text(0)?,
                bot: text(1)?,
                name: text(2)?,
            };
            model.grabs.insert(grab, date(row, 3)?);
        }
        // a list that grew has room for up to twice as many
        for (s, c, b) in bots.into_values() {
            model.servers[s].channels[c].bots[b].packets.shrink_to_fit();
        }
        let message = format!("Load() {count} objects in {} ms", started.elapsed().as_millis());
        log(Level::Info, "SqliteStore", &message);
        Ok(model)
    }

    /// Reads a table in the order its rows were added: how many there are.
    fn each(&self, table: &Table, mut load: impl FnMut(&Row, Common) -> Result<()>) -> Result<usize> {
        let sql = format!("SELECT guid, {} FROM {} ORDER BY rowid", table.columns, table.name);
        let mut query = self.connection.prepare(&sql)?;
        let mut rows = query.query([])?;
        let mut count = 0;
        while let Some(row) = rows.next()? {
            let common = Common {
                guid: Uuid::try_parse(row.get_ref(0)?.as_str()?)?,
                name: text(row, 1)?,
                enabled: row.get(2)?,
                enabled_time: date(row, 3)?,
                connected_time: date(row, 4)?,
                connected: false,
            };
            load(row, common)?;
            count += 1;
        }
        Ok(count)
    }

    /// Writes what changed since the last batch, all of it or nothing. After a failure, which is false,
    /// the changes wait for the next one.
    pub fn save(&mut self, model: &Mutex<Model>) -> bool {
        let (mut removed, unsaved, ended, mut not_failed, mut grabs) = {
            let mut model = model.lock().unwrap();
            let model = &mut *model;
            let unsaved = take(&mut model.unsaved);
            model.saving = unsaved.clone();
            model.moved = false;
            (
                take(&mut model.removed),
                unsaved,
                // they stay there until the history has them
                model.ended.clone(),
                take(&mut model.not_failed),
                take(&mut model.new_grabs),
            )
        };
        if removed.is_empty() && unsaved.is_empty() && ended.is_empty() && not_failed.is_empty() && grabs.is_empty() {
            return true;
        }
        let written = self.write(model, &removed, &unsaved, (&ended, &not_failed), &grabs);
        let changes = removed.len() + unsaved.len() + ended.len() + grabs.len();
        let mut locked = model.lock().unwrap();
        let saving = take(&mut locked.saving);
        if matches!(written, Ok(true)) {
            locked.ended.drain(..ended.len());
        } else {
            removed.append(&mut locked.removed);
            not_failed.append(&mut locked.not_failed);
            (locked.removed, locked.not_failed) = (removed, not_failed);
            grabs.append(&mut locked.new_grabs);
            locked.new_grabs = grabs;
            for (key, added) in saving {
                *locked.unsaved.entry(key).or_default() |= added;
            }
        }
        drop(locked);
        let error = match written {
            Ok(true) => None,
            Ok(false) => return self.save(model),
            Err(error) => Some(error),
        };
        let Some(error) = error else {
            if self.failed_writes > 0 {
                let message = format!("WritePending() written again after {} failed tries", self.failed_writes);
                log(Level::Info, "SqliteStore", &message);
                self.failed_writes = 0;
            }
            return true;
        };
        // a full disk fails every time: it is said once
        if self.failed_writes == 0 {
            let message = format!(
                "WritePending() {changes} changes are kept and tried again with every batch: {}",
                describe(&error)
            );
            log(Level::Error, "SqliteStore", &message);
        }
        self.failed_writes += 1;
        false
    }

    /// The model is locked for one object at a time, never while SQLite works. False when an object was
    /// removed in the meantime, which moves the others: nothing is written then. A finished file leaves the
    /// store in the same moment as it comes into the history.
    fn write(
        &mut self,
        model: &Mutex<Model>,
        removed: &[(&str, Uuid)],
        unsaved: &BTreeMap<Key, bool>,
        (ended, not_failed): (&[Download], &[Download]),
        grabs: &[Grab],
    ) -> rusqlite::Result<bool> {
        let transaction = self
            .connection
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        for (table, guid) in removed {
            // what is below it goes with it
            transaction.execute(&format!("DELETE FROM {table} WHERE guid = ?1"), [guid.to_string()])?;
        }
        for (&key, &added) in unsaved {
            let (row, choice) = {
                let model = model.lock().unwrap();
                if model.moved {
                    return Ok(false);
                }
                let choice = match key {
                    Key::Server(s) => model.servers[s]
                        .choice
                        .clone()
                        .map(|c| (model.servers[s].common.guid, c)),
                    _ => None,
                };
                (row(&model, key), choice)
            };
            let Some((Table { name, columns }, values)) = row else {
                continue;
            };
            let marks: Vec<String> = (2..=values.len()).map(|mark| format!("?{mark}")).collect();
            let marks = marks.join(", ");
            let sql = if added {
                format!(
                    "INSERT INTO {name} (guid, {columns}) VALUES (?1, {marks})
                    ON CONFLICT (guid) DO UPDATE SET ({columns}) = ({marks})"
                )
            } else {
                // without the parent, which stays the same: its index would be written each time
                let own = columns
                    .split(", ")
                    .zip(2..)
                    .filter(|(column, _)| !column.ends_with("_guid"));
                let own: Vec<String> = own.map(|(column, mark)| format!("{column} = ?{mark}")).collect();
                format!("UPDATE {name} SET {} WHERE guid = ?1", own.join(", "))
            };
            transaction.prepare_cached(&sql)?.execute(params_from_iter(values))?;
            if let Some((server, choice)) = choice {
                transaction.execute(
                    "INSERT INTO network VALUES (?1, ?2, ?3, ?4) ON CONFLICT (server_guid)
                    DO UPDATE SET (definition, engine, season) = (?2, ?3, ?4)",
                    params![server.to_string(), choice.definition, choice.engine, choice.season],
                )?;
            }
        }
        let oldest = match self.history_age {
            0 => NetDate::NEVER,
            days => NetDate::ago(days * 86_400),
        };
        for download in ended {
            insert_download(&transaction, download, oldest)?;
        }
        for Download {
            name, bot, finished, ..
        } in not_failed
        {
            transaction.execute(
                "DELETE FROM download WHERE NOT completed AND name IS ?1 AND bot IS ?2 AND finished = ?3",
                params![name, bot, finished.ticks()],
            )?;
        }
        for grab in grabs {
            let sent = model.lock().unwrap().grabs[grab];
            transaction.execute(
                "INSERT OR IGNORE INTO grab (network, bot, name, date) VALUES (?1, ?2, ?3, ?4)",
                params![grab.network, grab.bot, grab.name, sent.0],
            )?;
        }
        transaction.commit()?;
        Ok(true)
    }

    /// Adds a download, and removes those that ended before `oldest`.
    pub fn add_download(&mut self, download: &Download, oldest: NetDate) -> rusqlite::Result<()> {
        let transaction = self.connection.transaction()?;
        insert_download(&transaction, download, oldest)?;
        transaction.commit()
    }

    /// Removes the last failure of a file from the history: it came in the end. Not what a job says, nor
    /// one with the message `but`.
    pub fn forget_failure(&self, name: &str, size: i64, but: &str) -> Result<()> {
        self.connection.execute(
            "DELETE FROM download WHERE id = (SELECT MAX(id) FROM download
                WHERE NOT completed AND nzo_id IS NULL AND name = ?1 AND size = ?2 AND message IS NOT ?3)",
            params![name, size, but],
        )?;
        Ok(())
    }

    /// The downloads that ended since `oldest`: `take` of them after the first `skip`, and how many
    /// there are in all; each with its ID. The filter and the order are the SQL of DOWNLOAD_FILTERS and DOWNLOAD_SORT_KEYS.
    pub fn downloads(
        &self,
        oldest: NetDate,
        filter: &'static str,
        order: &[&'static str],
        descending: bool,
        skip: i64,
        take: i32,
    ) -> Result<(Vec<(i64, Download)>, i32)> {
        let from = format!("FROM download WHERE finished >= ?1{filter}");
        let count = format!("SELECT COUNT(*) {from}");
        let total = self.connection.query_row(&count, [oldest.ticks()], |row| row.get(0))?;
        let direction = if descending { " DESC, " } else { ", " };
        let order: String = order.iter().flat_map(|column| [*column, direction]).collect();
        // the newest first among equals
        let mut query = self.connection.prepare(&format!(
            "SELECT nzo_id, name, manual, client, category, bot, network, size, started, finished, completed,
                message, path, id {from} ORDER BY {order}finished DESC, id DESC LIMIT ?2 OFFSET ?3"
        ))?;
        let mut rows = query.query((oldest.ticks(), take, skip))?;
        let mut downloads = Vec::new();
        while let Some(row) = rows.next()? {
            let download = Download {
                nzo_id: text(row, 0)?,
                name: text(row, 1)?,
                manual: row.get(2)?,
                client: text(row, 3)?,
                category: text(row, 4)?,
                bot: text(row, 5)?,
                network: text(row, 6)?,
                size: row.get(7)?,
                started: row.get::<_, Option<i64>>(8)?.map(NetDate::utc),
                finished: NetDate::utc(row.get(9)?),
                completed: row.get(10)?,
                message: text(row, 11)?,
                path: text(row, 12)?,
            };
            downloads.push((row.get(13)?, download));
        }
        Ok((downloads, total))
    }

    /// Another one after every change of the history.
    pub fn history_version(&self) -> Result<[i64; 4]> {
        let query =
            "SELECT COUNT(*), IFNULL(MAX(id), 0), IFNULL(MIN(finished), 0), IFNULL(MAX(finished), 0) FROM download";
        let version = |row: &Row| Ok([row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?]);
        Ok(self.connection.query_row(query, [], version)?)
    }

    /// What `of` makes of the name, the path, the size and the end of each finished download.
    pub fn completed<T>(&self, of: impl Fn(Option<&str>, Option<&str>, i64, NetDate) -> Vec<T>) -> Result<Vec<T>> {
        let query = "SELECT name, path, size, finished FROM download WHERE completed = 1";
        let mut query = self.connection.prepare(query)?;
        let mut rows = query.query([])?;
        let mut all = Vec::new();
        while let Some(row) = rows.next()? {
            let (name, path) = (text(row, 0)?, text(row, 1)?);
            let finished = NetDate::utc(row.get(3)?);
            all.extend(of(name.as_deref(), path.as_deref(), row.get(2)?, finished));
        }
        Ok(all)
    }

    /// Empties the history: how many there were.
    pub fn clear_downloads(&self) -> rusqlite::Result<usize> {
        self.connection.execute("DELETE FROM download", [])
    }

    pub fn add_snapshot(&mut self, snapshot: &Snapshot) -> rusqlite::Result<()> {
        let transaction = self.connection.transaction()?;
        transaction.execute(
            "INSERT INTO snapshot (time, bytes_received, bots_online, packets) VALUES (?1, ?2, ?3, ?4)",
            (
                snapshot.time,
                snapshot.bytes_received,
                snapshot.bots_online,
                snapshot.packets,
            ),
        )?;
        let id = transaction.last_insert_rowid();
        transaction.execute("DELETE FROM snapshot WHERE time < ?1", [snapshot.time - MAX_SAMPLE_AGE])?;
        for network in &snapshot.networks {
            // a network is there once, under its last name
            let server: i64 = transaction.query_row(
                "INSERT INTO snapshot_server (server_guid, name) VALUES (?1, ?2)
                ON CONFLICT (server_guid) DO UPDATE SET name = excluded.name RETURNING id",
                (network.server.to_string(), &network.name),
                |row| row.get(0),
            )?;
            transaction.execute(
                "INSERT INTO snapshot_network (snapshot_id, server, connected) VALUES (?1, ?2, ?3)",
                (id, server, network.connected),
            )?;
        }
        transaction.commit()
    }

    /// The time of the oldest sample.
    pub fn first_snapshot_time(&self) -> rusqlite::Result<Option<i64>> {
        self.connection
            .query_row("SELECT MIN(time) FROM snapshot", [], |row| row.get(0))
    }

    /// The samples from one time to another, both included, oldest first.
    pub fn snapshots(&self, from: i64, to: i64) -> Result<Vec<Snapshot>> {
        let mut snapshots = Vec::new();
        let mut by_id = HashMap::new();
        let mut query = self.connection.prepare(
            "SELECT id, time, bytes_received, bots_online, packets FROM snapshot
            WHERE time BETWEEN ?1 AND ?2 ORDER BY time, id",
        )?;
        let mut rows = query.query((from, to))?;
        while let Some(row) = rows.next()? {
            by_id.insert(row.get::<_, i64>(0)?, snapshots.len());
            snapshots.push(Snapshot {
                time: row.get(1)?,
                bytes_received: row.get(2)?,
                bots_online: row.get(3)?,
                packets: row.get(4)?,
                networks: Vec::new(),
            });
        }
        let mut query = self.connection.prepare(
            "SELECT n.snapshot_id, v.server_guid, v.name, n.connected FROM snapshot_network n
            JOIN snapshot s ON s.id = n.snapshot_id JOIN snapshot_server v ON v.id = n.server
            WHERE s.time BETWEEN ?1 AND ?2 ORDER BY n.snapshot_id, n.server",
        )?;
        let mut rows = query.query((from, to))?;
        while let Some(row) = rows.next()? {
            snapshots[by_id[&row.get(0)?]].networks.push(Network {
                server: Uuid::try_parse(row.get_ref(1)?.as_str()?)?,
                name: text(row, 2)?,
                connected: row.get(3)?,
            });
        }
        Ok(snapshots)
    }
}

/// Where the parent is; its GUID is the sixth column.
fn parent<T: Copy>(parents: &HashMap<Uuid, T>, row: &Row) -> Result<T> {
    let guid = Uuid::try_parse(row.get_ref(5)?.as_str()?)?;
    let missing = || format!("The given key '{guid}' was not present in the dictionary.").into();
    parents.get(&guid).copied().ok_or_else(missing)
}

fn date(row: &Row, column: usize) -> Result<NetDate> {
    NetDate::from_binary(row.get(column)?).ok_or_else(|| {
        "The binary data must result in a DateTime with ticks between DateTime.MinValue.Ticks and \
         DateTime.MaxValue.Ticks. (Parameter 'dateData')"
            .into()
    })
}

/// U+FFFD for what is no UTF-8.
fn text(row: &Row, column: usize) -> Result<Text> {
    match row.get_ref(column)? {
        ValueRef::Null => Ok(None),
        ValueRef::Text(bytes) => Ok(Some(String::from_utf8_lossy(bytes).into())),
        other => Err(format!("{} instead of a text", other.data_type()).into()),
    }
}

/// The table of an object and its values: the GUID, then those of the table's columns.
/// None for a packet that was removed meanwhile.
fn row(model: &Model, key: Key) -> Option<(Table, Vec<Value>)> {
    let string = |text: &Text| Value::from(text.as_deref().map(String::from));
    let (table, common, parent, own) = match key {
        Key::Server(s) => {
            let server = &model.servers[s];
            (SERVER, &server.common, None, vec![server.port.into()])
        }
        Key::Channel(s, c) => {
            let server = &model.servers[s];
            let channel = &server.channels[c];
            let own = vec![
                string(&channel.topic),
                channel.user_count.into(),
                channel.ask_for_version.into(),
                string(&channel.message_after_connect),
            ];
            (CHANNEL, &channel.common, Some(&server.common), own)
        }
        Key::Bot(s, c, b) => {
            let channel = &model.servers[s].channels[c];
            let bot = &channel.bots[b];
            let own = vec![
                string(&bot.last_message),
                bot.last_message_time.0.into(),
                bot.last_contact.0.into(),
                bot.info_speed_max.into(),
                bot.info_speed_current.into(),
                bot.info_slot_total.into(),
                bot.info_slot_current.into(),
                bot.info_queue_total.into(),
                bot.info_queue_current.into(),
                bot.passive_dcc_time.0.into(),
            ];
            (BOT, &bot.common, Some(&channel.common), own)
        }
        Key::Packet(s, c, b, p) => {
            let bot = &model.servers[s].channels[c].bots[b];
            let packet = bot.packets.get(p)?;
            let own = vec![
                packet.id.into(),
                packet.size.into(),
                packet.real_size.into(),
                string(&packet.real_name),
                packet.last_updated.0.into(),
                packet.last_mentioned.0.into(),
            ];
            (PACKET, &packet.common, Some(&bot.common), own)
        }
        Key::File(f) => {
            // removed since the batch began
            let file = model.files.get(f)?;
            let own = vec![string(&file.tmp_name), file.size.into(), file.current_size.into()];
            (FILE, &file.common, None, own)
        }
        Key::Search(s) => {
            let search = &model.searches[s];
            (SEARCH, &search.common, None, vec![search.size.into()])
        }
        Key::ApiKey(k) => {
            let api_key = &model.api_keys[k];
            let own = vec![api_key.error_count.into(), api_key.success_count.into()];
            (API_KEY, &api_key.common, None, own)
        }
    };
    // a GUID goes in as XG's: lowercase text with dashes
    let mut values = vec![
        common.guid.to_string().into(),
        string(&common.name),
        common.enabled.into(),
        common.enabled_time.0.into(),
        common.connected_time.0.into(),
    ];
    values.extend(parent.map(|parent| parent.guid.to_string().into()));
    values.extend(own);
    Some((table, values))
}

#[cfg(test)]
pub mod tests {
    use std::path::PathBuf;

    use super::*;

    const NEVER: i64 = 1 << 62;
    const TABLES: [&str; 11] = [
        "server",
        "channel",
        "bot",
        "packet",
        "file",
        "search",
        "api_key",
        "download",
        "snapshot",
        "snapshot_server",
        "snapshot_network",
    ];

    /// A folder of its own for a test, removed after it.
    pub struct Folder(pub PathBuf);

    impl Folder {
        #[expect(clippy::new_without_default)]
        pub fn new() -> Folder {
            let folder = std::env::temp_dir().join(format!("xg-store-{}", Uuid::new_v4()));
            std::fs::create_dir(&folder).unwrap();
            Folder(folder)
        }

        pub fn path(&self, name: &str) -> String {
            self.0.join(name).to_str().unwrap().into()
        }
    }

    impl Drop for Folder {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn sql(path: &str, sql: &str) {
        Connection::open(path).unwrap().execute_batch(sql).unwrap();
    }

    /// Every value of every table, in the order of the rows.
    fn dump(path: &str) -> Vec<String> {
        let connection = Connection::open(path).unwrap();
        let check: String = connection
            .query_row("PRAGMA integrity_check", [], |row| row.get(0))
            .unwrap();
        assert_eq!(check, "ok");
        let mut lines = Vec::new();
        for table in TABLES {
            let mut query = connection.prepare(&format!("SELECT * FROM {table}")).unwrap();
            let columns = query.column_count();
            let mut rows = query.query([]).unwrap();
            while let Some(row) = rows.next().unwrap() {
                let values: Vec<Value> = (0..columns).map(|column| row.get(column).unwrap()).collect();
                lines.push(format!("{table} {values:?}"));
            }
        }
        lines
    }

    fn guid(number: u32) -> String {
        format!("00000000-0000-4000-8000-{number:012x}")
    }

    /// One of everything, with values at the limits.
    fn unusual(path: &str) {
        drop(Store::open(path).unwrap());
        let long = "Ünïcödé 日本語 🎬 עברית ".repeat(5000);
        let max = 3_155_378_975_999_999_999_i64;
        let connection = Connection::open(path).unwrap();
        let g = guid;
        let add = |table: &str, values: &[&dyn rusqlite::ToSql]| {
            let marks = vec!["?"; values.len()].join(", ");
            connection
                .execute(&format!("INSERT INTO {table} VALUES ({marks})"), values)
                .unwrap();
        };
        add("server", &[&g(1), &long, &1, &0, &max, &i32::MAX]);
        add("server", &[&g(2), &None::<String>, &0, &i64::MIN, &(max | NEVER), &-1]);
        add("channel", &[&g(3), &g(2), &"#ä", &1, &1, &2, &long, &i32::MIN, &1, &""]);
        add(
            "channel",
            &[&g(4), &g(1), &"", &0, &1, &2, &None::<String>, &0, &0, &None::<String>],
        );
        for (bot, message) in [(5, None), (6, Some("\u{1}\r\n'\""))] {
            let (low, high) = (i64::MIN, i64::MAX);
            add(
                "bot",
                &[
                    &g(bot),
                    &g(3),
                    &g(bot),
                    &0,
                    &NEVER,
                    &(i64::MIN | (NEVER - 1)),
                    &message,
                    &NEVER,
                    &3,
                    &low,
                    &high,
                    &i32::MIN,
                    &i32::MAX,
                    &-1,
                    &1,
                    &NEVER,
                ],
            );
        }
        add(
            "packet",
            &[
                &g(7),
                &g(6),
                &long,
                &1,
                &1,
                &2,
                &-1,
                &i64::MAX,
                &i64::MIN,
                &None::<String>,
                &3,
                &4,
            ],
        );
        add(
            "packet",
            &[&g(8), &g(5), &"a", &0, &1, &2, &i32::MAX, &0, &0, &"", &3, &4],
        );
        add(
            "packet",
            &[&g(9), &g(6), &None::<String>, &0, &1, &2, &7, &1, &2, &"b", &3, &4],
        );
        add("file", &[&g(10), &long, &1, &1, &2, &"..\\ é\n", &i64::MAX, &5]);
        add("search", &[&g(11), &"日本", &1, &1, &2, &i64::MIN]);
        add("api_key", &[&g(12), &"", &1, &1, &2, &i32::MAX, &-3]);
    }

    /// The tables of a store that is there only get those that it lacks, so a new one must have the same.
    #[test]
    fn a_new_store_has_the_tables_of_4_0() {
        let tables = |path: &str| -> Vec<String> {
            let store = Connection::open(path).unwrap();
            let mut query = store
                .prepare("SELECT sql FROM sqlite_master WHERE sql NOT NULL ORDER BY name")
                .unwrap();
            let rows = query.query_map([], |row| row.get(0)).unwrap();
            rows.map(|sql| sql.unwrap()).collect()
        };
        let folder = Folder::new();
        let (old, new) = (folder.path("old"), folder.path("new"));
        let backup = std::fs::File::open(concat!(env!("CARGO_MANIFEST_DIR"), "/../tools/lab/old/4.0.zip")).unwrap();
        let mut backup = zip::ZipArchive::new(backup).unwrap();
        let mut file = std::fs::File::create(&old).unwrap();
        std::io::copy(&mut backup.by_name("xgobjects.sqlite").unwrap(), &mut file).unwrap();
        Store::open(&new).unwrap();
        Store::open(&old).unwrap();
        assert_eq!(tables(&new), tables(&old));
        assert!(tables(&new).len() > 10);
    }

    #[test]
    fn the_date_of_a_grab_is_kept() {
        let folder = Folder::new();
        let path = folder.path("store");
        let model = Mutex::new(Model::default());
        let sent = NetDate::now();
        let grab = Grab::listed("some show s01e04");
        for date in [sent, NetDate::ago(0)] {
            model.lock().unwrap().remember(grab.clone(), date);
            assert!(Store::open(&path).unwrap().save(&model));
        }
        assert!(model.lock().unwrap().new_grabs.is_empty());
        let loaded = Store::open(&path).unwrap().load().unwrap();
        assert_eq!(loaded.grabs, HashMap::from([(grab, sent)]));
        assert_eq!(check(&path), Ok(()));
    }

    #[test]
    fn everything_is_written_as_it_was() {
        let folder = Folder::new();
        let (path, copy) = (folder.path("store"), folder.path("copy"));
        unusual(&path);
        let before = dump(&path);

        let mut store = Store::open(&path).unwrap();
        assert!(!store.history_is_new);
        let model = Mutex::new(store.load().unwrap());
        let keys = model.lock().unwrap().keys();
        assert_eq!(keys.len(), 12);
        for &key in &keys {
            model.lock().unwrap().touch(key);
        }
        assert!(store.save(&model));
        assert_eq!(dump(&path), before);

        // as new objects, in a new store
        for &key in &keys {
            model.lock().unwrap().added(key);
        }
        assert!(Store::open(&copy).unwrap().save(&model));
        assert_eq!(dump(&copy), rows_by_parent(before));
        assert!(model.lock().unwrap().unsaved.is_empty());
    }

    #[test]
    fn a_known_packet_keeps_its_bot() {
        let folder = Folder::new();
        let path = folder.path("store");
        unusual(&path);
        let mut store = Store::open(&path).unwrap();
        let model = Mutex::new(store.load().unwrap());
        // an UPDATE that names the column writes its index, also with the same value
        let trigger = "CREATE TEMP TRIGGER parent BEFORE UPDATE OF bot_guid ON packet
            BEGIN SELECT RAISE(ABORT, 'the bot is written'); END";
        store.connection.execute_batch(trigger).unwrap();
        let packets = |model: &Model| -> Vec<_> {
            let packets = model.servers[1].channels[0].bots[0].packets.iter();
            packets.map(|packet| (packet.common.guid, packet.size)).collect()
        };
        let before = packets(&model.lock().unwrap());
        announce(&model, 1);
        assert!(store.save(&model));
        let after = packets(&store.load().unwrap());
        assert_eq!(after, packets(&model.lock().unwrap()));
        assert_eq!(
            (after.len(), after[0]),
            (before.len() + 1, (before[0].0, before[0].1 + 1))
        );
    }

    #[test]
    fn packets_removed_in_the_middle_of_a_batch() {
        let folder = Folder::new();
        let path = folder.path("store");
        unusual(&path);
        let mut store = Store::open(&path).unwrap();
        let model = Mutex::new(store.load().unwrap());
        let ids = [70, 10, 80, 20, 30];
        {
            let mut model = model.lock().unwrap();
            let packets = &mut model.servers[1].channels[0].bots[0].packets;
            let last = packets.pop().unwrap();
            packets.extend(ids.map(|id| Packet {
                common: Common::new(&id.to_string()),
                id,
                real_name: None,
                ..last
            }));
            model.removed.push(("packet", last.common.guid));
            let count = model.servers[1].channels[0].bots[0].packets.len();
            (count - ids.len()..count).for_each(|p| model.added(Key::Packet(1, 0, 0, p)));
        }
        // the writer has its list, then a bot says that its packets from 70 on are gone
        let (removed, unsaved) = {
            let mut model = model.lock().unwrap();
            let lists = (std::mem::take(&mut model.removed), std::mem::take(&mut model.unsaved));
            model.remove_packets(1, 0, 0, 70);
            lists
        };
        store.write(&model, &removed, &unsaved, (&[], &[]), &[]).unwrap();
        assert!(store.save(&model));
        let packets = |model: &Model| -> Vec<(Uuid, i32)> {
            let packets = model.servers[1].channels[0].bots[0].packets.iter();
            let mut packets: Vec<_> = packets.map(|packet| (packet.common.guid, packet.id)).collect();
            packets.sort();
            packets
        };
        let left = packets(&model.lock().unwrap());
        assert_eq!(left.iter().filter(|(_, id)| ids.contains(id)).count(), 3);
        assert_eq!(packets(&store.load().unwrap()), left);
    }

    #[test]
    fn packets_that_go_while_a_batch_fails() {
        let folder = Folder::new();
        let path = folder.path("store");
        unusual(&path);
        let mut store = Store::open(&path).unwrap();
        let model = Mutex::new(store.load().unwrap());
        announce(&model, 100);
        let mut model = model.into_inner().unwrap();
        // as save() does, whose write fails after a bot said that its packets from 70 on are gone
        model.saving = std::mem::take(&mut model.unsaved);
        model.remove_packets(1, 0, 0, 70);
        let saving = std::mem::take(&mut model.saving);
        model.unsaved.extend(saving);
        // the next clean-up looks up all that is unsaved
        let server = &mut model.servers[1];
        server.common.connected = true;
        server.channels[0].common.connected = true;
        server.channels[0].bots[0].common.connected = true;
        let left = &mut server.channels[0].bots[1];
        left.common.connected = false;
        left.last_contact = NetDate::default();
        left.packets.clear();
        assert_eq!(model.remove_offline_bots(NetDate::now()), 1);
        let model = Mutex::new(model);
        assert!(store.save(&model));
    }

    #[test]
    fn a_store_of_4_1_gets_the_table_of_the_networks() {
        let folder = Folder::new();
        let path = folder.path("store");
        unusual(&path);
        sql(&path, "DROP TABLE network");
        assert_eq!(check(&path), Ok(()));
        sql(&path, "DROP TABLE network");
        let mut store = Store::open(&path).unwrap();
        let mut model = store.load().unwrap();
        let servers = model.servers.len();
        assert!(servers > 0 && model.servers.iter().all(|server| server.choice.is_none()));
        let choice = Some(Choice {
            definition: None,
            engine: Some("xdccEu".into()),
            season: Some("{season}x".into()),
        });
        model.servers[0].choice = choice.clone();
        model.touch(Key::Server(0));
        let model = Mutex::new(model);
        assert!(store.save(&model));
        assert_eq!(store.load().unwrap().servers[0].choice, choice);
        assert_eq!(check(&path), Ok(()));
        // it goes with its server
        model.lock().unwrap().remove(Key::Server(0));
        assert!(store.save(&model));
        let query = "SELECT count(*) FROM network";
        let left: i64 = store.connection.query_row(query, [], |row| row.get(0)).unwrap();
        assert_eq!((left, store.load().unwrap().servers.len()), (0, servers - 1));
    }

    /// The writer has its list of what changed, then a server goes: the others move up.
    #[test]
    fn a_server_removed_in_the_middle_of_a_batch() {
        let folder = Folder::new();
        let path = folder.path("store");
        let mut store = Store::open(&path).unwrap();
        let mut model = Model::default();
        for name in ["a", "b", "c"] {
            model.servers.push(Server {
                common: Common::new(name),
                port: 1,
                choice: None,
                error: None,
                channels: Vec::new(),
            });
            model.added(Key::Server(model.servers.len() - 1));
        }
        let model = Mutex::new(model);
        let names = |model: &Model| -> Vec<(String, i32)> {
            let mut names: Vec<_> = model.servers.iter().map(|s| (s.common.name().into(), s.port)).collect();
            names.sort();
            names
        };
        assert!(store.save(&model));
        // a lock that is held makes the writer wait where the server goes
        for removed_first in [false, true] {
            let mut locked = model.lock().unwrap();
            let last = locked.servers.len() - 1;
            locked.servers[last].port += 1;
            locked.touch(Key::Server(last));
            let unsaved = std::mem::take(&mut locked.unsaved);
            locked.saving = unsaved.clone();
            locked.moved = false;
            if removed_first {
                locked.remove(Key::Server(0));
                assert_eq!(locked.saving.keys().collect::<Vec<_>>(), [&Key::Server(last - 1)]);
            }
            drop(locked);
            // nothing is written once the places are others
            assert_eq!(
                store.write(&model, &[], &unsaved, (&[], &[]), &[]).unwrap(),
                !removed_first
            );
        }
        let mut locked = model.lock().unwrap();
        locked.unsaved = std::mem::take(&mut locked.saving);
        drop(locked);
        assert!(store.save(&model));
        assert_eq!(names(&store.load().unwrap()), [("b".into(), 1), ("c".into(), 3)]);
    }

    /// A batch adds the children of one parent after another.
    fn rows_by_parent(mut lines: Vec<String>) -> Vec<String> {
        let first = lines.iter().position(|line| line.starts_with("channel")).unwrap();
        lines.swap(first, first + 1);
        let first = lines.iter().position(|line| line.starts_with("packet")).unwrap();
        lines.swap(first, first + 1);
        lines
    }

    #[test]
    fn text_that_is_no_utf_8_is_read() {
        let folder = Folder::new();
        let path = folder.path("store");
        unusual(&path);
        sql(&path, "UPDATE search SET name = 'a' || char(0) || 'b'");
        sql(&path, "UPDATE api_key SET name = CAST(x'61ff62e282' AS TEXT)");
        let model = Store::open(&path).unwrap().load().unwrap();
        assert_eq!(model.searches[0].common.name(), "a\0b");
        assert_eq!(model.api_keys[0].common.name(), "a\u{fffd}b\u{fffd}");
    }

    #[test]
    fn what_it_can_not_read() {
        let folder = Folder::new();
        for (n, (change, why)) in [
            ("PRAGMA user_version = 2", "has schema version 2, this XG knows up to 1"),
            ("PRAGMA user_version = 0", "table meta already exists"),
            ("UPDATE server SET port = 2147483648", "out of range"),
            (
                "UPDATE server SET enabled_time = 3155378976000000000",
                "must result in a DateTime",
            ),
            (
                "PRAGMA foreign_keys = OFF; UPDATE server SET guid = 'x' WHERE port = -1",
                "UUID",
            ),
            ("UPDATE meta SET value = 'x' WHERE name = 'files_guid'", "UUID"),
            ("UPDATE search SET name = x'61'", "instead of a text"),
            (
                "PRAGMA foreign_keys = OFF; DELETE FROM bot",
                "was not present in the dictionary",
            ),
            ("DROP TABLE packet", "no such table: packet"),
        ]
        .into_iter()
        .enumerate()
        {
            let path = folder.path(&n.to_string());
            unusual(&path);
            sql(&path, change);
            let error = Store::open(&path).and_then(|store| store.load()).err().unwrap();
            assert!(error.to_string().contains(why), "{change}: {error}");
        }
    }

    #[test]
    fn the_name_of_a_part_is_a_name_only() {
        let folder = Folder::new();
        let path = folder.path("store");
        drop(Store::open(&path).unwrap());
        let names = [
            "'amkv.1'",
            "'..amkv'",
            "'../xg.config'",
            "'/etc/passwd'",
            "'..'",
            "'.'",
            "''",
            "NULL",
        ];
        for (n, name) in names.into_iter().enumerate() {
            let file = Uuid::from_u128(n as u128);
            sql(
                &path,
                &format!("INSERT INTO file VALUES ('{file}', 'a.mkv', 0, 0, 0, {name}, 1, 1)"),
            );
        }
        // the others are gone for good
        for _ in 0..2 {
            let files = Store::open(&path).unwrap().load().unwrap().files;
            let names: Vec<_> = files.iter().map(|file| file.tmp_name.as_deref().unwrap()).collect();
            assert_eq!(names, ["amkv.1", "..amkv"]);
        }
        let left: i64 = Connection::open(&path)
            .unwrap()
            .query_row("SELECT count(*) FROM file", [], |row| row.get(0))
            .unwrap();
        assert_eq!(left, 2);
    }

    #[test]
    fn older_stores_get_what_they_miss() {
        let folder = Folder::new();
        let path = folder.path("store");
        unusual(&path);
        let before = dump(&path);
        sql(
            &path,
            "DROP TABLE download; UPDATE meta SET value = NULL WHERE name = 'files_guid'",
        );
        assert!(Store::open(&path).unwrap().history_is_new);
        assert!(!Store::open(&path).unwrap().history_is_new);
        assert_eq!(dump(&path), before);
        assert!(Uuid::try_parse(read_meta(&path).unwrap()["files_guid"].as_ref().unwrap()).is_ok());

        // an empty file is a new store
        std::fs::write(folder.path("empty"), "").unwrap();
        assert!(
            Store::open(&folder.path("empty"))
                .unwrap()
                .load()
                .unwrap()
                .keys()
                .is_empty()
        );
        assert_eq!(
            read_meta(&folder.path("empty")).unwrap()["created_by"].as_deref(),
            Some(XG_VERSION)
        );
    }

    /// Only a restore has a limit: the store that is there is taken as it is.
    #[test]
    fn a_long_row_is_read_at_the_start() {
        let folder = Folder::new();
        let path = folder.path("store");
        drop(Store::open(&path).unwrap());
        let long =
            "INSERT INTO server VALUES ('0f8fad5b-d9cb-469f-a165-70867728950e', hex(zeroblob(1000000)), 1, 0, 0, 1)";
        sql(&path, long);
        let mut store = Store::open(&path).unwrap();
        let mut model = store.load().unwrap();
        assert_eq!(model.servers[0].common.name().len(), 2_000_000);
        // and written
        model.servers[0].port = 2;
        model.touch(Key::Server(0));
        assert!(store.save(&Mutex::new(model)));
        assert!(check(&path).unwrap_err().contains("a row of more than 1 MB"));
    }

    #[test]
    fn duplicates_go_at_the_start() {
        let folder = Folder::new();
        let path = folder.path("store");
        drop(Store::open(&path).unwrap());
        let connection = Connection::open(&path).unwrap();
        // the same server twice, a channel twice, a bot twice, and one bot in two channels
        for (guid_, name) in [(1, "irc"), (2, "irc"), (3, "other")] {
            let values = (guid(guid_), name);
            connection
                .execute("INSERT INTO server VALUES (?1, ?2, 0, 0, 0, 1)", values)
                .unwrap();
        }
        for (guid_, server, name) in [(11, 1, "#a"), (12, 1, "#a"), (13, 2, "#b"), (14, 3, "#a")] {
            let values = (guid(guid_), guid(server), name);
            let channel = "INSERT INTO channel VALUES (?1, ?2, ?3, 0, 0, 0, NULL, 0, 0, NULL)";
            connection.execute(channel, values).unwrap();
        }
        for (guid_, channel, name) in [(21, 11, "Bot"), (22, 11, "Bot"), (23, 13, "Bot"), (24, 14, "bot ")] {
            let values = (guid(guid_), guid(channel), name);
            let bot = "INSERT INTO bot VALUES (?1, ?2, ?3, 0, 0, 0, NULL, 0, 0, 0, 0, 0, 0, 0, 0, 0)";
            connection.execute(bot, values).unwrap();
        }
        for (guid_, bot, enabled, id, name) in [
            (31, 21, 0, 1, "one"),
            (32, 21, 0, 1, "again"),
            (33, 21, 0, 2, "two"),
            (34, 21, 1, 3, "asked"),
            (35, 24, 0, 1, "one"),
            (36, 24, 1, 2, "two"),
            (37, 24, 1, 3, "asked"),
            (38, 24, 0, 4, "four"),
        ] {
            let values = (guid(guid_), guid(bot), name, enabled, id);
            let packet = "INSERT INTO packet VALUES (?1, ?2, ?3, ?4, 0, 0, ?5, 5, 0, '', 0, 0)";
            connection.execute(packet, values).unwrap();
        }

        let mut store = Store::open(&path).unwrap();
        let mut model = store.load().unwrap();
        assert_eq!(model.remove_duplicates(), 2);
        assert_eq!(model.keys().len(), 2 + 2 + 2 + 5);
        assert!(store.save(&Mutex::new(model)));
        let mut query = connection
            .prepare("SELECT guid FROM server UNION ALL SELECT guid FROM channel UNION ALL SELECT guid FROM bot UNION ALL SELECT guid FROM packet")
            .unwrap();
        let mut left: Vec<String> = query
            .query_map([], |row| row.get(0))
            .unwrap()
            .map(|g| g.unwrap())
            .collect();
        left.sort();
        assert_eq!(left, [1, 3, 11, 14, 21, 24, 31, 34, 36, 37, 38].map(guid));
    }

    #[test]
    fn a_bot_is_the_same_in_upper_and_lower_case() {
        for (one, other, copies) in [("ΟΔΟΣ", "οδοσ", 1), ("ΟΔΟΣ", "οδος", 0), ("İx", "i\u{307}x", 0)]
        {
            let folder = Folder::new();
            let path = folder.path("store");
            let store = Store::open(&path).unwrap();
            for (n, name) in [(1, one), (2, other)] {
                let guid = guid(n);
                sql(
                    &path,
                    &format!(
                        "INSERT INTO server VALUES ('{guid}', '{n}', 0, 0, 0, 1);
                        INSERT INTO channel VALUES ('{guid}', '{guid}', '#a', 0, 0, 0, NULL, 0, 0, NULL);
                        INSERT INTO bot VALUES ('{guid}', '{guid}', '{name}', 0, 0, 0, NULL, 0, 0, 0, 0, 0, 0, 0, 0, 0);
                        INSERT INTO packet VALUES ('{guid}', '{guid}', 'pack', 0, 0, 0, 1, 5, 0, '', 0, 0)"
                    ),
                );
            }
            assert_eq!(store.load().unwrap().remove_duplicates(), copies, "{one} {other}");
        }
    }

    /// Changes the first packet and adds `count` more.
    fn announce(model: &Mutex<Model>, count: i32) {
        let mut model = model.lock().unwrap();
        let packets = &mut model.servers[1].channels[0].bots[0].packets;
        packets[0].size += 1;
        let first = packets.len();
        for id in 0..count {
            packets.push(Packet {
                common: Common::new(&"a name of some length ".repeat(10)),
                id,
                size: 1,
                real_size: 0,
                real_name: None,
                last_updated: NetDate::now(),
                last_mentioned: NetDate::now(),
                indexed: Indexed::default(),
            });
        }
        let last = packets.len();
        model.touch(Key::Packet(1, 0, 0, 0));
        for p in first..last {
            model.added(Key::Packet(1, 0, 0, p));
        }
    }

    #[test]
    fn a_full_disk_loses_nothing() {
        let folder = Folder::new();
        let path = folder.path("store");
        unusual(&path);
        let before = dump(&path);
        let mut store = Store::open(&path).unwrap();
        let model = Mutex::new(store.load().unwrap());
        let limit = |store: &Store, pages: i64| {
            let sql = format!("PRAGMA max_page_count = {pages}");
            store
                .connection
                .query_row(&sql, [], |row| row.get::<_, i64>(0))
                .unwrap()
        };
        limit(&store, 1);
        // a finished file is in the store or in the history, never in both or in none
        let files = {
            let mut model = model.lock().unwrap();
            model.remove(Key::File(0));
            model.ended.push(Download::default());
            model.files.len()
        };
        for _ in 0..3 {
            announce(&model, 2000);
            assert!(!store.save(&model));
            assert_eq!(dump(&path), before);
        }
        assert_eq!(model.lock().unwrap().unsaved.len(), 6001);
        limit(&store, 1_000_000);
        assert!(store.save(&model));
        assert_eq!((store.failed_writes, dump(&path).len()), (0, before.len() + 6000));
        let count = |table| {
            store
                .connection
                .query_row(&format!("SELECT count(*) FROM {table}"), [], |row| row.get(0))
        };
        assert_eq!(count("file"), Ok(files as i64));
        assert!(count("download").unwrap() > 0 && model.lock().unwrap().ended.is_empty());
        assert!(
            !dump(&path).iter().any(|line| before[7] == *line),
            "the change is not there"
        );
    }

    /// The power goes while a batch is written: any part of it may have reached the disk.
    #[test]
    fn a_crash_leaves_all_of_a_batch_or_nothing() {
        let folder = Folder::new();
        let (path, wal) = (folder.path("store"), folder.path("store-wal"));
        unusual(&path);
        let mut store = Store::open(&path).unwrap();
        let model = Mutex::new(store.load().unwrap());
        announce(&model, 20);
        assert!(store.save(&model));
        // the log is not emptied from here on
        let _reader = Connection::open(&path).unwrap();
        let (first, start) = (dump(&path), std::fs::metadata(&wal).unwrap().len());
        announce(&model, 100);
        assert!(store.save(&model));
        let (second, end) = (dump(&path), std::fs::metadata(&wal).unwrap().len());
        assert!(end > start + 4096 && first != second);

        let log = std::fs::read(&wal).unwrap();
        let middle = (1..10).map(|tenth| start + (end - start) * tenth / 10 + tenth);
        for cut in [start, start + 1, start + 32, end - 1, end].into_iter().chain(middle) {
            let copy = folder.path(&format!("cut-{cut}"));
            std::fs::copy(&path, &copy).unwrap();
            std::fs::write(format!("{copy}-wal"), &log[..cut as usize]).unwrap();
            Store::open(&copy).unwrap().load().unwrap();
            assert_eq!(
                dump(&copy),
                if cut == end { second.clone() } else { first.clone() },
                "cut at {cut}"
            );
        }
    }

    #[test]
    fn the_history() {
        let folder = Folder::new();
        let path = folder.path("store");
        let mut store = Store::open(&path).unwrap();
        assert!(store.history_is_new);
        let time = 639_028_152_001_234_567;
        let minute = 600_000_000;
        let download = |name: &str, size, at: i64, completed: bool| Download {
            nzo_id: None,
            name: Some(name.into()),
            manual: !completed,
            client: completed.then(|| "Sonarr".into()),
            category: None,
            bot: None,
            network: None,
            size,
            started: Some(NetDate::utc(time + at * minute - size * 10_000_000)),
            finished: NetDate::utc(time + at * minute),
            completed,
            message: None,
            path: None,
        };
        let delta = Download {
            nzo_id: Some("XG_1".into()),
            manual: false,
            client: Some("Radarr".into()),
            category: Some("movies".into()),
            bot: Some("bot".into()),
            network: Some("irc.test".into()),
            started: None,
            message: Some("why".into()),
            path: Some("/dl/delta".into()),
            ..download("delta", 5, 0, false)
        };
        let always = NetDate(0);
        for added in [
            &download("bravo", 20, 1, true),
            &download("Alpha", 30, 2, true),
            &download("charlie", 10, 3, false),
            &delta,
        ] {
            store.add_download(added, always).unwrap();
        }
        assert!(dump(&path)[3].starts_with(
            "download [Integer(4), Text(\"XG_1\"), Text(\"delta\"), Integer(0), Text(\"Radarr\"), Text(\"movies\"), \
             Text(\"bot\"), Text(\"irc.test\"), Integer(5), Null, Integer(639028152001234567), Integer(0), Text(\"why\"), \
             Text(\"/dl/delta\")]"
        ));

        let names = |store: &Store, filter, key, descending, oldest, skip, take| {
            let filter = DOWNLOAD_FILTERS.iter().find(|(name, _)| *name == filter).unwrap().1;
            let order = DOWNLOAD_SORT_KEYS.iter().find(|(name, _)| *name == key).unwrap().1;
            let (found, total) = store.downloads(oldest, filter, order, descending, skip, take).unwrap();
            let names: Vec<_> = found.iter().map(|(_, d)| d.name.as_deref().unwrap()).collect();
            format!("{}/{total}", names.join(","))
        };
        for (filter, key, descending, expected) in [
            ("all", "completed", true, "charlie,Alpha,bravo,delta/4"),
            ("all", "name", false, "Alpha,bravo,charlie,delta/4"),
            ("all", "size", true, "Alpha,bravo,charlie,delta/4"),
            ("all", "client", false, "delta,Alpha,bravo,charlie/4"),
            ("all", "bot", true, "delta,charlie,Alpha,bravo/4"),
            ("all", "network", true, "delta,charlie,Alpha,bravo/4"),
            ("all", "duration", true, "Alpha,bravo,charlie,delta/4"),
            ("completed", "completed", true, "Alpha,bravo/2"),
            ("failed", "completed", true, "charlie,delta/2"),
            ("manual", "completed", true, "charlie/1"),
        ] {
            assert_eq!(names(&store, filter, key, descending, always, 0, 10), expected, "{key}");
        }
        assert_eq!(names(&store, "all", "name", false, always, 1, 2), "bravo,charlie/4");
        assert_eq!(
            store.downloads(always, "", &["size"], false, 0, 1).unwrap().0,
            [(4, delta)]
        );

        // past the maximum age: not listed, and gone with the next one
        let oldest = NetDate::utc(time + 2 * minute);
        assert_eq!(
            names(&store, "all", "completed", true, oldest, 0, 10),
            "charlie,Alpha/2"
        );
        store.add_download(&download("echo", 1, 4, true), oldest).unwrap();
        assert_eq!(store.clear_downloads().unwrap(), 3);
        assert_eq!(names(&store, "all", "completed", true, always, 0, 10), "/0");
    }

    #[test]
    fn the_samples() {
        let folder = Folder::new();
        let path = folder.path("store");
        let mut store = Store::open(&path).unwrap();
        assert_eq!(store.first_snapshot_time().unwrap(), None);
        let network = |number, name: &str, connected| Network {
            server: Uuid::try_parse(&guid(number)).unwrap(),
            name: Some(name.into()),
            connected,
        };
        let sample = |time, networks| Snapshot {
            time,
            bytes_received: i64::MAX,
            bots_online: 2,
            packets: 3,
            networks,
        };
        let samples = [
            sample(300, vec![network(1, "new", true), network(2, "two", false)]),
            sample(600, vec![]),
            sample(900, vec![network(2, "two", true), network(1, "new", false)]),
        ];
        let mut old = samples[0].clone();
        old.networks[0].name = Some("old".into());
        store.add_snapshot(&old).unwrap();
        store.add_snapshot(&samples[1]).unwrap();
        store.add_snapshot(&samples[2]).unwrap();
        assert_eq!(store.first_snapshot_time().unwrap(), Some(300));
        assert_eq!(store.snapshots(300, 600).unwrap(), samples[..2]);
        // the networks in the order of their first sample
        let mut last = samples[2].clone();
        last.networks.reverse();
        assert_eq!(store.snapshots(601, 900).unwrap(), [last]);
        assert_eq!(
            dump(&path)[3],
            format!("snapshot_server [Integer(1), Text(\"{}\"), Text(\"new\")]", guid(1))
        );
        // the first one is too old now, and goes with its networks
        store.add_snapshot(&sample(301 + MAX_SAMPLE_AGE, vec![])).unwrap();
        assert_eq!(store.first_snapshot_time().unwrap(), Some(600));
        let networks = dump(&path)
            .iter()
            .filter(|line| line.starts_with("snapshot_network "))
            .count();
        assert_eq!(networks, 2);
    }
}
