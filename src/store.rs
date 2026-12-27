use std::path::Path;

use chrono::{Duration, SecondsFormat, Utc};
use rusqlite::{params, Connection, OptionalExtension};

pub const MAX_EVENT_AGE_MINUTES: i64 = 60;

#[derive(Debug, Clone)]
pub struct Event {
    pub id: i64,
    pub timestamp: String,
    pub category: String,
    pub detail: String,
    pub file_path: Option<String>,
    pub prev_snapshot: Option<String>,
}

pub fn open_db() -> rusqlite::Result<Connection> {
    open_db_at(Path::new("blackbox.db"))
}

pub fn open_db_at(path: &Path) -> rusqlite::Result<Connection> {
    let conn = Connection::open(path)?;
    init(&conn)?;
    Ok(conn)
}

pub(crate) fn init(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         PRAGMA busy_timeout = 5000;
         CREATE TABLE IF NOT EXISTS events (
             id INTEGER PRIMARY KEY AUTOINCREMENT,
             timestamp TEXT NOT NULL,
             category TEXT NOT NULL,
             detail TEXT NOT NULL,
             file_path TEXT,
             prev_snapshot TEXT
         );
         CREATE INDEX IF NOT EXISTS idx_events_timestamp ON events(timestamp);
         CREATE INDEX IF NOT EXISTS idx_events_file_path ON events(file_path);
         CREATE TABLE IF NOT EXISTS snapshots (
             file_path TEXT PRIMARY KEY,
             content TEXT NOT NULL,
             updated_at TEXT NOT NULL
         );",
    )
}

fn cutoff_ts(minutes: i64) -> String {
    (Utc::now() - Duration::minutes(minutes)).to_rfc3339_opts(SecondsFormat::Secs, true)
}

pub fn insert_event(
    conn: &Connection,
    category: &str,
    detail: &str,
    file_path: Option<&str>,
    prev_snapshot: Option<&str>,
) -> rusqlite::Result<i64> {
    conn.execute(
        "INSERT INTO events (timestamp, category, detail, file_path, prev_snapshot)
         VALUES (?1, ?2, ?3, ?4, ?5)",
        params![
            Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true),
            category,
            detail,
            file_path,
            prev_snapshot
        ],
    )?;
    prune_old_events(conn)?;
    Ok(conn.last_insert_rowid())
}

// Ring buffer: keep only the last MAX_EVENT_AGE_MINUTES of events.
pub fn prune_old_events(conn: &Connection) -> rusqlite::Result<usize> {
    conn.execute(
        "DELETE FROM events WHERE timestamp < ?1",
        params![cutoff_ts(MAX_EVENT_AGE_MINUTES)],
    )
}

pub fn get_recent_events(conn: &Connection, minutes: u32) -> rusqlite::Result<Vec<Event>> {
    let mut stmt = conn.prepare(
        "SELECT id, timestamp, category, detail, file_path, prev_snapshot
         FROM events WHERE timestamp >= ?1 ORDER BY id ASC",
    )?;
    let rows = stmt.query_map(params![cutoff_ts(i64::from(minutes))], |row| {
        Ok(Event {
            id: row.get(0)?,
            timestamp: row.get(1)?,
            category: row.get(2)?,
            detail: row.get(3)?,
            file_path: row.get(4)?,
            prev_snapshot: row.get(5)?,
        })
    })?;
    rows.collect()
}

pub fn get_latest_file_snapshot(conn: &Connection, path: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT prev_snapshot FROM events
         WHERE file_path = ?1 AND prev_snapshot IS NOT NULL
         ORDER BY id DESC LIMIT 1",
        params![path],
        |row| row.get(0),
    )
    .optional()
}

