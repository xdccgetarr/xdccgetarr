//! xg.lock, which keeps a second XG off the same data folder.

use std::time::Duration;

use rusqlite::{Connection, ErrorCode};

/// Held until it is dropped, or the process ends: an exclusive transaction on an empty SQLite file.
pub struct Lock {
    _connection: Connection,
}

impl Lock {
    /// Waits a moment for an XG that is just ending. The error is for the log.
    pub fn take(folder: &str) -> Result<Lock, String> {
        std::fs::create_dir_all(folder)
            .map_err(|error| format!("XG can not open its data in {folder} and stops: {error}"))?;
        let path = format!("{folder}xg.lock");
        let lock = || {
            let connection = Connection::open(&path)?;
            connection.busy_timeout(Duration::from_secs(3))?;
            // the journal in memory: no empty xg.lock-journal next to the lock
            connection.execute_batch("PRAGMA journal_mode = MEMORY; BEGIN EXCLUSIVE")?;
            Ok(Lock {
                _connection: connection,
            })
        };
        lock().map_err(|error: rusqlite::Error| match error.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => format!(
                "another XG is running on {folder} (it holds xg.lock): two of them would write over each other's changes. \
                 Stop the other one first"
            ),
            _ => format!(
                "XG can not lock {path} and stops: {}. The file holds no data: if no other XG runs on this folder, delete it",
                crate::store::describe(&error)
            ),
        })
    }
}
