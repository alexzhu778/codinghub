//! Read-only SQLite access shared by engine probes.
//!
//! [`open_sqlite_readonly`] opens an existing database without creating
//! or modifying it (no `immutable=1`, so WAL frames stay visible), with
//! a 1-second busy timeout. Any failure — missing file, unreadable
//! path, or a file SQLite cannot parse — yields `None`, mirroring the
//! JS `openSqliteRo` degradation to `null` on any sqlite error.

use std::path::Path;
use std::time::Duration;

/// Open `path` as a read-only SQLite connection, or return `None`.
///
/// The connection uses `SQLITE_OPEN_READ_ONLY | SQLITE_OPEN_NO_MUTEX`
/// and a 1-second busy timeout. A lightweight schema probe runs before
/// returning so that a corrupt (non-database) file also yields `None`
/// instead of a connection that only fails on first use.
pub fn open_sqlite_readonly(path: &Path) -> Option<rusqlite::Connection> {
    let conn = rusqlite::Connection::open_with_flags(
        path,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY
            | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .ok()?;
    conn.busy_timeout(Duration::from_secs(1)).ok()?;
    // Force SQLite to parse the database header / schema root page so a
    // corrupt file is rejected here (sqlite3_open itself is lazy).
    conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| {
        row.get::<_, i64>(0)
    })
    .ok()?;
    Some(conn)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("does-not-exist.db");
        assert!(open_sqlite_readonly(&path).is_none());
        // Read-only open must not create the file as a side effect.
        assert!(!path.exists());
    }

    #[test]
    fn corrupt_file_returns_none() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("corrupt.db");
        std::fs::write(&path, b"this is not a sqlite database at all".repeat(8)).unwrap();
        assert!(open_sqlite_readonly(&path).is_none());
    }

    #[test]
    fn normal_db_with_wal_is_readable_readonly() {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("ok.db");
        // Writer stays alive so its WAL frames are not checkpointed away
        // before the read-only connection looks.
        let writer = rusqlite::Connection::open(&path).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL;\
                 CREATE TABLE session_v2 (id TEXT PRIMARY KEY, model TEXT);\
                 INSERT INTO session_v2 VALUES ('sess-1', 'prov/model-1');",
            )
            .unwrap();

        let conn = open_sqlite_readonly(&path).expect("readonly open should succeed");
        let model: String = conn
            .query_row(
                "SELECT model FROM session_v2 WHERE id = ?1 LIMIT 1",
                ["sess-1"],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(model, "prov/model-1");

        drop(conn);
        drop(writer);
    }
}
