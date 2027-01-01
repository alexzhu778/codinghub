use std::fs;
use std::os::unix::fs::{symlink, PermissionsExt};
use std::os::unix::net::UnixListener;
use std::sync::{Arc, Mutex};

use ovis_approvals_codex::{
    launch_folder, private_chain, private_folder, server_socket, CodexCallbacks, CodexServers,
    CodexServersOptions, FolderStat,
};
use ovis_approvals_hub::{ApprovalHub, HubOptions};
use sha2::{Digest, Sha256};

fn sha256_hex(s: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let digest = Sha256::digest(s.as_bytes());
    let mut out = String::with_capacity(64);
    for b in digest {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

#[derive(Default)]
struct WarningCollector {
    versions: Mutex<Vec<String>>,
}

impl CodexCallbacks for WarningCollector {
    fn on_outside_version(&self, version: &str, _message: &str) {
        self.versions.lock().expect("lock").push(version.to_owned());
    }
}

#[test]
fn private_chain_enforces_ownership_and_sticky_rules() {
    let mine = Some(1000u32);
    assert!(private_chain(
        &[
            FolderStat {
                uid: 0,
                mode: 0o755
            },
            FolderStat {
                uid: 0,
                mode: 0o1777
            }
        ],
        mine
    ));
    assert!(private_chain(
        &[
            FolderStat {
                uid: 0,
                mode: 0o755
            },
            FolderStat {
                uid: 1000,
                mode: 0o755
            }
        ],
        mine
    ));
    for mode in [0o777, 0o775, 0o770] {
        assert!(!private_chain(
            &[
                FolderStat {
                    uid: 0,
                    mode: 0o755
                },
                FolderStat { uid: 1000, mode }
            ],
            mine
        ));
        assert!(private_chain(
            &[
                FolderStat {
                    uid: 0,
                    mode: 0o755
                },
                FolderStat {
                    uid: 1000,
                    mode: mode | 0o1000
                }
            ],
            mine
        ));
    }
    // 0700 shields writable children
    assert!(private_chain(
        &[
            FolderStat {
                uid: 0,
                mode: 0o755
            },
            FolderStat {
                uid: 1000,
                mode: 0o700
            },
            FolderStat {
                uid: 1000,
                mode: 0o777
            }
        ],
        mine
    ));
    // Another account's folder or writable folder above a private one
    assert!(!private_chain(
        &[
            FolderStat {
                uid: 0,
                mode: 0o755
            },
            FolderStat {
                uid: 1001,
                mode: 0o755
            },
            FolderStat {
                uid: 1000,
                mode: 0o700
            }
        ],
        mine
    ));
    assert!(!private_chain(
        &[
            FolderStat {
                uid: 0,
                mode: 0o755
            },
            FolderStat {
                uid: 1000,
                mode: 0o777
            },
            FolderStat {
                uid: 1000,
                mode: 0o700
            }
        ],
        mine
    ));
}

#[test]
fn private_folder_resolves_symlinks_and_rejects_missing() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod dir");
    let real = dir.path().join("real");
    fs::create_dir(&real).expect("mkdir");
    fs::set_permissions(&real, fs::Permissions::from_mode(0o700)).expect("chmod");
    let link = dir.path().join("link");
    symlink(&real, &link).expect("symlink");

    assert_eq!(
        private_folder(&link),
        Some(fs::canonicalize(&real).expect("canon"))
    );
    assert_eq!(private_folder(&dir.path().join("none")), None);
}

#[test]
fn server_socket_validates_direct_socket_and_rendezvous_symlink() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod dir");
    let own_sock = dir.path().join("own.sock");
    let _l1 = UnixListener::bind(&own_sock).expect("bind own");
    assert!(server_socket(&own_sock));

    let rendezvous = dir.path().join("r");
    fs::create_dir(&rendezvous).expect("mkdir r");
    fs::set_permissions(&rendezvous, fs::Permissions::from_mode(0o700)).expect("chmod r");
    let link = dir.path().join("codex.sock");
    let target = rendezvous.join(sha256_hex(link.to_str().expect("utf8")));
    let _l2 = UnixListener::bind(&target).expect("bind target");
    symlink(&target, &link).expect("symlink target");
    assert!(server_socket(&link));

    // Misnamed target rejected
    let open = dir.path().join("open");
    fs::create_dir(&open).expect("mkdir open");
    fs::set_permissions(&open, fs::Permissions::from_mode(0o700)).expect("chmod open");
    let elsewhere = dir.path().join("elsewhere.sock");
    let misnamed = open.join("someone-else");
    let _l3 = UnixListener::bind(&misnamed).expect("bind misnamed");
    symlink(&misnamed, &elsewhere).expect("symlink misnamed");
    assert!(!server_socket(&elsewhere));

    // World-writable rendezvous folder rejected
    let shared = dir.path().join("shared.sock");
    let shared_target = open.join(sha256_hex(shared.to_str().expect("utf8")));
    let _l4 = UnixListener::bind(&shared_target).expect("bind shared");
    symlink(&shared_target, &shared).expect("symlink shared");
    fs::set_permissions(&open, fs::Permissions::from_mode(0o777)).expect("chmod 777");
    assert!(!server_socket(&shared));

    // Regular file and missing path rejected
    let file_sock = dir.path().join("file.sock");
    fs::write(&file_sock, "").expect("write file");
    assert!(!server_socket(&file_sock));
    assert!(!server_socket(&dir.path().join("none.sock")));
}

