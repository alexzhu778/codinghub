use std::collections::{BTreeMap, HashMap};

use crate::error::StorePrimitivesError;

/// Linux extended attribute name storing POSIX access control lists.
pub const LINUX_ACCESS_LIST: &str = "system.posix_acl_access";
/// macOS `ACL_TYPE_EXTENDED` constant.
pub const MACOS_EXTENDED_ACL: i32 = 0x100;
/// macOS `ENOENT` indicating a file has no extended ACL.
pub const NO_ACL: i32 = 2;

/// Returns `true` when `errno` indicates the filesystem does not support extended attributes
/// on the given `platform` (`ENOTSUP` / `EOPNOTSUPP`).
pub fn is_unsupported_errno(platform: &str, errno: i32) -> bool {
    match platform {
        "linux" => errno == 95,
        "darwin" => errno == 45 || errno == 102,
        _ => false,
    }
}

/// Injectable extended attribute and ACL backend (zero FFI, zero `unsafe`).
///
/// Mirrors the platform C calls in `server/file-attributes.ts`.
pub trait AttributeBackend {
    /// Lists all extended attribute names on file descriptor `fd`, or returns an OS `errno`.
    fn list_xattrs(&self, fd: i32) -> Result<Vec<String>, i32>;

    /// Reads the value of attribute `name` from `fd`, or returns an OS `errno`.
    fn get_xattr(&self, fd: i32, name: &str) -> Result<Vec<u8>, i32>;

    /// Sets the value of attribute `name` on `fd`, or returns an OS `errno`.
    fn set_xattr(&mut self, fd: i32, name: &str, value: &[u8]) -> Result<(), i32>;

    /// Removes attribute `name` from `fd`, or returns an OS `errno`.
    fn remove_xattr(&mut self, fd: i32, name: &str) -> Result<(), i32>;

    /// macOS-only extended ACL copy. Returns `None` on platforms without a separate ACL API,
    /// `Some(Ok(()))` on success, or `Some(Err(errno))` on failure.
    fn copy_acl(&mut self, _from: i32, _to: i32) -> Option<Result<(), i32>> {
        None
    }

    /// Returns whether the backend is available on this platform (mirrors `calls(platform) !== null`).
    fn is_available(&self, platform: &str) -> bool {
        platform == "linux" || platform == "darwin"
    }
}

/// Backend representing an unsupported platform (e.g., Windows or unavailable C library).
#[derive(Debug, Default, Clone, Copy)]
pub struct UnsupportedAttributeBackend;

impl AttributeBackend for UnsupportedAttributeBackend {
    fn list_xattrs(&self, _fd: i32) -> Result<Vec<String>, i32> {
        Err(95)
    }

    fn get_xattr(&self, _fd: i32, _name: &str) -> Result<Vec<u8>, i32> {
        Err(95)
    }

    fn set_xattr(&mut self, _fd: i32, _name: &str, _value: &[u8]) -> Result<(), i32> {
        Err(95)
    }

    fn remove_xattr(&mut self, _fd: i32, _name: &str) -> Result<(), i32> {
        Err(95)
    }

    fn is_available(&self, _platform: &str) -> bool {
        false
    }
}

/// Deterministic in-memory [`AttributeBackend`] for unit tests and differential testing.
#[derive(Debug, Default, Clone)]
pub struct InMemoryAttributeBackend {
    pub xattrs: HashMap<i32, BTreeMap<String, Vec<u8>>>,
    pub acls: HashMap<i32, Option<Vec<u8>>>,
    pub list_errors: HashMap<i32, i32>,
    pub get_errors: HashMap<(i32, String), i32>,
    pub set_errors: HashMap<(i32, String), i32>,
    pub remove_errors: HashMap<(i32, String), i32>,
    pub darwin_acl_mode: bool,
    pub acl_copy_error: Option<i32>,
}

impl InMemoryAttributeBackend {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn insert_attr(&mut self, fd: i32, name: impl Into<String>, value: Vec<u8>) {
        self.xattrs
            .entry(fd)
            .or_default()
            .insert(name.into(), value);
    }

    pub fn attrs_of(&self, fd: i32) -> BTreeMap<String, Vec<u8>> {
        self.xattrs.get(&fd).cloned().unwrap_or_default()
    }
}

impl AttributeBackend for InMemoryAttributeBackend {
    fn list_xattrs(&self, fd: i32) -> Result<Vec<String>, i32> {
        if let Some(&errno) = self.list_errors.get(&fd) {
            return Err(errno);
        }
        Ok(self
            .xattrs
            .get(&fd)
            .map(|m| m.keys().cloned().collect())
            .unwrap_or_default())
    }

