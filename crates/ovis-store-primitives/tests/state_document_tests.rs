use std::fs;
use std::io::{self, ErrorKind};
use std::path::Path;
use std::sync::Mutex;

#[cfg(unix)]
use std::os::unix::fs::{PermissionsExt, symlink};

use ovis_store_primitives::{
    DefaultStateDocumentOps, PrivateStateWrite, StateDocument, StateDocumentOps,
    read_state_document, set_aside_damaged, set_aside_damaged_now, set_aside_damaged_with_ops,
    write_state_document, write_state_document_with_ops,
};
use tempfile::tempdir;

fn sorted_entries(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

// Original: setAsideDamaged > "moves a file of NULs aside, bytes untouched, under a name a Windows file may have"
#[test]
fn set_aside_damaged_moves_nuls_aside_untouched_windows_safe_name() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("machines.json");
    let zeros = vec![0u8; 353];
    fs::write(&path, &zeros).unwrap();
    assert_eq!(
        read_state_document(&path).unwrap(),
        StateDocument::Malformed
    );

    let aside = set_aside_damaged(&path, "2026-10-26T07:06:23.123Z").unwrap();
    assert_eq!(
        aside.file_name().unwrap().to_str().unwrap(),
        "machines.json.corrupt-2026-10-26T07-06-23-123Z"
    );
    assert_eq!(fs::read(&aside).unwrap(), zeros);
    assert_eq!(read_state_document(&path).unwrap(), StateDocument::Missing);
}

// Original: setAsideDamaged > "keeps every damaged copy: a later one never replaces an earlier one"
#[test]
fn set_aside_damaged_keeps_every_damaged_copy() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("machines.json");
    fs::write(&path, "first").unwrap();
    set_aside_damaged(&path, "2026-10-24T01:00:00.000Z").unwrap();
    fs::write(&path, "second").unwrap();
    set_aside_damaged(&path, "2026-10-26T01:00:00.000Z").unwrap();

    let kept = sorted_entries(dir.path());
    assert_eq!(kept.len(), 2);
    let contents: Vec<String> = kept
        .iter()
        .map(|name| fs::read_to_string(dir.path().join(name)).unwrap())
        .collect();
    assert_eq!(contents, vec!["first", "second"]);
}

// Original: setAsideDamaged > "never replaces an earlier copy set aside at the same moment"
#[test]
fn set_aside_damaged_never_replaces_same_moment_copy() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("machines.json");
    let now = "2026-10-26T07:06:23.123Z";
    fs::write(&path, "first").unwrap();
    let first = set_aside_damaged(&path, now).unwrap();
    fs::write(&path, "second").unwrap();
    let second = set_aside_damaged(&path, now).unwrap();

    assert_ne!(second, first);
    assert_eq!(fs::read_to_string(&first).unwrap(), "first");
    assert_eq!(fs::read_to_string(&second).unwrap(), "second");
    assert_eq!(read_state_document(&path).unwrap(), StateDocument::Missing);
}

struct FlushBeforeUnlinkOps {
    steps: Mutex<Vec<String>>,
}

impl StateDocumentOps for FlushBeforeUnlinkOps {
    fn hard_link(&self, _src: &Path, _dst: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(1)) // EPERM
    }

    fn flush_existing(&self, path: &Path) -> io::Result<()> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.steps.lock().unwrap().push(format!("fsync {name}"));
        Ok(())
    }

    fn unlink(&self, path: &Path) -> io::Result<()> {
        let name = path.file_name().unwrap().to_string_lossy().into_owned();
        self.steps.lock().unwrap().push(format!("unlink {name}"));
        DefaultStateDocumentOps.unlink(path)
    }
}

// Original: setAsideDamaged > "flushes a copy to disk before the damaged original goes"
#[test]
fn set_aside_damaged_flushes_copy_before_original_goes() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("machines.json");
    fs::write(&path, "damaged").unwrap();
    let ops = FlushBeforeUnlinkOps {
        steps: Mutex::new(Vec::new()),
    };

    let aside = set_aside_damaged_with_ops(&path, "2026-10-26T07:06:23.123Z", &ops).unwrap();
    assert_eq!(fs::read_to_string(&aside).unwrap(), "damaged");

    let steps = ops.steps.lock().unwrap();
    let synced = format!("fsync {}", aside.file_name().unwrap().to_string_lossy());
    let synced_idx = steps.iter().position(|s| s == &synced).unwrap();
    let unlink_idx = steps
        .iter()
        .position(|s| s == "unlink machines.json")
        .unwrap();
    assert!(synced_idx < unlink_idx);
}

struct FailFlushOps;
impl StateDocumentOps for FailFlushOps {
    fn flush_existing(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(5)) // EIO
    }
}