#[test]
fn codex_servers_launch_abandon_and_warning_dedupe() {
    let dir = tempfile::tempdir().expect("tempdir");
    fs::set_permissions(dir.path(), fs::Permissions::from_mode(0o700)).expect("chmod dir");
    let tmp = dir.path().join("tmp");
    fs::create_dir(&tmp).expect("mkdir tmp");
    fs::set_permissions(&tmp, fs::Permissions::from_mode(0o700)).expect("chmod tmp");

    let collector = Arc::new(WarningCollector::default());
    let mut hub = ApprovalHub::new(dir.path().join("h"), vec![], HubOptions::default());
    let mut servers = CodexServers::new(CodexServersOptions {
        tmp: Some(tmp.clone()),
        callbacks: collector.clone(),
        ..CodexServersOptions::default()
    });

    let model_args = vec!["--model".to_owned(), "m".to_owned()];
    assert!(servers
        .launch("w1:p1", Some(&model_args), Some("0.168.1"), &mut hub)
        .is_none());
    assert!(servers
        .launch("w1:p1", Some(&model_args), Some("0.175.1"), &mut hub)
        .is_none());
    assert!(servers
        .launch(
            "w1:p1",
            Some(&model_args),
            Some("0.175.1-alpha.1"),
            &mut hub
        )
        .is_none());
    assert_eq!(
        *collector.versions.lock().expect("lock"),
        vec!["0.168.1".to_owned(), "0.175.1".to_owned()]
    );

    assert!(servers
        .launch(
            "w1:p1",
            Some(&["resume".to_owned(), "x".to_owned()][..]),
            Some("0.171.0"),
            &mut hub
        )
        .is_none());
    assert!(servers
        .launch("w1:p1", Some(&model_args), None, &mut hub)
        .is_none());

    let first = servers
        .launch("w1:p1", Some(&model_args), Some("0.171.0"), &mut hub)
        .expect("first launch");
    assert_eq!(
        fs::metadata(&first).expect("meta").permissions().mode() & 0o777,
        0o700
    );
    let first_dir = first.parent().expect("parent");
    assert!(launch_folder(first_dir));
    assert!(fs::read_to_string(&first)
        .expect("read script")
        .contains("codex --remote \"unix://$socket\" '--model' 'm'"));

    let second = servers
        .launch("w1:p1", Some(&model_args), Some("0.171.0"), &mut hub)
        .expect("second launch");
    servers.abandon("w1:p1", &first, &mut hub);
    assert!(!first_dir.exists());
    assert!(second.exists());
    assert!(servers.serves_commands("w1:p1"));

    // Non-launch folder is not deleted by abandon
    let not_launch = tmp.join("not-a-launch");
    fs::create_dir(&not_launch).expect("mkdir not_launch");
    servers.abandon("w1:p1", &not_launch.join("launch"), &mut hub);
    assert!(not_launch.exists());

    servers.abandon("w1:p1", &second, &mut hub);
    assert!(!second.parent().expect("parent").exists());
    assert!(!servers.serves_commands("w1:p1"));

    servers.stop(&mut hub);
    assert!(servers
        .launch("w1:p1", Some(&model_args), Some("0.171.0"), &mut hub)
        .is_none());
}
