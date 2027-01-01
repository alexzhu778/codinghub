//! Boundary unit tests for `sqlite_snapshot` (>= 8 tests).

use std::cell::RefCell;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

#[cfg(unix)]
use std::os::unix::fs::symlink;

use ovis_kimi_grok_stores::error::StoreError;
use ovis_kimi_grok_stores::sqlite_snapshot::{
    CopyMode, HashMapSnapshotCache, SNAPSHOT_SETTLED_MS, SnapshotConfig, SqliteOpenOptions,
    SqliteOpener, path_to_file_url, read_sqlite_snapshot, read_sqlite_snapshot_with_config,
};
use tempfile::TempDir;

fn make_sqlite_header(wal_mode: bool) -> Vec<u8> {
    let mut buf = b"SQLite format 3\0".to_vec();
    buf.extend_from_slice(&[0x10, 0x00]); // page size 4096
    if wal_mode {
        buf.extend_from_slice(&[2, 2]); // WAL read/write version
    } else {
        buf.extend_from_slice(&[1, 1]); // legacy journal mode
    }
    buf.extend_from_slice(&[0u8; 44]); // pad to 64 bytes
    buf
}

#[derive(Default)]
struct RecordingOpener {
    opens: RefCell<Vec<SqliteOpenOptions>>,
    pragmas: RefCell<Vec<String>>,
    fail_open: bool,
}

struct MockConn {
    bytes: Vec<u8>,
    wal_bytes: Option<Vec<u8>>,
    path: PathBuf,
}

impl SqliteOpener for RecordingOpener {
    type Connection = MockConn;

    fn open(&self, options: &SqliteOpenOptions) -> Result<Self::Connection, StoreError> {
        self.opens.borrow_mut().push(options.clone());
        if self.fail_open {
            return Err(StoreError::DatabaseRead("forced open failure".to_owned()));
        }
        let bytes = fs::read(&options.path).map_err(|e| StoreError::io(&options.path, e))?;
        let wal_path = PathBuf::from(format!("{}-wal", options.path.display()));
        let wal_bytes = fs::read(&wal_path).ok();
        Ok(MockConn {
            bytes,
            wal_bytes,
            path: options.path.clone(),
        })
    }

    fn exec_pragma(&self, _conn: &mut Self::Connection, pragma: &str) -> Result<(), StoreError> {
        self.pragmas.borrow_mut().push(pragma.to_owned());
        Ok(())
    }
}

#[test]
fn sqlite_01_non_wal_opens_immutable_in_place() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = root.join("state.db");
    let data = make_sqlite_header(false);
    fs::write(&db, &data).unwrap();

    let opener = RecordingOpener::default();
    let res = read_sqlite_snapshot::<_, _, HashMapSnapshotCache<Vec<u8>>, _>(
        &db,
        &opener,
        |conn| Ok(conn.bytes.clone()),
        None,
        1024 * 1024,
        None,
        CopyMode::Wal,
    )
    .unwrap();
    assert_eq!(res, data);

    let opens = opener.opens.borrow();
    assert_eq!(opens.len(), 1);
    assert!(opens[0].immutable);
    assert!(opens[0].target.ends_with("?immutable=1"));
    assert_eq!(
        opener.pragmas.borrow().as_slice(),
        &["PRAGMA busy_timeout = 100"]
    );
}

#[test]
fn sqlite_02_wal_paired_copies_db_and_wal_and_cleans_up_temp_dir() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let snap_parent = root.join("snaps");
    fs::create_dir(&snap_parent).unwrap();
    let db = root.join("live.db");
    let wal_path = root.join("live.db-wal");
    let shm_path = root.join("live.db-shm");

    let db_bytes = make_sqlite_header(true);
    let wal_bytes = b"WAL-FRAME-PAYLOAD".to_vec();
    fs::write(&db, &db_bytes).unwrap();
    fs::write(&wal_path, &wal_bytes).unwrap();
    fs::write(&shm_path, b"SHM-INDEX").unwrap();

    let opener = RecordingOpener::default();
    let cfg = SnapshotConfig {
        copy_mode: CopyMode::Wal,
        temp_root: Some(snap_parent.clone()),
        now_ms: None,
    };
    let mut captured_snap_dir: Option<PathBuf> = None;
    let res = read_sqlite_snapshot_with_config::<
        _,
        _,
        HashMapSnapshotCache<(Vec<u8>, Option<Vec<u8>>)>,
        _,
    >(
        &db,
        &opener,
        |conn| {
            captured_snap_dir = conn.path.parent().map(Path::to_path_buf);
            assert!(conn.path.starts_with(&snap_parent));
            assert!(conn.path.ends_with("snapshot.db"));
            // -shm must NOT be copied into snapshot dir
            assert!(!PathBuf::from(format!("{}-shm", conn.path.display())).exists());
            Ok((conn.bytes.clone(), conn.wal_bytes.clone()))
        },
        None,
        1024 * 1024,
        None,
        &cfg,
    )
    .unwrap();

    assert_eq!(res.0, db_bytes);
    assert_eq!(res.1, Some(wal_bytes));
    assert!(!opener.opens.borrow()[0].immutable);
    assert!(opener.opens.borrow()[0].nofollow);
    // Temp snapshot directory MUST be cleaned up after read completes.
    let snap_dir = captured_snap_dir.unwrap();
    assert!(!snap_dir.exists());
    assert_eq!(fs::read_dir(&snap_parent).unwrap().count(), 0);
}