// Original: setAsideDamaged > "removes a copy that cannot be flushed, leaving the original where it was"
#[test]
fn set_aside_damaged_removes_copy_that_cannot_be_flushed() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("machines.json");
    fs::write(&path, "damaged").unwrap();

    let err =
        set_aside_damaged_with_ops(&path, "2026-10-26T07:06:23.123Z", &FailFlushOps).unwrap_err();
    assert!(err.to_string().ends_with("(EIO)"), "got: {err}");
    assert_eq!(sorted_entries(dir.path()), vec!["machines.json"]);
    assert_eq!(fs::read_to_string(&path).unwrap(), "damaged");
}

struct FailChmodAsideOps;
impl StateDocumentOps for FailChmodAsideOps {
    fn hard_link(&self, _src: &Path, _dst: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(1)) // EPERM
    }

    fn chmod_private(&self, path: &Path) -> io::Result<()> {
        if path.to_string_lossy().contains(".corrupt-") {
            return Err(io::Error::from_raw_os_error(13)); // EACCES
        }
        Ok(())
    }
}

// Original: setAsideDamaged > "removes a copy that cannot be made private, leaving the original where it was"
#[test]
fn set_aside_damaged_removes_copy_that_cannot_be_made_private() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("machines.json");
    fs::write(&path, "damaged").unwrap();

    let err = set_aside_damaged_with_ops(&path, "2026-10-26T07:06:23.123Z", &FailChmodAsideOps)
        .unwrap_err();
    assert!(err.to_string().ends_with("(EACCES)"), "got: {err}");
    assert_eq!(sorted_entries(dir.path()), vec!["machines.json"]);
    assert_eq!(fs::read_to_string(&path).unwrap(), "damaged");
}

struct FailUnlinkAndRemoveOps;
impl StateDocumentOps for FailUnlinkAndRemoveOps {
    fn unlink(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(16)) // EBUSY
    }

    fn remove_force(&self, _path: &Path) -> io::Result<()> {
        Err(io::Error::from_raw_os_error(13)) // EACCES
    }
}

// Original: setAsideDamaged > "reports why the original could not be removed, even when the spare copy cannot be either"
#[test]
fn set_aside_damaged_reports_unlink_error_even_when_cleanup_fails() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("machines.json");
    fs::write(&path, "damaged").unwrap();

    let err =
        set_aside_damaged_with_ops(&path, "2026-10-26T07:06:23.123Z", &FailUnlinkAndRemoveOps)
            .unwrap_err();
    assert!(err.to_string().ends_with("(EBUSY)"), "got: {err}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "damaged");
}

// Original: setAsideDamaged > "throws, naming the file and why, when it cannot be moved"
#[test]
fn set_aside_damaged_throws_naming_file_and_reason_when_missing() {
    let dir = tempdir().unwrap();
    let err = set_aside_damaged_now(&dir.path().join("machines.json")).unwrap_err();
    let msg = err.to_string();
    assert!(
        msg.starts_with(
            "machines.json is not JSON and cannot be set aside as machines.json.corrupt-"
        ) && msg.ends_with(" (ENOENT)"),
        "got: {msg}"
    );
    assert!(sorted_entries(dir.path()).is_empty());
}

