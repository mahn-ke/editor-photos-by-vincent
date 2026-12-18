//! The one SQLite database (DATA_DIR/sessions.sqlite) shared by sessions, background work,
//! suggestions and the learner — the same file and schemas as the JS server.

use rusqlite::Connection;
use std::path::Path;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

impl Db {
    pub fn open(file: &Path) -> rusqlite::Result<Db> {
        let conn = if file.as_os_str() == ":memory:" {
            Connection::open_in_memory()?
        } else {
            if let Some(dir) = file.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            Connection::open(file)?
        };
        // The JS server has no busy timeout; a few seconds lets backup tools and the parity
        // harness read or write the file while the server runs
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.query_row("PRAGMA journal_mode = WAL", [], |_| Ok(()))?;
        Ok(Db(Arc::new(Mutex::new(conn))))
    }

    pub fn lock(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// `Date.now()`
pub fn now_ms() -> i64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_millis() as i64)
}