    fn get_xattr(&self, fd: i32, name: &str) -> Result<Vec<u8>, i32> {
        if let Some(&errno) = self.get_errors.get(&(fd, name.to_string())) {
            return Err(errno);
        }
        self.xattrs
            .get(&fd)
            .and_then(|m| m.get(name))
            .cloned()
            .ok_or(61) // ENODATA
    }

    fn set_xattr(&mut self, fd: i32, name: &str, value: &[u8]) -> Result<(), i32> {
        if let Some(&errno) = self.set_errors.get(&(fd, name.to_string())) {
            return Err(errno);
        }
        self.xattrs
            .entry(fd)
            .or_default()
            .insert(name.to_string(), value.to_vec());
        Ok(())
    }

    fn remove_xattr(&mut self, fd: i32, name: &str) -> Result<(), i32> {
        if let Some(&errno) = self.remove_errors.get(&(fd, name.to_string())) {
            return Err(errno);
        }
        if let Some(map) = self.xattrs.get_mut(&fd) {
            map.remove(name);
        }
        Ok(())
    }

    fn copy_acl(&mut self, from: i32, to: i32) -> Option<Result<(), i32>> {
        if !self.darwin_acl_mode {
            return None;
        }
        if let Some(errno) = self.acl_copy_error {
            return Some(Err(errno));
        }
        let acl = self.acls.get(&from).cloned().unwrap_or(None);
        self.acls.insert(to, acl);
        Some(Ok(()))
    }
}

fn list_names(
    backend: &dyn AttributeBackend,
    fd: i32,
    platform: &str,
) -> Result<Vec<String>, StorePrimitivesError> {
    match backend.list_xattrs(fd) {
        Ok(names) => Ok(names.into_iter().filter(|n| !n.is_empty()).collect()),
        Err(errno) if is_unsupported_errno(platform, errno) => Ok(Vec::new()),
        Err(_) => Err(StorePrimitivesError::AttributeError(
            "the file's attributes could not be listed".to_string(),
        )),
    }
}

/// Carries extended attributes and access lists from `from` to `to`, returning a typed
/// [`StorePrimitivesError::AttributeError`] when an ACL (or attribute listing) cannot be preserved.
///
/// Mirrors `copyFileAttributes(from, to, platform)` from `server/file-attributes.ts`:
/// - Non-ACL attributes are copied best-effort (failures are ignored).
/// - Inherited attributes on `to` that are not present on `from` are removed; failure to remove
///   `system.posix_acl_access` aborts with an error.
/// - Failure to read or write `system.posix_acl_access` aborts with an error.
/// - On macOS, `copy_acl` failure aborts with an error.
pub fn copy_file_attributes(
    backend: &mut dyn AttributeBackend,
    from: i32,
    to: i32,
    platform: &str,
) -> Result<(), StorePrimitivesError> {
    if !backend.is_available(platform) {
        return Err(StorePrimitivesError::AttributeError(format!(
            "file attributes backend unavailable on platform '{platform}'"
        )));
    }

    let found = list_names(backend, from, platform)?;
    let inherited = list_names(backend, to, platform)?;

    for name in inherited.iter().filter(|name| !found.contains(*name)) {
        if backend.remove_xattr(to, name).is_err() && name == LINUX_ACCESS_LIST {
            return Err(StorePrimitivesError::AttributeError(format!(
                "failed to remove inherited access list '{LINUX_ACCESS_LIST}' on fd {to}"
            )));
        }
    }

    for name in &found {
        let bytes = match backend.get_xattr(from, name) {
            Ok(b) => b,
            Err(_) if name == LINUX_ACCESS_LIST => {
                return Err(StorePrimitivesError::AttributeError(format!(
                    "failed to read access list '{LINUX_ACCESS_LIST}' from fd {from}"
                )));
            }
            Err(_) => continue,
        };
        if backend.set_xattr(to, name, &bytes).is_err() && name == LINUX_ACCESS_LIST {
            return Err(StorePrimitivesError::AttributeError(format!(
                "failed to set access list '{LINUX_ACCESS_LIST}' on fd {to}"
            )));
        }
    }

    if let Some(Err(errno)) = backend.copy_acl(from, to) {
        return Err(StorePrimitivesError::AttributeError(format!(
            "failed to copy extended ACL from fd {from} to fd {to} (errno {errno})"
        )));
    }

    Ok(())
}

/// Boolean convenience wrapper matching `copyFileAttributes(from, to, platform): boolean`.
pub fn copy_file_attributes_bool(
    backend: &mut dyn AttributeBackend,
    from: i32,
    to: i32,
    platform: &str,
) -> bool {
    copy_file_attributes(backend, from, to, platform).is_ok()
}
