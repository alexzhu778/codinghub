use std::io::ErrorKind;
use std::path::Path;

use serde::de::DeserializeOwned;
use serde_json::Value;

/// Errors returned by [`read_json_or_none`] and [`read_json_value_or_none`].
#[derive(Debug, thiserror::Error)]
pub enum FsJsonError {
    /// Underlying filesystem error (other than `ErrorKind::NotFound`).
    #[error("failed to read JSON file: {0}")]
    Io(#[from] std::io::Error),
    /// JSON parsing or deserialization error.
    #[error("failed to parse JSON file: {0}")]
    Parse(#[from] serde_json::Error),
}

fn read_utf8_lossy(path: &Path) -> Result<String, std::io::Error> {
    let bytes = std::fs::read(path)?;
    Ok(String::from_utf8_lossy(&bytes).into_owned())
}

/// Reads and parses a JSON file, returning `None` if missing, unreadable, or invalid JSON.
///
/// Mirrors `readJsonSync<T>(path)` from `work/ovis/server/fs-json.ts`.
pub fn read_json_sync<T: DeserializeOwned>(path: impl AsRef<Path>) -> Option<T> {
    let content = read_utf8_lossy(path.as_ref()).ok()?;
    serde_json::from_str(&content).ok()
}

/// Convenience wrapper for [`read_json_sync`] returning [`serde_json::Value`].
pub fn read_json_value_sync(path: impl AsRef<Path>) -> Option<Value> {
    read_json_sync::<Value>(path)
}

/// Reads and parses a JSON file, returning `Ok(None)` on `ENOENT` (`ErrorKind::NotFound`)
/// and returning `Err(...)` for other I/O or JSON parse errors.
///
/// Mirrors `readJsonOrUndefined(path)` from `work/ovis/server/fs-json.ts`.
pub fn read_json_or_none<T: DeserializeOwned>(
    path: impl AsRef<Path>,
) -> Result<Option<T>, FsJsonError> {
    let content = match read_utf8_lossy(path.as_ref()) {
        Ok(c) => c,
        Err(err) if err.kind() == ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(FsJsonError::Io(err)),
    };
    let parsed = serde_json::from_str(&content)?;
    Ok(Some(parsed))
}

/// Convenience wrapper for [`read_json_or_none`] returning [`serde_json::Value`].
pub fn read_json_value_or_none(path: impl AsRef<Path>) -> Result<Option<Value>, FsJsonError> {
    read_json_or_none::<Value>(path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde::Deserialize;
    use std::fs;
    use tempfile::tempdir;

    #[derive(Debug, Deserialize, PartialEq)]
    struct Sample {
        name: String,
        count: i64,
    }

    #[test]
    fn read_json_sync_parses_valid_json() {
        let dir = tempdir().unwrap();
        let file = dir.path().join("valid.json");
        fs::write(&file, r#"{"name":"ovis","count":42}"#).unwrap();

        let typed: Option<Sample> = read_json_sync(&file);
        assert_eq!(
            typed,
            Some(Sample {
                name: "ovis".to_string(),
                count: 42
            })
        );

        let val = read_json_value_sync(&file).unwrap();
        assert_eq!(val["name"], "ovis");
        assert_eq!(val["count"], 42);
    }

    #[test]
    fn read_json_sync_returns_none_on_missing_invalid_or_directory() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.json");
        assert_eq!(read_json_value_sync(&missing), None);

        let invalid = dir.path().join("broken.json");
        fs::write(&invalid, "{not json").unwrap();
        assert_eq!(read_json_value_sync(&invalid), None);

        // Directory is unreadable as a file
        assert_eq!(read_json_value_sync(dir.path()), None);
    }

    #[test]
    fn read_json_or_none_returns_ok_none_on_enoent() {
        let dir = tempdir().unwrap();
        let missing = dir.path().join("missing.json");
        let res = read_json_value_or_none(&missing).unwrap();
        assert_eq!(res, None);
    }

    #[test]
    fn read_json_or_none_returns_err_on_invalid_json_and_directory() {
        let dir = tempdir().unwrap();
        let invalid = dir.path().join("bad.json");
        fs::write(&invalid, "[1, 2,").unwrap();
        let err = read_json_value_or_none(&invalid).unwrap_err();
        assert!(matches!(err, FsJsonError::Parse(_)));

        let dir_err = read_json_value_or_none(dir.path()).unwrap_err();
        assert!(matches!(dir_err, FsJsonError::Io(_)));
    }

    #[test]
    fn read_json_handles_null_and_primitives() {
        let dir = tempdir().unwrap();
        let null_file = dir.path().join("null.json");
        fs::write(&null_file, "null").unwrap();
        assert_eq!(read_json_value_sync(&null_file), Some(Value::Null));
        assert_eq!(
            read_json_value_or_none(&null_file).unwrap(),
            Some(Value::Null)
        );

        let num_file = dir.path().join("num.json");
        fs::write(&num_file, "123").unwrap();
        assert_eq!(read_json_sync::<i64>(&num_file), Some(123));
    }
}
