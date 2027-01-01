use std::collections::{BTreeMap, HashMap};

use indexmap::IndexMap;

/// Lookup interface for environment variables used by [`user_home`] and [`environment_home`].
pub trait EnvLookup {
    /// Returns the value of `key` if present.
    fn get_var(&self, key: &str) -> Option<String>;
}

/// Reads environment variables from the current process (`std::env::var`).
#[derive(Debug, Default, Clone, Copy)]
pub struct ProcessEnv;

impl EnvLookup for ProcessEnv {
    fn get_var(&self, key: &str) -> Option<String> {
        std::env::var(key).ok()
    }
}

impl EnvLookup for HashMap<String, String> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

impl EnvLookup for HashMap<String, Option<String>> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.get(key).and_then(|v| v.clone())
    }
}

impl EnvLookup for BTreeMap<String, String> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

impl EnvLookup for BTreeMap<String, Option<String>> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.get(key).and_then(|v| v.clone())
    }
}

impl EnvLookup for IndexMap<String, String> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.get(key).cloned()
    }
}

impl EnvLookup for IndexMap<String, Option<String>> {
    fn get_var(&self, key: &str) -> Option<String> {
        self.get(key).and_then(|v| v.clone())
    }
}

impl EnvLookup for &[(&str, &str)] {
    fn get_var(&self, key: &str) -> Option<String> {
        self.iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| (*v).to_string())
    }
}

/// Returns the Node.js-compatible platform identifier for the current OS.
pub fn current_platform() -> &'static str {
    if cfg!(target_os = "windows") {
        "win32"
    } else if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(target_os = "linux") {
        "linux"
    } else if cfg!(target_os = "freebsd") {
        "freebsd"
    } else if cfg!(target_os = "openbsd") {
        "openbsd"
    } else {
        std::env::consts::OS
    }
}

fn non_empty(value: Option<String>) -> Option<String> {
    value.filter(|s| !s.is_empty())
}

fn os_homedir() -> Option<String> {
    std::env::home_dir().and_then(|p| {
        let s = p.to_string_lossy().into_owned();
        if s.is_empty() { None } else { Some(s) }
    })
}

/// Resolves the user's home directory from `env` and `platform`, without OS fallback.
///
/// On `"win32"`, checks `USERPROFILE` first, then `HOME`.
/// Elsewhere, checks only `HOME` (`USERPROFILE` is ignored).
/// Empty strings are treated as unset, returning `""` when missing.
pub fn environment_home<E: EnvLookup + ?Sized>(env: &E, platform: &str) -> String {
    if platform == "win32" {
        non_empty(env.get_var("USERPROFILE"))
            .or_else(|| non_empty(env.get_var("HOME")))
            .unwrap_or_default()
    } else {
        non_empty(env.get_var("HOME")).unwrap_or_default()
    }
}

/// Resolves the user's home directory from `env` and `platform`, with a customizable OS fallback.
///
/// When `environment_home(env, platform)` is empty:
/// - on `"win32"`, calls `os_fallback()` (matching Node's `os.homedir()`);
/// - elsewhere, returns `""`.
pub fn user_home_with_fallback<E, F>(env: &E, platform: &str, os_fallback: F) -> String
where
    E: EnvLookup + ?Sized,
    F: FnOnce() -> Option<String>,
{
    let from_env = environment_home(env, platform);
    if !from_env.is_empty() {
        return from_env;
    }
    if platform == "win32" {
        non_empty(os_fallback()).unwrap_or_default()
    } else {
        String::new()
    }
}

/// Resolves the user's home directory from `env` and `platform`.
///
/// Mirrors `userHome(env, platform)` from `work/ovis/server/user-home.ts`.
pub fn user_home<E: EnvLookup + ?Sized>(env: &E, platform: &str) -> String {
    user_home_with_fallback(env, platform, os_homedir)
}

/// Resolves the user's home directory using the current process environment and platform.
pub fn user_home_process() -> String {
    user_home(&ProcessEnv, current_platform())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn linux_uses_home_and_ignores_userprofile() {
        let mut env = HashMap::new();
        env.insert("USERPROFILE".to_string(), "C:\\Users\\Alice".to_string());
        assert_eq!(environment_home(&env, "linux"), "");
        assert_eq!(
            user_home_with_fallback(&env, "linux", || Some("/fallback".to_string())),
            ""
        );

        env.insert("HOME".to_string(), "/home/alice".to_string());
        assert_eq!(environment_home(&env, "linux"), "/home/alice");
        assert_eq!(
            user_home_with_fallback(&env, "linux", || Some("/fallback".to_string())),
            "/home/alice"
        );
    }

    #[test]
    fn darwin_treats_empty_home_as_missing() {
        let mut env = HashMap::new();
        env.insert("HOME".to_string(), String::new());
        env.insert("USERPROFILE".to_string(), "/ignored".to_string());
        assert_eq!(environment_home(&env, "darwin"), "");
        assert_eq!(
            user_home_with_fallback(&env, "darwin", || Some("/fallback".to_string())),
            ""
        );
    }

    #[test]
    fn win32_prefers_userprofile_then_home_then_os_fallback() {
        let mut env = HashMap::new();
        env.insert("USERPROFILE".to_string(), "C:\\Users\\Win".to_string());
        env.insert("HOME".to_string(), "/git/home".to_string());
        assert_eq!(environment_home(&env, "win32"), "C:\\Users\\Win");
        assert_eq!(
            user_home_with_fallback(&env, "win32", || Some("C:\\Users\\OS".to_string())),
            "C:\\Users\\Win"
        );

        // Empty USERPROFILE falls back to HOME
        env.insert("USERPROFILE".to_string(), String::new());
        assert_eq!(environment_home(&env, "win32"), "/git/home");
        assert_eq!(
            user_home_with_fallback(&env, "win32", || Some("C:\\Users\\OS".to_string())),
            "/git/home"
        );

        // Both empty falls back to OS homedir on win32
        env.insert("HOME".to_string(), String::new());
        assert_eq!(environment_home(&env, "win32"), "");
        assert_eq!(
            user_home_with_fallback(&env, "win32", || Some("C:\\Users\\OS".to_string())),
            "C:\\Users\\OS"
        );
    }

    #[test]
    fn option_map_and_slice_lookup_work() {
        let mut opt_map: HashMap<String, Option<String>> = HashMap::new();
        opt_map.insert("HOME".to_string(), None);
        opt_map.insert("USERPROFILE".to_string(), Some("C:\\U".to_string()));
        assert_eq!(environment_home(&opt_map, "win32"), "C:\\U");
        assert_eq!(environment_home(&opt_map, "linux"), "");

        let slice: &[(&str, &str)] = &[("HOME", "/tmp/home")];
        assert_eq!(environment_home(&slice, "linux"), "/tmp/home");
    }
}
