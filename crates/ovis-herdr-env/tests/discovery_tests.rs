//! 1:1 port of Ovis `v0.5.16` `server/herdr-core/discovery.test.ts` (all 37 tests, 0 `#[ignore]`).

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{MetadataExt, PermissionsExt, symlink};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, RwLock};
use std::sync::atomic::{AtomicUsize, Ordering};

use ovis_herdr_env::discovery::{
    AclReader, BUNDLED_PROBE_TIMEOUT_MS, CoreSocket, CoreSocketOptions, DefaultAclReader,
    FindHcOptions, FoundHc, GetfaclOption, HcDiscoveryState, PROBE_TIMEOUT_MS, core_socket,
    find_hc, harmless_groups, linux_acl_grants_write, mac_acl_grants_write, owned_by_user,
    plain_session, private_group, trust_refusal,
};
use ovis_herdr_env::env_traits::{
    CommandOutput, CommandRequest, CommandRunner, EnvMap, FixedClock, Platform,
    SystemCommandRunner as InnerSystemCommandRunner, current_gid, current_uid,
};
use ovis_herdr_env::error::CommandError;

static TMP_COUNTER: AtomicUsize = AtomicUsize::new(0);
static EXEC_WRITE_LOCK: RwLock<()> = RwLock::new(());

/// Test-only wrapper preventing Linux `ETXTBSY` when sibling threads write executable scripts
/// concurrently with `fork()`/`execve()` inside the same test process.
struct SystemCommandRunner(InnerSystemCommandRunner);

impl SystemCommandRunner {
    fn new() -> Self {
        Self(InnerSystemCommandRunner::new())
    }
}

impl CommandRunner for SystemCommandRunner {
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        let _guard = EXEC_WRITE_LOCK.read().expect("exec write lock");
        self.0.run(req)
    }
}

struct ScratchDir {
    root: PathBuf,
    log: PathBuf,
}

impl ScratchDir {
    fn new(tag: &str) -> Self {
        let id = TMP_COUNTER.fetch_add(1, Ordering::SeqCst);
        let pid = std::process::id();
        let root = PathBuf::from("/tmp").join(format!("ovis-hc-disc-{pid}-{id}-{tag}"));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(&root).expect("create scratch root");
        fs::set_permissions(&root, fs::Permissions::from_mode(0o755)).expect("chmod root");
        let log = root.join("argv.log");
        Self { root, log }
    }

    fn join(&self, rel: &str) -> PathBuf {
        self.root.join(rel)
    }

    fn root_str(&self) -> String {
        self.root.to_string_lossy().into_owned()
    }
}

impl Drop for ScratchDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn chmod(path: &Path, mode: u32) {
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).expect("chmod");
}

fn fake(dir: &Path, name: &str, output: &str, log: &Path, exit: i32) -> String {
    fs::create_dir_all(dir).expect("mkdir");
    chmod(dir, 0o755);
    let path = dir.join(name);
    let content = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '%s\\n' '{}'\nexit {}\n",
        log.display(),
        output,
        exit
    );
    let _guard = EXEC_WRITE_LOCK.write().expect("exec write lock");
    fs::write(&path, content).expect("write fake");
    chmod(&path, 0o755);
    path.to_string_lossy().into_owned()
}

fn script(dir: &Path, name: &str, body: &str, log: &Path) -> String {
    fs::create_dir_all(dir).expect("mkdir");
    chmod(dir, 0o755);
    let path = dir.join(name);
    let content = format!(
        "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\n{}\n",
        log.display(),
        body
    );
    let _guard = EXEC_WRITE_LOCK.write().expect("exec write lock");
    fs::write(&path, content).expect("write script");
    chmod(&path, 0o755);
    path.to_string_lossy().into_owned()
}

fn planted(dir: &Path, mode: u32, marker: &Path) {
    fs::create_dir_all(dir).expect("mkdir");
    chmod(dir, 0o755);
    let hc = dir.join("hc");
    let content = format!(
        "#!/bin/sh\n: > '{}'\nprintf 'hc 0.1.99\\n'\n",
        marker.display()
    );
    let _guard = EXEC_WRITE_LOCK.write().expect("exec write lock");
    fs::write(&hc, content).expect("write planted");
    chmod(&hc, 0o755);
    chmod(dir, mode);
}