// Latest known file content, kept in sync by the watcher (baseline at startup, new content after each event).
pub fn upsert_snapshot(conn: &Connection, file_path: &str, content: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT INTO snapshots (file_path, content, updated_at) VALUES (?1, ?2, ?3)
         ON CONFLICT(file_path) DO UPDATE SET content = excluded.content, updated_at = excluded.updated_at",
        params![
            file_path,
            content,
            Utc::now().to_rfc3339_opts(SecondsFormat::Secs, true)
        ],
    )?;
    Ok(())
}

pub fn get_stored_snapshot(conn: &Connection, file_path: &str) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT content FROM snapshots WHERE file_path = ?1",
        params![file_path],
        |row| row.get(0),
    )
    .optional()
}

pub fn delete_snapshot(conn: &Connection, file_path: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM snapshots WHERE file_path = ?1",
        params![file_path],
    )?;
    Ok(())
}

// Most recent recorded pre-change content that still differs from the current file content.
pub fn get_latest_file_snapshot_differing_from(
    conn: &Connection,
    file_path: &str,
    current: &str,
) -> rusqlite::Result<Option<String>> {
    conn.query_row(
        "SELECT prev_snapshot FROM events
         WHERE file_path = ?1 AND prev_snapshot IS NOT NULL AND prev_snapshot <> ?2
         ORDER BY id DESC LIMIT 1",
        params![file_path, current],
        |row| row.get(0),
    )
    .optional()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mem() -> Connection {
        let conn = Connection::open_in_memory().unwrap();
        init(&conn).unwrap();
        conn
    }

    #[test]
    fn stores_and_reads_events() {
        let conn = mem();
        insert_event(&conn, "file", "modified a.txt", Some("C:/a.txt"), Some("old")).unwrap();
        let events = get_recent_events(&conn, 60).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].detail, "modified a.txt");
        assert_eq!(
            get_latest_file_snapshot(&conn, "C:/a.txt").unwrap().as_deref(),
            Some("old")
        );
        assert_eq!(get_latest_file_snapshot(&conn, "C:/missing.txt").unwrap(), None);
    }

    #[test]
    fn prunes_events_older_than_60_minutes() {
        let conn = mem();
        conn.execute(
            "INSERT INTO events (timestamp, category, detail) VALUES (?1, 'old', 'stale')",
            params![cutoff_ts(MAX_EVENT_AGE_MINUTES + 1)],
        )
        .unwrap();
        insert_event(&conn, "file", "fresh", None, None).unwrap();
        let events = get_recent_events(&conn, 60).unwrap();
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].detail, "fresh");
    }

    #[test]
    fn snapshots_upsert_replace_and_delete() {
        let conn = mem();
        upsert_snapshot(&conn, "C:/a.txt", "v1").unwrap();
        assert_eq!(
            get_stored_snapshot(&conn, "C:/a.txt").unwrap().as_deref(),
            Some("v1")
        );
        upsert_snapshot(&conn, "C:/a.txt", "v2").unwrap();
        assert_eq!(
            get_stored_snapshot(&conn, "C:/a.txt").unwrap().as_deref(),
            Some("v2")
        );
        delete_snapshot(&conn, "C:/a.txt").unwrap();
        assert_eq!(get_stored_snapshot(&conn, "C:/a.txt").unwrap(), None);
    }

    #[test]
    fn latest_differing_snapshot_skips_snapshots_equal_to_current() {
        let conn = mem();
        insert_event(&conn, "file", "modified a", Some("C:/a"), Some("old")).unwrap();
        insert_event(&conn, "file", "modified a", Some("C:/a"), Some("new")).unwrap();
        assert_eq!(
            get_latest_file_snapshot_differing_from(&conn, "C:/a", "new")
                .unwrap()
                .as_deref(),
            Some("old")
        );
        assert_eq!(
            get_latest_file_snapshot_differing_from(&conn, "C:/a", "newest")
                .unwrap()
                .as_deref(),
            Some("new")
        );
        assert_eq!(
            get_latest_file_snapshot_differing_from(&conn, "C:/a", "old")
                .unwrap()
                .as_deref(),
            Some("new")
        );
    }
}
