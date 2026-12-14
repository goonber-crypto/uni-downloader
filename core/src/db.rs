//! SQLite store for the queue, HTTP segment offsets and settings.

use std::{
    path::Path,
    sync::{Arc, Mutex, MutexGuard},
};

use anyhow::{Context, Result};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Serialize, de::DeserializeOwned};
use uuid::Uuid;

use crate::{
    detect_source,
    task::{State, Task},
};

const SCHEMA: &str = "
PRAGMA journal_mode = WAL;
PRAGMA synchronous = NORMAL;
CREATE TABLE IF NOT EXISTS tasks (
    id TEXT PRIMARY KEY,
    seq INTEGER NOT NULL,
    input TEXT NOT NULL,
    dest TEXT NOT NULL,
    name TEXT NOT NULL,
    state TEXT NOT NULL,
    total INTEGER,
    done INTEGER NOT NULL DEFAULT 0,
    meta TEXT NOT NULL DEFAULT '{}'
);
CREATE TABLE IF NOT EXISTS segments (
    task_id TEXT NOT NULL,
    start INTEGER NOT NULL,
    pos INTEGER NOT NULL,
    stop INTEGER NOT NULL
);
CREATE INDEX IF NOT EXISTS segments_task ON segments(task_id);
CREATE TABLE IF NOT EXISTS settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);
";

/// One HTTP segment: bytes `start..stop`, written up to `pos`.
pub type SegmentRow = [u64; 3];

#[derive(Clone)]
pub struct Db(Arc<Mutex<Connection>>);

// SQLite stores i64; sizes never reach 2^63, and u64::MAX ("unknown end") round-trips as -1.
fn i(v: u64) -> i64 {
    v as i64
}

impl Db {
    pub fn open(path: &Path) -> Result<Self> {
        Self::init(Connection::open(path).with_context(|| format!("opening {path:?}"))?)
    }

    pub fn memory() -> Result<Self> {
        Self::init(Connection::open_in_memory()?)
    }

    fn init(conn: Connection) -> Result<Self> {
        conn.execute_batch(SCHEMA)?;
        Ok(Db(Arc::new(Mutex::new(conn))))
    }

    fn conn(&self) -> MutexGuard<'_, Connection> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn insert_task(&self, t: &Task, input: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO tasks (id, seq, input, dest, name, state, total, done)
             VALUES (?1, (SELECT COALESCE(MAX(seq), 0) + 1 FROM tasks), ?2, ?3, ?4, ?5, ?6, ?7)",
            params![
                t.id.to_string(),
                input,
                t.dest.to_string_lossy(),
                t.name,
                serde_json::to_string(&t.state)?,
                t.total.map(i),
                i(t.done)
            ],
        )?;
        Ok(())
    }

    /// Saves the fields that change while a task runs.
    pub fn save_progress(&self, t: &Task) -> Result<()> {
        self.conn().execute(
            "UPDATE tasks SET name = ?2, state = ?3, total = ?4, done = ?5 WHERE id = ?1",
            params![
                t.id.to_string(),
                t.name,
                serde_json::to_string(&t.state)?,
                t.total.map(i),
                i(t.done)
            ],
        )?;
        Ok(())
    }

    pub fn set_name_total(&self, id: Uuid, name: &str, total: Option<u64>) -> Result<()> {
        self.conn().execute(
            "UPDATE tasks SET name = ?2, total = ?3 WHERE id = ?1",
            params![id.to_string(), name, total.map(i)],
        )?;
        Ok(())
    }

    /// Tasks in the order they were added, with the text the user pasted.
    pub fn load_tasks(&self) -> Result<Vec<(Task, String)>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT id, input, dest, name, state, total, done FROM tasks ORDER BY seq")?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
                r.get::<_, String>(3)?,
                r.get::<_, String>(4)?,
                r.get::<_, Option<i64>>(5)?,
                r.get::<_, i64>(6)?,
            ))
        })?;
        let mut out = Vec::new();
        for row in rows {
            let (id, input, dest, name, state, total, done) = row?;
            let (Ok(id), Ok(source)) = (Uuid::parse_str(&id), detect_source(&input)) else {
                tracing::warn!(%id, "skipping unreadable task row");
                continue;
            };
            let state = serde_json::from_str(&state).unwrap_or(State::Paused);
            let task = Task {
                id,
                source,
                dest: dest.into(),
                name,
                state,
                total: total.map(|v| v as u64),
                done: done as u64,
                speed_bps: 0,
                slow: None,
            };
            out.push((task, input));
        }
        Ok(out)
    }

    pub fn delete_task(&self, id: Uuid) -> Result<()> {
        let conn = self.conn();
        conn.execute("DELETE FROM tasks WHERE id = ?1", [id.to_string()])?;
        conn.execute("DELETE FROM segments WHERE task_id = ?1", [id.to_string()])?;
        Ok(())
    }

    /// Engine-specific data for a task (for example HTTP validators). Default if unset.
    pub fn meta<T: DeserializeOwned + Default>(&self, id: Uuid) -> Result<T> {
        let json: Option<String> = self
            .conn()
            .query_row(
                "SELECT meta FROM tasks WHERE id = ?1",
                [id.to_string()],
                |r| r.get(0),
            )
            .optional()?;
        Ok(json
            .and_then(|j| serde_json::from_str(&j).ok())
            .unwrap_or_default())
    }

    pub fn set_meta<T: Serialize>(&self, id: Uuid, meta: &T) -> Result<()> {
        self.conn().execute(
            "UPDATE tasks SET meta = ?2 WHERE id = ?1",
            params![id.to_string(), serde_json::to_string(meta)?],
        )?;
        Ok(())
    }

    pub fn segments(&self, id: Uuid) -> Result<Vec<SegmentRow>> {
        let conn = self.conn();
        let mut stmt = conn
            .prepare("SELECT start, pos, stop FROM segments WHERE task_id = ?1 ORDER BY start")?;
        let rows = stmt.query_map([id.to_string()], |r| {
            Ok([
                r.get::<_, i64>(0)? as u64,
                r.get::<_, i64>(1)? as u64,
                r.get::<_, i64>(2)? as u64,
            ])
        })?;
        Ok(rows.collect::<rusqlite::Result<_>>()?)
    }

    pub fn set_segments(&self, id: Uuid, segs: &[SegmentRow]) -> Result<()> {
        let mut conn = self.conn();
        let tx = conn.transaction()?;
        tx.execute("DELETE FROM segments WHERE task_id = ?1", [id.to_string()])?;
        for [start, pos, stop] in segs {
            tx.execute(
                "INSERT INTO segments (task_id, start, pos, stop) VALUES (?1, ?2, ?3, ?4)",
                params![id.to_string(), i(*start), i(*pos), i(*stop)],
            )?;
        }
        tx.commit()?;
        Ok(())
    }

    pub fn setting(&self, key: &str) -> Result<Option<String>> {
        Ok(self
            .conn()
            .query_row("SELECT value FROM settings WHERE key = ?1", [key], |r| {
                r.get(0)
            })
            .optional()?)
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        self.conn().execute(
            "INSERT INTO settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}