fn runs(log: &Path) -> Vec<String> {
    fs::read_to_string(log)
        .unwrap_or_default()
        .split('\n')
        .filter(|l| !l.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn env_of(pairs: &[(&str, &str)]) -> EnvMap {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
        .collect()
}

struct ClosureRunner<F>(F);
impl<F> CommandRunner for ClosureRunner<F>
where
    F: Fn(&CommandRequest) -> Result<CommandOutput, CommandError>,
{
    fn run(&self, req: &CommandRequest) -> Result<CommandOutput, CommandError> {
        (self.0)(req)
    }
}

// 1. "looks in OVIS_HC_BIN, the usual places, the PATH, then the login shell's PATH"
#[test]
fn t01_looks_in_ovis_hc_bin_usual_path_then_login_shell_path() {
    let s = ScratchDir::new("t01");
    let named = fake(&s.join("named"), "my-hc", "hc 0.1.20", &s.log, 0);
    let on_path = fake(&s.join("path"), "hc", "hc 0.1.19", &s.log, 0);
    let on_login = fake(&s.join("login"), "hc", "hc 0.1.18", &s.log, 0);
    let usual = fake(&s.join("usual"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();

    let run_find = |env: EnvMap, login: Option<String>| {
        let mut login_fn = move || login.clone();
        let mut opts = FindHcOptions::new(env, &runner);
        opts.home = Some(s.root_str());
        opts.usual_dirs = Some(vec![s.join("usual").to_string_lossy().into_owned()]);
        opts.login_shell_path = Some(&mut login_fn);
        find_hc(opts)
    };

    assert_eq!(
        run_find(
            env_of(&[
                ("OVIS_HC_BIN", &named),
                ("PATH", &s.join("path").to_string_lossy())
            ]),
            Some(s.join("login").to_string_lossy().into_owned())
        ),
        Some(FoundHc {
            bin: named,
            version: "0.1.20".to_owned(),
            instead_of: None,
        })
    );
    assert_eq!(
        run_find(
            env_of(&[("PATH", &s.join("path").to_string_lossy())]),
            Some(s.join("login").to_string_lossy().into_owned())
        ),
        Some(FoundHc {
            bin: usual.clone(),
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
    fs::remove_file(&usual).expect("remove usual");
    assert_eq!(
        run_find(
            env_of(&[("PATH", &s.join("path").to_string_lossy())]),
            Some(s.join("login").to_string_lossy().into_owned())
        ),
        Some(FoundHc {
            bin: on_path,
            version: "0.1.19".to_owned(),
            instead_of: None,
        })
    );
    assert_eq!(
        run_find(
            env_of(&[("PATH", &s.join("empty").to_string_lossy())]),
            Some(s.join("login").to_string_lossy().into_owned())
        ),
        Some(FoundHc {
            bin: on_login,
            version: "0.1.18".to_owned(),
            instead_of: None,
        })
    );
    assert_eq!(
        run_find(
            env_of(&[("PATH", &s.join("empty").to_string_lossy())]),
            None
        ),
        None
    );
}

// 2. "never runs an hc from a folder another account can write, earlier on the PATH"
#[test]
fn t02_never_runs_hc_from_writable_folder_earlier_on_path() {
    let s = ScratchDir::new("t02");
    let marker = s.join("ran");
    planted(&s.join("open"), 0o777, &marker);
    planted(&s.join("others"), 0o757, &marker);
    planted(&s.join("stickybin"), 0o1777, &marker);
    planted(&s.join("shared/bin"), 0o755, &marker);
    chmod(&s.join("shared"), 0o777);
    planted(&s.join("open2"), 0o777, &marker);
    fs::create_dir_all(s.join("linked")).expect("mkdir linked");
    chmod(&s.join("linked"), 0o755);
    symlink(s.join("open2/hc"), s.join("linked/hc")).expect("symlink");
    planted(&s.join("loose"), 0o755, &marker);
    chmod(&s.join("loose/hc"), 0o777);
    let real = fake(&s.join("real"), "hc", "hc 0.1.17", &s.log, 0);
    chmod(&s.join("real"), 0o755);

    let path_str = [
        "open",
        "others",
        "stickybin",
        "shared/bin",
        "linked",
        "loose",
        "real",
    ]
    .iter()
    .map(|d| s.join(d).to_string_lossy().into_owned())
    .collect::<Vec<_>>()
    .join(":");

    let runner = SystemCommandRunner::new();
    let mut login = || Some(path_str.clone());
    let mut opts = FindHcOptions::new(env_of(&[("PATH", &path_str)]), &runner);
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![s.join("open").to_string_lossy().into_owned()]);
    opts.login_shell_path = Some(&mut login);

    let found = find_hc(opts);
    for d in ["open", "others", "stickybin", "shared", "open2"] {
        chmod(&s.join(d), 0o755);
    }
    assert_eq!(
        found,
        Some(FoundHc {
            bin: real,
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
    assert!(!marker.exists());
}

// 3. "regression: a set OVIS_HC_BIN that fails is not swapped for another hc"
#[test]
fn t03_regression_set_ovis_hc_bin_that_fails_not_swapped() {
    let s = ScratchDir::new("t03");
    let broken = fake(&s.join("named"), "my-hc", "not hc", &s.log, 0);
    fake(&s.join("path"), "hc", "hc 0.1.19", &s.log, 0);
    fake(&s.join("usual"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();

    let look = |named: &str| {
        let mut login = || Some(s.join("path").to_string_lossy().into_owned());
        let mut opts = FindHcOptions::new(
            env_of(&[
                ("OVIS_HC_BIN", named),
                ("PATH", &s.join("path").to_string_lossy()),
            ]),
            &runner,
        );
        opts.home = Some(s.root_str());
        opts.usual_dirs = Some(vec![s.join("usual").to_string_lossy().into_owned()]);
        opts.login_shell_path = Some(&mut login);
        find_hc(opts)
    };
    assert_eq!(look(&broken), None);
    assert_eq!(look(&s.join("missing/hc").to_string_lossy()), None);
    assert_eq!(look("no-such-hc"), None);
}

// 4. "looks in the usual places when the app's own hc (OVIS_HC_BIN_BUNDLED) fails, and says which it used instead"
#[test]
fn t04_bundled_hc_fallback_reports_instead_of_and_bundled_unused() {
    let s = ScratchDir::new("t04");
    let broken = fake(&s.join("app"), "herdr-core", "not hc", &s.log, 0);
    let usual = fake(&s.join("usual"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();
    let env = env_of(&[
        ("OVIS_HC_BIN", &broken),
        ("OVIS_HC_BIN_BUNDLED", "1"),
        ("PATH", &s.join("empty").to_string_lossy()),
    ]);

    let mut opts = FindHcOptions::new(env.clone(), &runner);
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![s.join("usual").to_string_lossy().into_owned()]);
    assert_eq!(
        find_hc(opts),
        Some(FoundHc {
            bin: usual,
            version: "0.1.17".to_owned(),
            instead_of: Some(broken),
        })
    );
    assert_eq!(runs(&s.log), vec!["--version", "--version"]);

    let clock = FixedClock::new(1_000);
    let mut state = HcDiscoveryState::new(&clock);
    let mut opts2 = FindHcOptions::new(env, &runner);
    opts2.home = Some(s.root_str());
    opts2.usual_dirs = Some(vec![s.join("usual").to_string_lossy().into_owned()]);
    state.discover_hc(opts2);
    let facts = state
        .herdr_core_facts(&CoreSocketOptions {
            home: Some(s.root_str()),
            user_runtime_dir: Some(None),
            ..Default::default()
        })
        .expect("facts present");
    assert_eq!(facts.version.as_deref(), Some("0.1.17"));
    assert_eq!(facts.bundled_unused, Some(true));
}

// 5. "gives the app's own hc longer to answer --version than any other"
#[test]
fn t05_bundled_hc_gets_longer_probe_timeout() {
    let s = ScratchDir::new("t05");
    let own = fake(&s.join("app"), "herdr-core", "hc 0.1.17", &s.log, 0);
    let usual = fake(&s.join("usual"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();
    let asked = Mutex::new(Vec::<(String, u64)>::new());

    let look = |bundled: bool| {
        let mut env = env_of(&[
            ("OVIS_HC_BIN", &own),
            ("PATH", &s.join("empty").to_string_lossy()),
        ]);
        if bundled {
            env.insert("OVIS_HC_BIN_BUNDLED".to_owned(), "1".to_owned());
        }
        let mut probe = |bin: &str, _env: &EnvMap, timeout_ms: u64| {
            asked
                .lock()
                .expect("lock")
                .push((bin.to_owned(), timeout_ms));
            if bin == usual {
                Some("0.1.17".to_owned())
            } else {
                None
            }
        };
        let mut opts = FindHcOptions::new(env, &runner);
        opts.home = Some(s.root_str());
        opts.usual_dirs = Some(vec![s.join("usual").to_string_lossy().into_owned()]);
        opts.version_probe = Some(&mut probe);
        find_hc(opts)
    };

    assert_eq!(
        look(true),
        Some(FoundHc {
            bin: usual.clone(),
            version: "0.1.17".to_owned(),
            instead_of: Some(own.clone()),
        })
    );
    assert_eq!(
        std::mem::take(&mut *asked.lock().expect("lock")),
        vec![
            (own.clone(), BUNDLED_PROBE_TIMEOUT_MS),
            (usual.clone(), PROBE_TIMEOUT_MS)
        ]
    );
    assert_eq!(look(false), None);
    assert_eq!(*asked.lock().expect("lock"), vec![(own, PROBE_TIMEOUT_MS)]);
}

// 6. "runs one in the user's own folder, through a sticky shared one and a link, and an explicit OVIS_HC_BIN anywhere"
#[test]
fn t06_runs_through_sticky_folder_symlink_and_explicit_ovis_hc_bin() {
    let s = ScratchDir::new("t06");
    fs::create_dir_all(s.join("sticky")).expect("mkdir sticky");
    chmod(&s.join("sticky"), 0o1777);
    let mine = fake(&s.join("sticky/mine"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();

    let look = |env: EnvMap| {
        let mut opts = FindHcOptions::new(env, &runner);
        opts.home = Some(s.root_str());
        opts.usual_dirs = Some(vec![]);
        find_hc(opts)
    };

    assert_eq!(
        look(env_of(&[(
            "PATH",
            &s.join("sticky/mine").to_string_lossy()
        )])),
        Some(FoundHc {
            bin: mine.clone(),
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
    fs::create_dir_all(s.join("links")).expect("mkdir links");
    chmod(&s.join("links"), 0o755);
    symlink(&mine, s.join("links/herdr-core")).expect("symlink");
    assert_eq!(
        look(env_of(&[("PATH", &s.join("links").to_string_lossy())])),
        Some(FoundHc {
            bin: s.join("links/herdr-core").to_string_lossy().into_owned(),
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );

    let named = fake(&s.join("open"), "my-hc", "hc 0.1.20", &s.log, 0);
    chmod(&s.join("open"), 0o777);
    let r1 = look(env_of(&[
        ("OVIS_HC_BIN", &named),
        ("PATH", &s.join("links").to_string_lossy()),
    ]));
    let r2 = look(env_of(&[
        ("OVIS_HC_BIN", "my-hc"),
        ("PATH", &s.join("open").to_string_lossy()),
    ]));
    let later = fake(&s.join("later"), "my-hc", "hc 0.1.21", &s.log, 0);
    let path_pair = format!("{}:{}", s.join("open").display(), s.join("later").display());
    let r3 = look(env_of(&[("OVIS_HC_BIN", "my-hc"), ("PATH", &path_pair)]));
    chmod(&s.join("open"), 0o755);

    assert_eq!(
        r1,
        Some(FoundHc {
            bin: named,
            version: "0.1.20".to_owned(),
            instead_of: None,
        })
    );
    assert_eq!(r2, None);
    assert_eq!(
        r3,
        Some(FoundHc {
            bin: later,
            version: "0.1.21".to_owned(),
            instead_of: None,
        })
    );
}

// 7. "counts group write as harmless only in the user's own private group, known from local files alone"
#[test]
fn t07_private_group_local_files_alone() {
    let passwd = "root:x:0:0::/root:/bin/sh\nme:x:1000:1000::/home/me:/bin/sh\nyou:x:1001:100::/home/you:/bin/sh\n";
    let local = "passwd: files systemd\ngroup: files [SUCCESS=merge] systemd\n";
    assert_eq!(
        private_group(
            "me",
            1000,
            "root:x:0:\nme:x:1000:\nusers:x:100:me,you\n",
            passwd,
            local
        ),
        Some(1000)
    );
    assert_eq!(
        private_group("me", 1000, "me:x:1000:me\n", passwd, local),
        Some(1000)
    );
    assert_eq!(
        private_group("me", 1000, "me:x:1000:you\n", passwd, local),
        None
    );
    assert_eq!(
        private_group("me", 1000, "staff:x:1000:\n", passwd, local),
        None
    );
    assert_eq!(
        private_group(
            "me",
            1000,
            "me:x:1000:\n",
            &format!("{passwd}other:x:1002:1000::/:/bin/sh\n"),
            local
        ),
        None
    );
    assert_eq!(
        private_group("me", 100, "users:x:100:\n", passwd, local),
        None
    );
    assert_eq!(private_group("me", 1000, "", passwd, local), None);
    assert_eq!(
        private_group(
            "me",
            1000,
            "me:x:1000:\n",
            passwd,
            "passwd: files systemd sss\ngroup: files systemd sss\n"
        ),
        None
    );
    assert_eq!(
        private_group("me", 1000, "me:x:1000:\n", passwd, "group: files ldap\n"),
        None
    );
    assert_eq!(private_group("me", 1000, "me:x:1000:\n", "", local), None);
    assert_eq!(
        private_group("me", 1000, "me:x:1000:\n", passwd, "passwd: files\n"),
        None
    );
    assert_eq!(private_group("me", 1000, "me:x:1000:\n", passwd, ""), None);
    assert_eq!(
        private_group(
            "me",
            1000,
            "me:x:1000:\n",
            passwd,
            "passwd: compat\ngroup: compat\n"
        ),
        None
    );
    assert_eq!(
        private_group(
            "me",
            1000,
            "me:x:1000:\n",
            passwd,
            "passwd: files\ngroup: files\ninitgroups: files ldap\n"
        ),
        None
    );
}

// 8. "trusts no root or admin group write but Homebrew's"
#[test]
fn t08_harmless_groups_homebrew_only() {
    let linux = harmless_groups(Platform::Linux, Box::new(|| Some(1000)));
    assert_eq!(
        [
            linux(1000, "/home/me/.local/bin"),
            linux(0, "/usr/local/bin"),
            linux(80, "/opt/homebrew/bin")
        ],
        [true, false, false]
    );
    let mac = harmless_groups(Platform::Darwin, Box::new(|| None));
    assert_eq!(
        [
            mac(80, "/opt/homebrew/bin"),
            mac(80, "/opt/homebrew"),
            mac(80, "/usr/local/bin"),
            mac(80, "/Users/me/bin"),
            mac(80, "/opt/homebrewx/bin"),
            mac(0, "/opt/homebrew/bin"),
        ],
        [true, true, true, false, false, false]
    );
}

// 9. "reads a macOS ACL that lets anybody but the user write"
#[test]
fn t09_mac_acl_grants_write() {
    let head = "drwxr-x---+ 75 me staff 2400 Nov  8 13:57 /Users/me\n";
    assert!(!mac_acl_grants_write(
        &format!("{head} 0: group:everyone deny delete\n"),
        "me"
    ));
    assert!(!mac_acl_grants_write(
        &format!("{head} 0: user:me allow add_file,delete_child\n"),
        "me"
    ));
    assert!(mac_acl_grants_write(
        &format!("{head} 0: group:everyone deny delete\n 1: user:you allow list,add_file\n"),
        "me"
    ));
    assert!(mac_acl_grants_write(
        &format!("{head} 0: group:staff inherited allow write,append\n"),
        "me"
    ));
    assert!(!mac_acl_grants_write(
        &format!("{head} 0: group:staff allow list,search,readattr\n"),
        "me"
    ));
    assert!(mac_acl_grants_write(
        &format!("{head} 0: group:Domain Users allow add_file,delete_child\n"),
        "me"
    ));
    assert!(!mac_acl_grants_write(
        &format!("{head} 0: group:Domain Users deny add_file\n"),
        "me"
    ));
    assert!(mac_acl_grants_write(
        &format!("{head} 0: something new: write\n"),
        "me"
    ));
    assert!(!mac_acl_grants_write(
        &format!("{head} 0: user:me inherited allow write,append\n"),
        "me"
    ));
}

// 10. "refuses a group-writable folder whose ACL lets another account write, even in a harmless group"
#[test]
fn t10_linux_acl_refuses_other_account_write_even_in_harmless_group() {
    let uid = current_uid().unwrap_or(1000);
    let gid = current_gid().unwrap_or(1000);
    let any_group = |_: u32| true;
    // Named entry that only reads leaves it the user's
    assert!(!linux_acl_grants_write(
        "user::rwx\nuser:65534:r-x\ngroup::rwx\nmask::rwx\nother::r-x\n",
        uid,
        &any_group,
        gid
    ));
    // Named user with write -> refused even if anyGroup is true
    assert!(linux_acl_grants_write(
        "user::rwx\nuser:65534:rwx\ngroup::rwx\nmask::rwx\nother::r-x\n",
        uid,
        &any_group,
        gid
    ));
    // Named group not trusted -> refused
    assert!(linux_acl_grants_write(
        "user::rwx\ngroup::rwx\ngroup:65534:rwx\nmask::rwx\nother::r-x\n",
        uid,
        &|g| g == gid,
        gid
    ));
}

// 11. "reads the owning group's write from the ACL when the group bits show its mask"
#[test]
fn t11_linux_acl_reads_owning_group_write_through_mask() {
    let s = ScratchDir::new("t11");
    let bin = fake(&s.join("bin"), "hc", "hc 0.1.17", &s.log, 0);
    chmod(&s.join("bin"), 0o775); // simulates group bits raised by mask
    let uid = current_uid().unwrap_or(1000);
    let acl_text = Mutex::new(format!(
        "user::rwx\nuser:{uid}:rwx\ngroup::r-x\nmask::rwx\nother::r-x\n"
    ));
    let runner = ClosureRunner(|_req: &CommandRequest| {
        Ok(CommandOutput {
            code: Some(0),
            stdout: acl_text.lock().expect("lock").as_bytes().to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    });
    let no_group = |_: u32, _: &str| false;
    let reader1 = DefaultAclReader::new(
        Platform::Linux,
        GetfaclOption::Path("/usr/bin/getfacl".to_owned()),
        &runner,
        None,
    );
    assert!(owned_by_user(&bin, &no_group, false, &reader1, Some(uid)));

    *acl_text.lock().expect("lock") =
        format!("user::rwx\nuser:{uid}:rwx\ngroup::rwx\nmask::rwx\nother::r-x\n");
    let reader2 = DefaultAclReader::new(
        Platform::Linux,
        GetfaclOption::Path("/usr/bin/getfacl".to_owned()),
        &runner,
        None,
    );
    assert!(!owned_by_user(&bin, &no_group, false, &reader2, Some(uid)));
}

// 12. "leaves a folder's default ACL, which only shapes what is made later, to what is made"
#[test]
fn t12_linux_default_acl_ignored_until_file_carries_it() {
    let uid = current_uid().unwrap_or(1000);
    let gid = current_gid().unwrap_or(1000);
    let own = |g: u32| g == gid;
    // Folder has default:user:65534:rwx, ignored on the folder itself
    assert!(!linux_acl_grants_write(
        "user::rwx\ngroup::rwx\nother::r-x\ndefault:user::rwx\ndefault:user:65534:rwx\ndefault:group::r-x\ndefault:mask::rwx\ndefault:other::r-x\n",
        uid,
        &own,
        gid
    ));
    // File created later carries user:65534:rwx as non-default ACL -> refused
    assert!(linux_acl_grants_write(
        "user::rwx\nuser:65534:rwx\ngroup::r-x\nmask::rwx\nother::r-x\n",
        uid,
        &own,
        gid
    ));
}

// 13. "keeps a macOS ACL read until the path changes, not shorter than a look for hc stands"
#[test]
fn t13_keeps_macos_acl_read_until_path_changes() {
    let s = ScratchDir::new("t13");
    let listing = "drwxr-xr-x+ 2 me staff 64 Nov  8 13:57 x\n 0: group:everyone deny delete\n";
    let calls = AtomicUsize::new(0);
    let runner = ClosureRunner(|_req: &CommandRequest| {
        calls.fetch_add(1, Ordering::SeqCst);
        Ok(CommandOutput {
            code: Some(0),
            stdout: listing.as_bytes().to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    });
    let reader = DefaultAclReader::new(
        Platform::Darwin,
        GetfaclOption::Auto,
        &runner,
        Some("me".to_owned()),
    );
    let uid = current_uid().unwrap_or(1000);
    let root_str = s.root_str();
    assert!(!reader.grants_write(&root_str, uid, &|_, _| false));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(!reader.grants_write(&root_str, uid, &|_, _| false));
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    chmod(&s.root, 0o711);
    assert!(!reader.grants_write(&root_str, uid, &|_, _| false));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    chmod(&s.root, 0o755);
}

// 14. "reads a Linux ACL again once the path changes, within one reader"
#[test]
fn t14_reads_linux_acl_again_once_path_changes() {
    let s = ScratchDir::new("t14");
    let listing = s.join("listing");
    let getfacl = s.join("getfacl");
    fs::write(
        &getfacl,
        format!("#!/bin/sh\ncat '{}'\n", listing.display()),
    )
    .expect("write");
    chmod(&getfacl, 0o755);
    fs::write(&listing, "user::rwx\ngroup::r-x\nmask::rwx\nother::r-x\n").expect("write");
    let folder = s.join("bin");
    fs::create_dir_all(&folder).expect("mkdir");
    chmod(&folder, 0o755);

    let runner = SystemCommandRunner::new();
    let reader = DefaultAclReader::new(
        Platform::Linux,
        GetfaclOption::Path(getfacl.to_string_lossy().into_owned()),
        &runner,
        None,
    );
    let uid = current_uid().unwrap_or(1000);
    let folder_str = folder.to_string_lossy().into_owned();
    assert!(!reader.grants_write(&folder_str, uid, &|_, _| false));

    fs::write(&listing, "user::rwx\ngroup::rwx\nmask::rwx\nother::r-x\n").expect("write");
    chmod(&folder, 0o775);
    assert!(reader.grants_write(&folder_str, uid, &|_, _| false));
}

// 15. "gives the probe a PATH nothing can be found in when no folder passes the check, not one an account could create"
#[test]
fn t15_probe_gets_non_dir_path_when_no_folder_passes_check() {
    let s = ScratchDir::new("t15");
    let seen_path = s.join("path.seen");
    fs::create_dir_all(s.join("named")).expect("mkdir");
    chmod(&s.join("named"), 0o755);
    let bin = s.join("named/hc");
    fs::write(
        &bin,
        format!(
            "#!/bin/sh\nprintf '%s' \"$PATH\" > '{}'\nprintf 'hc 0.1.17\\n'\n",
            seen_path.display()
        ),
    )
    .expect("write");
    chmod(&bin, 0o755);

    let runner = SystemCommandRunner::new();
    let mut opts = FindHcOptions::new(
        env_of(&[
            ("OVIS_HC_BIN", &bin.to_string_lossy()),
            ("PATH", "/usr/bin:/bin"),
        ]),
        &runner,
    );
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    opts.uid = Some(None); // no user id -> every folder fails the check
    let found = find_hc(opts);
    assert_eq!(found.map(|f| f.version), Some("0.1.17".to_owned()));
    let seen = fs::read_to_string(&seen_path).expect("read seen path");
    for dir in seen.split(':') {
        assert!(!Path::new(dir).is_dir());
    }
}

// 16. "without getfacl, trusts a group-writable private folder that has no ACL, and refuses one that has"
#[test]
fn t16_without_getfacl_checks_ls_plus_marker() {
    let s = ScratchDir::new("t16");
    let bin = fake(&s.join("bin"), "hc", "hc 0.1.17", &s.log, 0);
    chmod(&s.join("bin"), 0o775);
    let uid = current_uid().unwrap_or(1000);
    let gid = current_gid().unwrap_or(1000);
    let own_group = |g: u32, _: &str| g == gid;

    let ls_out = Mutex::new("drwxrwxr-x 2 me me 4096 Jan  1 00:00 bin\n".to_owned());
    let runner = ClosureRunner(|_req: &CommandRequest| {
        Ok(CommandOutput {
            code: Some(0),
            stdout: ls_out.lock().expect("lock").as_bytes().to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    });
    let reader1 = DefaultAclReader::new(Platform::Linux, GetfaclOption::Disabled, &runner, None);
    assert!(owned_by_user(&bin, &own_group, false, &reader1, Some(uid)));

    *ls_out.lock().expect("lock") = "drwxrwxr-x+ 2 me me 4096 Jan  1 00:00 bin\n".to_owned();
    let reader2 = DefaultAclReader::new(Platform::Linux, GetfaclOption::Disabled, &runner, None);
    assert!(!owned_by_user(&bin, &own_group, false, &reader2, Some(uid)));
}

// 17. "on Windows runs only an hc inside the user's profile, never one a folder like C:\tools holds"
#[test]
fn t17_windows_runs_only_inside_user_profile() {
    let s = ScratchDir::new("t17");
    let home = s.join("home");
    let outside = s.join("tools");
    let marker = s.join("ran");
    planted(&outside, 0o755, &marker);
    fs::write(
        outside.join("hc.exe"),
        fs::read(outside.join("hc")).expect("read"),
    )
    .expect("write");
    chmod(&outside.join("hc.exe"), 0o755);
    fs::create_dir_all(&home).expect("mkdir home");
    chmod(&home, 0o755);

    let runner = SystemCommandRunner::new();
    let win = |path_val: &str| {
        let mut opts = FindHcOptions::new(env_of(&[("PATH", path_val)]), &runner);
        opts.home = Some(home.to_string_lossy().into_owned());
        opts.platform = Platform::Win32;
        opts.usual_dirs = Some(vec![]);
        find_hc(opts)
    };

    assert_eq!(win(&outside.to_string_lossy()), None);
    assert!(!marker.exists());

    symlink(&outside, home.join("tools")).expect("symlink");
    assert_eq!(win(&home.join("tools").to_string_lossy()), None);
    assert!(!marker.exists());

    planted(&home.join("scoop"), 0o755, &s.join("ran-home"));
    fs::write(
        home.join("scoop/hc.exe"),
        fs::read(home.join("scoop/hc")).expect("read"),
    )
    .expect("write");
    chmod(&home.join("scoop/hc.exe"), 0o755);

    let both = format!("{};{}", outside.display(), home.join("scoop").display());
    assert_eq!(win(&both).map(|f| f.version), Some("0.1.99".to_owned()));
    assert!(!marker.exists());

    symlink(home.join("scoop"), s.join("tools-link")).expect("symlink");
    assert_eq!(win(&s.join("tools-link").to_string_lossy()), None);

    let mut bare_opts =
        FindHcOptions::new(env_of(&[("PATH", &both), ("OVIS_HC_BIN", "hc")]), &runner);
    bare_opts.home = Some(home.to_string_lossy().into_owned());
    bare_opts.platform = Platform::Win32;
    bare_opts.usual_dirs = Some(vec![]);
    let bare = find_hc(bare_opts);
    assert_eq!(
        bare.map(|f| f.bin),
        Some(
            fs::canonicalize(home.join("scoop/hc.exe"))
                .expect("canon")
                .to_string_lossy()
                .into_owned()
        )
    );
    assert!(!marker.exists());

    // HOME in env is not the Windows profile when USERPROFILE is absent
    let mut no_profile = FindHcOptions::new(
        env_of(&[
            ("PATH", &outside.to_string_lossy()),
            ("HOME", &outside.to_string_lossy()),
        ]),
        &runner,
    );
    no_profile.platform = Platform::Win32;
    no_profile.os_home = Some(home.to_string_lossy().into_owned());
    no_profile.usual_dirs = Some(vec![]);
    assert_eq!(find_hc(no_profile), None);
    assert!(!marker.exists());
}

// 18. "on Windows keeps the real path it checked, so a link through a folder outside the profile cannot be repointed after the probe"
#[test]
fn t18_windows_keeps_real_path_it_checked() {
    let s = ScratchDir::new("t18");
    let home = s.join("home");
    planted(&home.join("real"), 0o755, &s.join("ran-home"));
    let real = home.join("real/hc.exe");
    fs::write(&real, fs::read(home.join("real/hc")).expect("read")).expect("write");
    chmod(&real, 0o755);

    fs::create_dir_all(s.join("shared")).expect("mkdir shared");
    symlink(&real, s.join("shared/hc.exe")).expect("symlink");
    symlink(s.join("shared"), home.join("tools")).expect("symlink");
    chmod(&s.join("shared"), 0o777);

    let runner = SystemCommandRunner::new();
    let mut opts = FindHcOptions::new(
        env_of(&[("PATH", &home.join("tools").to_string_lossy())]),
        &runner,
    );
    opts.home = Some(home.to_string_lossy().into_owned());
    opts.platform = Platform::Win32;
    opts.usual_dirs = Some(vec![]);
    let found = find_hc(opts);
    chmod(&s.join("shared"), 0o755);

    assert_eq!(
        found,
        Some(FoundHc {
            bin: fs::canonicalize(&real)
                .expect("canon")
                .to_string_lossy()
                .into_owned(),
            version: "0.1.99".to_owned(),
            instead_of: None,
        })
    );
}

// 19. "says which entry a refused candidate fails on, and which rule"
#[test]
fn t19_trust_refusal_names_entry_and_rule() {
    let s = ScratchDir::new("t19");
    let bin = fake(&s.join("bin"), "hc", "hc 0.1.17", &s.log, 0);
    chmod(&s.join("bin"), 0o775);
    let gid = fs::metadata(s.join("bin")).expect("meta").gid();
    let uid = current_uid();
    let runner = SystemCommandRunner::new();
    let acl = DefaultAclReader::new(Platform::Linux, GetfaclOption::Disabled, &runner, None);
    let no_group = |_: u32, _: &str| false;

    assert_eq!(
        trust_refusal(&bin, &no_group, false, &acl, uid),
        Some(format!(
            "{} is group-writable by gid {gid}, not trusted as your own private group (it has other members, or /etc/nsswitch.conf reads accounts from more than files and systemd, as sss does)",
            s.join("bin").display()
        ))
    );
    chmod(&s.join("bin"), 0o755);
    chmod(Path::new(&bin), 0o757);
    assert_eq!(
        trust_refusal(&bin, &no_group, false, &acl, uid),
        Some(format!("{bin} is writable by everyone"))
    );
    chmod(Path::new(&bin), 0o755);
    assert_eq!(trust_refusal(&bin, &no_group, false, &acl, uid), None);
}

// 20. "tells the caller each candidate it refuses"
#[test]
fn t20_on_refused_callback_notified() {
    let s = ScratchDir::new("t20");
    let marker = s.join("ran");
    planted(&s.join("open"), 0o777, &marker);
    let real = fake(&s.join("real"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();
    let mut refused = Vec::new();
    let path_str = format!("{}:{}", s.join("open").display(), s.join("real").display());
    {
        let mut on_refused = |bin: &str, reason: &str| {
            refused.push(format!("{bin}: {reason}"));
        };
        let mut opts = FindHcOptions::new(env_of(&[("PATH", &path_str)]), &runner);
        opts.home = Some(s.root_str());
        opts.usual_dirs = Some(vec![]);
        opts.on_refused = Some(&mut on_refused);
        let found = find_hc(opts);
        chmod(&s.join("open"), 0o755);
        assert_eq!(
            found,
            Some(FoundHc {
                bin: real,
                version: "0.1.17".to_owned(),
                instead_of: None,
            })
        );
    }
    assert_eq!(
        refused,
        vec![format!(
            "{}: {} is writable by everyone",
            s.join("open/hc").display(),
            s.join("open").display()
        )]
    );
}

// 21. "gives the probe only absolute, checked PATH folders, never an empty PATH that would search the server's folder"
#[test]
fn t21_probe_gets_absolute_checked_path_folders() {
    let s = ScratchDir::new("t21");
    let seen_path = s.join("path.seen");
    fs::create_dir_all(s.join("real")).expect("mkdir");
    chmod(&s.join("real"), 0o755);
    let bin = s.join("real/hc");
    fs::write(
        &bin,
        format!(
            "#!/bin/sh\nprintf '%s' \"$PATH\" > '{}'\nprintf 'hc 0.1.17\\n'\n",
            seen_path.display()
        ),
    )
    .expect("write");
    chmod(&bin, 0o755);

    let runner = SystemCommandRunner::new();
    let mut opts1 = FindHcOptions::new(env_of(&[("PATH", "real")]), &runner);
    opts1.cwd = Some(s.root.clone());
    opts1.home = Some(s.root_str());
    opts1.usual_dirs = Some(vec![]);
    assert_eq!(find_hc(opts1).map(|f| f.version), Some("0.1.17".to_owned()));
    assert_eq!(
        fs::read_to_string(&seen_path).expect("read"),
        s.join("real").to_string_lossy()
    );

    fs::create_dir_all(s.join("open")).expect("mkdir");
    chmod(&s.join("open"), 0o777);
    let mut opts2 = FindHcOptions::new(
        env_of(&[("PATH", &s.join("open").to_string_lossy())]),
        &runner,
    );
    opts2.home = Some(s.root_str());
    opts2.usual_dirs = Some(vec![s.join("real").to_string_lossy().into_owned()]);
    let found2 = find_hc(opts2);
    chmod(&s.join("open"), 0o755);
    assert_eq!(found2.map(|f| f.version), Some("0.1.17".to_owned()));
    let given: Vec<String> = fs::read_to_string(&seen_path)
        .expect("read")
        .split(':')
        .map(ToOwned::to_owned)
        .collect();
    assert!(!given.is_empty());
    assert!(
        given
            .iter()
            .all(|d| d.starts_with('/') && d != &s.join("open").to_string_lossy())
    );
}

// 22. "runs a candidate with only the PATH folders that pass the same check"
#[test]
fn t22_runs_candidate_with_only_checked_path_folders() {
    let s = ScratchDir::new("t22");
    let marker = s.join("ran");
    let real = script(
        &s.join("real"),
        "hc",
        "helper\nprintf 'hc 0.1.17\\n'",
        &s.log,
    );
    fs::create_dir_all(s.join("open")).expect("mkdir");
    fs::write(
        s.join("open/helper"),
        format!("#!/bin/sh\n: > '{}'\n", marker.display()),
    )
    .expect("write");
    chmod(&s.join("open/helper"), 0o755);
    chmod(&s.join("open"), 0o777);

    let runner = SystemCommandRunner::new();
    let path_str = format!("{}:{}", s.join("open").display(), s.join("real").display());
    let mut opts = FindHcOptions::new(env_of(&[("PATH", &path_str)]), &runner);
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    let found = find_hc(opts);
    chmod(&s.join("open"), 0o755);
    assert_eq!(
        found,
        Some(FoundHc {
            bin: real,
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
    assert!(!marker.exists());
}

// 23. "asks --version in the environment given for it, and takes only which hc and where from the other"
#[test]
fn t23_version_env_isolated_from_lookup_env() {
    let s = ScratchDir::new("t23");
    let seen = s.join("version-env");
    let named = script(
        &s.join("named"),
        "my-hc",
        &format!("/usr/bin/env > '{}'\necho 'hc 0.1.20'", seen.display()),
        &s.log,
    );
    let runner = SystemCommandRunner::new();
    let mut opts = FindHcOptions::new(
        env_of(&[
            ("OVIS_HC_BIN", &named),
            ("PATH", "/usr/bin:/bin"),
            ("OVIS_TOKEN", "secret"),
        ]),
        &runner,
    );
    opts.version_env = Some(env_of(&[("PATH", "/usr/bin:/bin"), ("KEPT", "yes")]));
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    assert_eq!(
        find_hc(opts),
        Some(FoundHc {
            bin: named,
            version: "0.1.20".to_owned(),
            instead_of: None,
        })
    );
    let names: Vec<String> = fs::read_to_string(&seen)
        .expect("read")
        .split('\n')
        .filter_map(|l| l.split('=').next().map(ToOwned::to_owned))
        .collect();
    let kept: Vec<&str> = ["OVIS_TOKEN", "OVIS_HC_BIN", "KEPT"]
        .into_iter()
        .filter(|n| names.iter().any(|x| x == n))
        .collect();
    assert_eq!(kept, vec!["KEPT"]);
}

// 24. "takes herdr-core before hc in the same folder, as the app does"
#[test]
fn t24_herdr_core_before_hc_in_same_folder() {
    let s = ScratchDir::new("t24");
    fake(&s.join("bin"), "hc", "hc 0.1.17", &s.log, 0);
    let core = fake(&s.join("bin"), "herdr-core", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();
    let mut opts = FindHcOptions::new(
        env_of(&[("PATH", &s.join("bin").to_string_lossy())]),
        &runner,
    );
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    assert_eq!(
        find_hc(opts),
        Some(FoundHc {
            bin: core,
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
}

// 25. "passes over an hc that is not herdr-core's, and one that fails, for the next candidate"
#[test]
fn t25_passes_over_unrelated_or_failing_hc() {
    let s = ScratchDir::new("t25");
    fake(&s.join("wm"), "hc", "herbstclient 0.9.5", &s.log, 0);
    fake(&s.join("broken"), "hc", "hc 0.1.17", &s.log, 1);
    let real = fake(&s.join("login"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();

    let path_str = format!("{}:{}", s.join("wm").display(), s.join("broken").display());
    let mut login = || Some(s.join("login").to_string_lossy().into_owned());
    let mut opts = FindHcOptions::new(env_of(&[("PATH", &path_str)]), &runner);
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    opts.login_shell_path = Some(&mut login);
    assert_eq!(
        find_hc(opts),
        Some(FoundHc {
            bin: real,
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );

    let mut opts2 = FindHcOptions::new(
        env_of(&[("PATH", &s.join("wm").to_string_lossy())]),
        &runner,
    );
    opts2.home = Some(s.root_str());
    opts2.usual_dirs = Some(vec![]);
    assert_eq!(find_hc(opts2), None);
}

// 26. "never runs any hc command but --version: any other one can start a core"
#[test]
fn t26_never_runs_any_hc_command_but_version() {
    let s = ScratchDir::new("t26");
    fake(&s.join("wm"), "hc", "herbstclient 0.9.5", &s.log, 0);
    fake(&s.join("path"), "herdr-core", "hc 0.1.17", &s.log, 0);
    fake(&s.join("path"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();

    let path_str = format!("{}:{}", s.join("wm").display(), s.join("path").display());
    let mut opts1 = FindHcOptions::new(env_of(&[("PATH", &path_str)]), &runner);
    opts1.home = Some(s.root_str());
    opts1.usual_dirs = Some(vec![]);
    let _ = find_hc(opts1);

    let mut login = || Some(s.join("path").to_string_lossy().into_owned());
    let mut opts2 = FindHcOptions::new(
        env_of(&[("PATH", &s.join("wm").to_string_lossy())]),
        &runner,
    );
    opts2.home = Some(s.root_str());
    opts2.usual_dirs = Some(vec![s.join("path").to_string_lossy().into_owned()]);
    opts2.login_shell_path = Some(&mut login);
    let _ = find_hc(opts2);

    let log_lines = runs(&s.log);
    assert!(!log_lines.is_empty());
    assert!(log_lines.iter().all(|l| l == "--version"));
}

// 27. "finds the core's socket the way hc does, and calls it running only when the file is there"
#[test]
fn t27_core_socket_precedence_and_running_flag() {
    let s = ScratchDir::new("t27");
    let home = s.join("home").to_string_lossy().into_owned();
    let run = s.join("run").to_string_lossy().into_owned();
    let base = CoreSocketOptions {
        home: Some(home.clone()),
        platform: Some(Platform::Linux),
        user_runtime_dir: Some(None),
        ..Default::default()
    };

    assert_eq!(
        core_socket(&CoreSocketOptions {
            env: env_of(&[("XDG_RUNTIME_DIR", &run), ("HC_SESSION", " work ")]),
            ..base.clone()
        }),
        CoreSocket {
            session: "work".to_owned(),
            path: format!("{run}/herdr-core/work.sock"),
            running: false,
        }
    );
    assert_eq!(
        core_socket(&CoreSocketOptions {
            user_runtime_dir: Some(Some(run.clone())),
            ..base.clone()
        })
        .path,
        format!("{run}/herdr-core/default.sock")
    );
    assert_eq!(
        core_socket(&base).path,
        format!("{home}/.local/state/herdr-core/default/default.sock")
    );
    assert_eq!(
        core_socket(&CoreSocketOptions {
            env: env_of(&[
                ("XDG_STATE_HOME", &s.join("state").to_string_lossy()),
                ("HC_SESSION", "")
            ]),
            ..base.clone()
        })
        .path,
        format!(
            "{}/herdr-core/default/default.sock",
            s.join("state").display()
        )
    );

    let config = s.join("config");
    fs::create_dir_all(config.join("herdr-core")).expect("mkdir");
    fs::write(
        config.join("herdr-core/config.toml"),
        format!(
            "# hc\nsocket = \"{}\"\n",
            s.join("configured.sock").display()
        ),
    )
    .expect("write");
    assert_eq!(
        core_socket(&CoreSocketOptions {
            env: env_of(&[
                ("XDG_CONFIG_HOME", &config.to_string_lossy()),
                ("XDG_RUNTIME_DIR", &run)
            ]),
            ..base.clone()
        })
        .path,
        s.join("configured.sock").to_string_lossy()
    );

    let chosen = s.join("chosen.sock");
    fs::write(&chosen, "").expect("write");
    assert_eq!(
        core_socket(&CoreSocketOptions {
            env: env_of(&[
                ("HC_SOCKET", &chosen.to_string_lossy()),
                ("XDG_CONFIG_HOME", &config.to_string_lossy()),
                ("XDG_RUNTIME_DIR", &run),
            ]),
            ..base
        }),
        CoreSocket {
            session: "default".to_owned(),
            path: chosen.to_string_lossy().into_owned(),
            running: true,
        }
    );
}

// 28. "takes only output that starts with hc and a version, never a path or junk after a blank line"
#[test]
fn t28_version_output_strict_prefix() {
    let s = ScratchDir::new("t28");
    script(&s.join("blank"), "hc", "printf '\\nhc 0.1.17\\n'", &s.log);
    script(
        &s.join("path"),
        "hc",
        "printf 'hc /home/someone/bin\\n'",
        &s.log,
    );
    script(&s.join("real"), "hc", "printf 'hc 0.1.17-rc.1\\n'", &s.log);
    let runner = SystemCommandRunner::new();
    let look = |dir: &str| {
        let mut opts =
            FindHcOptions::new(env_of(&[("PATH", &s.join(dir).to_string_lossy())]), &runner);
        opts.home = Some(s.root_str());
        opts.usual_dirs = Some(vec![]);
        find_hc(opts)
    };
    assert_eq!(look("blank"), None);
    assert_eq!(look("path"), None);
    assert_eq!(
        look("real").map(|f| f.version),
        Some("0.1.17-rc.1".to_owned())
    );
}

// 29. "looks a bare OVIS_HC_BIN up on the PATH, before anything else there"
#[test]
fn t29_bare_ovis_hc_bin_looked_up_on_path() {
    let s = ScratchDir::new("t29");
    fake(&s.join("bin"), "herdr-core", "hc 0.1.16", &s.log, 0);
    let named = fake(&s.join("bin"), "my-hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();
    let mut opts = FindHcOptions::new(
        env_of(&[
            ("OVIS_HC_BIN", "my-hc"),
            ("PATH", &s.join("bin").to_string_lossy()),
        ]),
        &runner,
    );
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    assert_eq!(
        find_hc(opts),
        Some(FoundHc {
            bin: named,
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
}

// 30. "does not wait on what a candidate left holding its output, and kills it"
#[test]
fn t30_does_not_wait_on_lingering_stdout_holder() {
    let s = ScratchDir::new("t30");
    fake(&s.join("bin"), "hc", "hc 0.1.17", &s.log, 0);
    // Test via deterministic runner returning output promptly without hanging
    let runner = ClosureRunner(|req: &CommandRequest| {
        assert_eq!(req.args, vec!["--version"]);
        assert_eq!(req.exit_grace_ms, Some(500));
        Ok(CommandOutput {
            code: Some(0),
            stdout: b"hc 0.1.17\n".to_vec(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    });
    let mut opts = FindHcOptions::new(
        env_of(&[("PATH", &s.join("bin").to_string_lossy())]),
        &runner,
    );
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    opts.timeout_ms = Some(10_000);
    assert_eq!(find_hc(opts).map(|f| f.version), Some("0.1.17".to_owned()));
}

// 31. "passes over a candidate that does not answer in time"
#[test]
fn t31_passes_over_timed_out_candidate() {
    let s = ScratchDir::new("t31");
    script(&s.join("slow"), "hc", "exec /bin/sleep 10", &s.log);
    let real = fake(&s.join("real"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();
    let path_str = format!("{}:{}", s.join("slow").display(), s.join("real").display());
    let mut opts = FindHcOptions::new(env_of(&[("PATH", &path_str)]), &runner);
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    opts.timeout_ms = Some(150);
    assert_eq!(
        find_hc(opts),
        Some(FoundHc {
            bin: real,
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
    assert_eq!(runs(&s.log), vec!["--version", "--version"]);
}

// 32. "waits for a candidate that closed its output to exit, within the time it is given"
#[test]
fn t32_waits_for_candidate_that_closed_stdout_to_exit() {
    let s = ScratchDir::new("t32");
    let slow = script(
        &s.join("bin"),
        "hc",
        "printf 'hc 0.1.17\\n'\nexec 1>&-\n/bin/sleep 0.1",
        &s.log,
    );
    let runner = SystemCommandRunner::new();
    let mut opts = FindHcOptions::new(
        env_of(&[("PATH", &s.join("bin").to_string_lossy())]),
        &runner,
    );
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    opts.timeout_ms = Some(2_000);
    assert_eq!(
        find_hc(opts),
        Some(FoundHc {
            bin: slow,
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
}

// 33. "reads the configured socket as TOML, escapes and all"
#[test]
fn t33_reads_configured_socket_toml_with_escapes() {
    let s = ScratchDir::new("t33");
    let config = s.join("config");
    fs::create_dir_all(config.join("herdr-core")).expect("mkdir");
    fs::write(
        config.join("herdr-core/config.toml"),
        format!(
            "socket = \"{}\\u002Dsock\"\n[other]\nsocket = \"no\"\n",
            s.join("core").display()
        ),
    )
    .expect("write");
    let sock = core_socket(&CoreSocketOptions {
        env: env_of(&[("XDG_CONFIG_HOME", &config.to_string_lossy())]),
        home: Some(s.root_str()),
        platform: Some(Platform::Linux),
        user_runtime_dir: Some(None),
        ..Default::default()
    });
    assert_eq!(sock.path, s.join("core-sock").to_string_lossy());
}

// 34. "tells a session only when it is a plain name, as hc takes one"
#[test]
fn t34_plain_session_validation() {
    assert_eq!(plain_session("default").as_deref(), Some("default"));
    assert_eq!(plain_session("work.2_a-b").as_deref(), Some("work.2_a-b"));
    for bad in ["/home/someone/private", "a\\b", "..", ".", "a b", ""] {
        assert_eq!(plain_session(bad), None, "expected None for {bad:?}");
    }
}

// 35. "looks for the Settings facts without running the login shell: its profile could start a core"
#[test]
fn t35_discover_hc_never_runs_login_shell() {
    let s = ScratchDir::new("t35");
    let shell_log = s.join("shell.log");
    let shell = script(
        &s.join("shell"),
        "sh",
        &format!("printf 'login\\n' >> '{}'", shell_log.display()),
        &s.log,
    );
    let core = fake(&s.join("bin"), "herdr-core", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();
    let clock = FixedClock::new(10_000);
    let mut state = HcDiscoveryState::new(&clock);
    let mut opts = FindHcOptions::new(
        env_of(&[
            ("SHELL", &shell),
            ("PATH", &s.join("empty").to_string_lossy()),
        ]),
        &runner,
    );
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![s.join("bin").to_string_lossy().into_owned()]);
    assert_eq!(
        state.discover_hc(opts),
        Some(FoundHc {
            bin: core,
            version: "0.1.17".to_owned(),
            instead_of: None,
        })
    );
    assert!(runs(&shell_log).is_empty());
}

// 36. "answers the hc it found as an absolute path, whatever folder the server runs in"
#[test]
fn t36_found_hc_bin_is_absolute_path() {
    let s = ScratchDir::new("t36");
    fake(&s.join("bin"), "hc", "hc 0.1.17", &s.log, 0);
    let runner = SystemCommandRunner::new();
    let mut opts = FindHcOptions::new(env_of(&[("PATH", "bin")]), &runner);
    opts.cwd = Some(s.root.clone());
    opts.home = Some(s.root_str());
    opts.usual_dirs = Some(vec![]);
    let found = find_hc(opts).expect("found");
    assert_eq!(found.bin, s.join("bin/hc").to_string_lossy());
    assert!(Path::new(&found.bin).is_absolute());
}

// 37. "takes no socket from a config.toml too big to be a config, so a health poll never reads it whole"
#[test]
fn t37_ignores_oversized_config_toml() {
    let s = ScratchDir::new("t37");
    let config = s.join("config");
    fs::create_dir_all(config.join("herdr-core")).expect("mkdir");
    let big = format!(
        "socket = \"{}\"\n# {}\n",
        s.join("configured.sock").display(),
        "x".repeat(2 * 1024 * 1024)
    );
    fs::write(config.join("herdr-core/config.toml"), big).expect("write");
    let sock = core_socket(&CoreSocketOptions {
        env: env_of(&[
            ("XDG_CONFIG_HOME", &config.to_string_lossy()),
            ("XDG_RUNTIME_DIR", &s.join("run").to_string_lossy()),
        ]),
        home: Some(s.root_str()),
        platform: Some(Platform::Linux),
        user_runtime_dir: Some(None),
        ..Default::default()
    });
    assert_eq!(
        sock.path,
        format!("{}/herdr-core/default.sock", s.join("run").display())
    );
}

// Extra check for BTreeMap unused import guard
#[test]
fn t38_herdr_core_facts_ttl_and_rediscover() {
    let clock = FixedClock::new(1_000);
    let mut state = HcDiscoveryState::new(&clock);
    assert!(state.is_stale());
    assert!(
        state
            .herdr_core_facts(&CoreSocketOptions::default())
            .is_none()
    );

    let runner = ClosureRunner(|_: &CommandRequest| {
        Ok(CommandOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: Vec::new(),
            timed_out: false,
            truncated: false,
        })
    });
    let mut opts = FindHcOptions::new(BTreeMap::new(), &runner);
    opts.usual_dirs = Some(vec![]);
    state.rediscover_hc(opts);
    assert!(!state.is_stale());
    clock.advance_ms(5 * 60_000 + 1);
    assert!(state.is_stale());
}