// Original: writeStateDocument > "writes through a fresh private file, never through a link left at a guessable name (#3437)"
#[test]
fn write_state_document_writes_through_fresh_private_file_never_symlink() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("preferences.json");
    let elsewhere = dir.path().join("elsewhere");
    fs::write(&elsewhere, "").unwrap();
    #[cfg(unix)]
    {
        fs::set_permissions(&elsewhere, fs::Permissions::from_mode(0o644)).unwrap();
        let guessable = dir
            .path()
            .join(format!("preferences.json.{}.tmp", std::process::id()));
        symlink(&elsewhere, &guessable).unwrap();
    }

    write_state_document(&path, r#"{"revision":1}"#, false).unwrap();
    assert_eq!(fs::read_to_string(&elsewhere).unwrap(), "");
    assert_eq!(fs::read_to_string(&path).unwrap(), r#"{"revision":1}"#);
    assert!(
        !fs::symlink_metadata(&path)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    #[cfg(unix)]
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
}

struct OrderTrackingOps {
    order: Mutex<Vec<String>>,
}

impl StateDocumentOps for OrderTrackingOps {
    fn write_exclusive_temp(&self, temp_path: &Path, text: &str) -> io::Result<()> {
        DefaultStateDocumentOps.write_exclusive_temp(temp_path, text)?;
        self.order.lock().unwrap().push("fsync file".to_string());
        Ok(())
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        self.order.lock().unwrap().push("rename".to_string());
        DefaultStateDocumentOps.rename(from, to)
    }

    fn sync_dir(&self, dir: &Path) -> PrivateStateWrite {
        let res = DefaultStateDocumentOps.sync_dir(dir);
        if !cfg!(target_os = "windows") {
            self.order
                .lock()
                .unwrap()
                .push("fsync directory".to_string());
        }
        res
    }
}

// Original: writeStateDocument > "flushes the temporary file before the rename and the directory after it (#3437)"
#[test]
fn write_state_document_flushes_temp_before_rename_and_directory_after() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("usage-removed.json");
    let ops = OrderTrackingOps {
        order: Mutex::new(Vec::new()),
    };

    write_state_document_with_ops(&path, "[]", false, &ops).unwrap();
    let expected = if cfg!(target_os = "windows") {
        vec!["fsync file", "rename"]
    } else {
        vec!["fsync file", "rename", "fsync directory"]
    };
    assert_eq!(*ops.order.lock().unwrap(), expected);
    assert_eq!(fs::read_to_string(&path).unwrap(), "[]");
}

enum FailPhase {
    Write,
    Flush,
    Rename,
    Close,
}

struct FailWriteOps {
    phase: FailPhase,
    errno: i32,
}

impl StateDocumentOps for FailWriteOps {
    fn write_exclusive_temp(&self, temp_path: &Path, text: &str) -> io::Result<()> {
        match self.phase {
            FailPhase::Write | FailPhase::Flush | FailPhase::Close => {
                // Create temp file first, then fail and verify cleanup leaves no temp file behind
                fs::write(temp_path, text)?;
                let _ = self.remove_force(temp_path);
                Err(io::Error::from_raw_os_error(self.errno))
            }
            FailPhase::Rename => DefaultStateDocumentOps.write_exclusive_temp(temp_path, text),
        }
    }

    fn rename(&self, from: &Path, to: &Path) -> io::Result<()> {
        if matches!(self.phase, FailPhase::Rename) {
            return Err(io::Error::from_raw_os_error(self.errno));
        }
        DefaultStateDocumentOps.rename(from, to)
    }
}

// Original: writeStateDocument > it.each(["the write", "the flush", "the rename", "the close"]) "leaves no temporary file when %s fails (#3437)"
#[test]
fn write_state_document_leaves_no_temp_when_write_fails() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("seen.json");
    let ops = FailWriteOps {
        phase: FailPhase::Write,
        errno: 28, // ENOSPC
    };
    let err = write_state_document_with_ops(&path, "[]", false, &ops).unwrap_err();
    assert!(matches!(
        err,
        ovis_store_primitives::StorePrimitivesError::Io(_)
    ));
    assert!(sorted_entries(dir.path()).is_empty());
}

#[test]
fn write_state_document_leaves_no_temp_when_flush_fails() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("seen.json");
    let ops = FailWriteOps {
        phase: FailPhase::Flush,
        errno: 5, // EIO
    };
    let err = write_state_document_with_ops(&path, "[]", false, &ops).unwrap_err();
    assert!(matches!(
        err,
        ovis_store_primitives::StorePrimitivesError::Io(_)
    ));
    assert!(sorted_entries(dir.path()).is_empty());
}

#[test]
fn write_state_document_leaves_no_temp_when_rename_fails() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("seen.json");
    let ops = FailWriteOps {
        phase: FailPhase::Rename,
        errno: 5, // EIO
    };
    let err = write_state_document_with_ops(&path, "[]", false, &ops).unwrap_err();
    assert!(matches!(
        err,
        ovis_store_primitives::StorePrimitivesError::Io(_)
    ));
    assert!(sorted_entries(dir.path()).is_empty());
}

#[test]
fn write_state_document_leaves_no_temp_when_close_fails() {
    let dir = tempdir().unwrap();
    let path = dir.path().join("seen.json");
    let ops = FailWriteOps {
        phase: FailPhase::Close,
        errno: 5, // EIO
    };
    let err = write_state_document_with_ops(&path, "[]", false, &ops).unwrap_err();
    assert!(matches!(
        err,
        ovis_store_primitives::StorePrimitivesError::Io(_)
    ));
    assert!(sorted_entries(dir.path()).is_empty());
}

#[test]
fn read_state_document_distinguishes_io_error_from_missing() {
    let dir = tempdir().unwrap();
    let sub = dir.path().join("a-directory");
    fs::create_dir(&sub).unwrap();
    let err = read_state_document(&sub).unwrap_err();
    match err {
        ovis_store_primitives::StorePrimitivesError::Io(io_err) => {
            assert_ne!(io_err.kind(), ErrorKind::NotFound);
        }
        other => panic!("expected Io error, got {other:?}"),
    }
}
