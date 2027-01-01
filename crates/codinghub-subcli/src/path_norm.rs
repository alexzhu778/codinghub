use std::collections::HashSet;

/// Prepends `<home>/.cargo/bin` and `<home>/.local/bin` to `PATH` while
/// preserving order and deduplicating non-empty segments.
pub fn prepend_user_cargo_and_local_bin(raw_path: Option<&str>, home: &str) -> Option<String> {
    let h = home.trim().trim_end_matches('/');
    if h.is_empty() {
        return raw_path.map(str::to_string);
    }
    let cargo_bin = format!("{h}/.cargo/bin");
    let local_bin = format!("{h}/.local/bin");
    let mut seen: HashSet<&str> = HashSet::new();
    let mut out: Vec<&str> = Vec::new();
    for seg in [cargo_bin.as_str(), local_bin.as_str()]
        .into_iter()
        .chain(raw_path.unwrap_or("").split(':'))
    {
        let s = seg.trim();
        if !s.is_empty() && seen.insert(s) {
            out.push(s);
        }
    }
    Some(out.join(":"))
}

#[cfg(test)]
mod tests {
    use super::prepend_user_cargo_and_local_bin;
    use crate::adapters::{build_subcli_env, BuildEnvOpts};
    use std::collections::BTreeMap;

    #[test]
    fn prepends_cargo_and_local_bin_ahead_of_usr_bin_and_dedups() {
        let mut base = BTreeMap::new();
        base.insert(
            "PATH".into(),
            "/usr/bin:/home/u/.local/bin:/bin:/home/u/.cargo/bin:/usr/bin".into(),
        );
        let opts = BuildEnvOpts {
            role: "read".into(),
            home: Some("/home/u".into()),
            base_env: base,
            ..Default::default()
        };
        let env = build_subcli_env("opencode", &opts);
        assert_eq!(
            env.get("PATH").map(String::as_str),
            Some("/home/u/.cargo/bin:/home/u/.local/bin:/usr/bin:/bin")
        );
        assert_eq!(
            prepend_user_cargo_and_local_bin(None, "/home/u").as_deref(),
            Some("/home/u/.cargo/bin:/home/u/.local/bin")
        );
    }

    #[test]
    fn extra_env_path_override_wins_and_empty_home_is_noop() {
        let mut base = BTreeMap::new();
        base.insert("PATH".into(), "/usr/bin:/bin".into());
        let mut extra = BTreeMap::new();
        extra.insert("PATH".into(), "/isolated/bin".into());
        let opts = BuildEnvOpts {
            role: "read".into(),
            home: Some("/home/u".into()),
            base_env: base,
            extra_env: extra,
            ..Default::default()
        };
        let env = build_subcli_env("opencode", &opts);
        assert_eq!(env.get("PATH").map(String::as_str), Some("/isolated/bin"));
        assert_eq!(
            prepend_user_cargo_and_local_bin(Some("/usr/bin"), "  ").as_deref(),
            Some("/usr/bin")
        );
    }
}