#[test]
fn sqlite_03_copy_mode_always_copies_non_wal_database() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let snap_parent = root.join("snaps");
    fs::create_dir(&snap_parent).unwrap();
    let db = root.join("plain.db");
    fs::write(&db, make_sqlite_header(false)).unwrap();

    let opener = RecordingOpener::default();
    let cfg = SnapshotConfig {
        copy_mode: CopyMode::Always,
        temp_root: Some(snap_parent.clone()),
        now_ms: None,
    };
    let res = read_sqlite_snapshot_with_config::<_, _, HashMapSnapshotCache<usize>, _>(
        &db,
        &opener,
        |conn| {
            assert!(conn.path.starts_with(&snap_parent));
            Ok(conn.bytes.len())
        },
        None,
        1024 * 1024,
        None,
        &cfg,
    )
    .unwrap();
    assert_eq!(res, 64);
    assert!(!opener.opens.borrow()[0].immutable);
    assert_eq!(fs::read_dir(&snap_parent).unwrap().count(), 0);
}

#[test]
fn sqlite_04_rejects_symlink_and_empty_path() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let opener = RecordingOpener::default();

    let empty_err = read_sqlite_snapshot::<_, _, HashMapSnapshotCache<usize>, _>(
        Path::new(""),
        &opener,
        |_| Ok(0),
        None,
        1024,
        None,
        CopyMode::Wal,
    );
    assert!(matches!(empty_err, Err(StoreError::InvalidArgument(_))));

    #[cfg(unix)]
    {
        let real = root.join("real.db");
        let link = root.join("link.db");
        fs::write(&real, make_sqlite_header(false)).unwrap();
        symlink(&real, &link).unwrap();
        let err = read_sqlite_snapshot::<_, _, HashMapSnapshotCache<usize>, _>(
            &link,
            &opener,
            |_| Ok(0),
            None,
            1024,
            None,
            CopyMode::Wal,
        );
        assert!(matches!(err, Err(StoreError::SnapshotUnavailable(_))));
    }
}

#[test]
fn sqlite_05_rejects_snapshot_exceeding_max_bytes() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = root.join("big.db");
    fs::write(&db, make_sqlite_header(true)).unwrap();
    fs::write(root.join("big.db-wal"), vec![0u8; 200]).unwrap();
    fs::write(root.join("big.db-shm"), vec![0u8; 32]).unwrap();

    let opener = RecordingOpener::default();
    let err = read_sqlite_snapshot::<_, _, HashMapSnapshotCache<usize>, _>(
        &db,
        &opener,
        |_| Ok(1),
        None,
        100, // 64 + 200 > 100
        None,
        CopyMode::Wal,
    );
    assert!(matches!(err, Err(StoreError::SnapshotUnavailable(_))));
    assert!(opener.opens.borrow().is_empty());
}

#[test]
fn sqlite_06_detects_concurrent_mutation_during_read() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = root.join("mutating.db");
    fs::write(&db, make_sqlite_header(false)).unwrap();

    let opener = RecordingOpener::default();
    let db_clone = db.clone();
    let err = read_sqlite_snapshot::<_, _, HashMapSnapshotCache<usize>, _>(
        &db,
        &opener,
        move |_| {
            // Mutate source file size during read -> must fail closed!
            fs::write(&db_clone, vec![0u8; 128]).unwrap();
            Ok(42)
        },
        None,
        1024 * 1024,
        None,
        CopyMode::Wal,
    );
    assert!(matches!(err, Err(StoreError::SnapshotUnavailable(_))));
}

#[test]
fn sqlite_07_detects_journal_or_wal_appearing_during_read() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = root.join("journaled.db");
    fs::write(&db, make_sqlite_header(false)).unwrap();

    let opener = RecordingOpener::default();
    let journal = root.join("journaled.db-journal");
    let err = read_sqlite_snapshot::<_, _, HashMapSnapshotCache<usize>, _>(
        &db,
        &opener,
        move |_| {
            fs::write(&journal, b"rollback-journal").unwrap();
            Ok(1)
        },
        None,
        1024 * 1024,
        None,
        CopyMode::Wal,
    );
    assert!(matches!(err, Err(StoreError::SnapshotUnavailable(_))));
}

#[test]
fn sqlite_08_settled_cache_reuses_value_and_skips_unsettled_racy_files() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = root.join("cached.db");
    fs::write(&db, make_sqlite_header(false)).unwrap();

    let mut cache = HashMapSnapshotCache::<String>::new();
    let opener = RecordingOpener::default();
    let now_epoch_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;

    // 1. Racy (within SNAPSHOT_SETTLED_MS) -> must NOT cache.
    let cfg_racy = SnapshotConfig {
        copy_mode: CopyMode::Always,
        temp_root: None,
        now_ms: Some(now_epoch_ms),
    };
    let v1 = read_sqlite_snapshot_with_config(
        &db,
        &opener,
        |_| Ok("first".to_owned()),
        Some(&mut cache),
        1024 * 1024,
        None,
        &cfg_racy,
    )
    .unwrap();
    assert_eq!(v1, "first");
    assert!(cache.is_empty());

    // 2. Settled (now_ms >= mtime + SNAPSHOT_SETTLED_MS + 5000) -> caches and reuses on second call.
    let cfg_settled = SnapshotConfig {
        copy_mode: CopyMode::Always,
        temp_root: None,
        now_ms: Some(now_epoch_ms + SNAPSHOT_SETTLED_MS + 5_000),
    };
    let v2 = read_sqlite_snapshot_with_config(
        &db,
        &opener,
        |_| Ok("settled_val".to_owned()),
        Some(&mut cache),
        1024 * 1024,
        None,
        &cfg_settled,
    )
    .unwrap();
    assert_eq!(v2, "settled_val");
    assert_eq!(cache.len(), 1);
    let opens_before = opener.opens.borrow().len();

    let v3 = read_sqlite_snapshot_with_config(
        &db,
        &opener,
        |_| Ok("should_not_run".to_owned()),
        Some(&mut cache),
        1024 * 1024,
        None,
        &cfg_settled,
    )
    .unwrap();
    assert_eq!(v3, "settled_val");
    assert_eq!(opener.opens.borrow().len(), opens_before);
}

#[test]
fn sqlite_09_opener_failure_still_cleans_up_snapshot_dir() {
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let snap_parent = root.join("snaps");
    fs::create_dir(&snap_parent).unwrap();
    let db = root.join("fail.db");
    fs::write(&db, make_sqlite_header(false)).unwrap();

    let opener = RecordingOpener {
        fail_open: true,
        ..Default::default()
    };
    let cfg = SnapshotConfig {
        copy_mode: CopyMode::Always,
        temp_root: Some(snap_parent.clone()),
        now_ms: None,
    };
    let err = read_sqlite_snapshot_with_config::<_, _, HashMapSnapshotCache<usize>, _>(
        &db,
        &opener,
        |_| Ok(0),
        None,
        1024 * 1024,
        None,
        &cfg,
    );
    assert!(matches!(err, Err(StoreError::SnapshotUnavailable(_))));
    assert_eq!(fs::read_dir(&snap_parent).unwrap().count(), 0);
}

#[test]
fn sqlite_10_path_to_file_url_encodes_special_characters() {
    let url = path_to_file_url(Path::new("/tmp/a b#c?d%20e.db"));
    assert_eq!(url, "file:///tmp/a%20b%23c%3Fd%2520e.db");
    // Ensure before_open hook is called before open
    let tmp = TempDir::new().unwrap();
    let root = fs::canonicalize(tmp.path()).unwrap();
    let db = root.join("hook.db");
    fs::write(&db, make_sqlite_header(false)).unwrap();
    let opener = RecordingOpener::default();
    let mut called = false;
    let mut hook = || {
        called = true;
    };
    let _ = read_sqlite_snapshot::<_, _, HashMapSnapshotCache<usize>, _>(
        &db,
        &opener,
        |_| Ok(1),
        None,
        1024,
        Some(&mut hook),
        CopyMode::Wal,
    )
    .unwrap();
    assert!(called);
    let _ = Duration::from_millis(1);
}
