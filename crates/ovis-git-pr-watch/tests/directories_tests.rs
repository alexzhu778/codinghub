//! Comprehensive boundary and behavior tests for `directories` (Ovis `server/directories.ts` + `windows-share.ts`).

use std::collections::HashSet;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;

use ovis_git_pr_watch::directories::{
    DirectoryError, ListDirectoriesOptions, MAX_DIRECTORY_ENTRIES, OwnShares, PathStyle,
    compare_dir_names, create_directory, directory_listing, expanded_directory, expanded_path,
    list_directories, other_hosts_share, pane_shares_from_folders, resolve_folder,
};

fn make_temp_dir(label: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "ovis-dir-test-{label}-{}-{:?}",
        std::process::id(),
        std::thread::current().id()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp dir");
    fs::canonicalize(&dir).unwrap_or(dir)
}

#[test]
fn resolve_folder_handles_empty_tilde_relative_and_base() {
    let shares = HashSet::new();
    let home = "/home/tester";
    let cwd = "/srv/app";
    assert_eq!(
        resolve_folder("", home, None, PathStyle::Posix, cwd, &shares).as_deref(),
        Some("/home/tester")
    );
    assert_eq!(
        resolve_folder("  ~  ", home, None, PathStyle::Posix, cwd, &shares).as_deref(),
        Some("/home/tester")
    );
    assert_eq!(
        resolve_folder(
            "~/projects/ovis",
            home,
            None,
            PathStyle::Posix,
            cwd,
            &shares
        )
        .as_deref(),
        Some("/home/tester/projects/ovis")
    );
    assert_eq!(
        resolve_folder(
            "sub/../dir",
            home,
            Some("/opt/work"),
            PathStyle::Posix,
            cwd,
            &shares
        )
        .as_deref(),
        Some("/opt/work/dir")
    );
    assert_eq!(
        resolve_folder("rel", home, None, PathStyle::Posix, cwd, &shares).as_deref(),
        Some("/srv/app/rel")
    );
}

#[test]
fn windows_unc_share_guard_blocks_foreign_shares_and_allows_wsl_and_owned() {
    let empty_shares = HashSet::new();
    // Foreign UNC share is blocked
    assert!(other_hosts_share(
        r"\\evil\share\secret",
        &[Some(r"C:\Users\me")],
        &empty_shares
    ));
    // Long UNC form is also blocked
    assert!(other_hosts_share(
        r"\\?\UNC\evil\share\secret",
        &[Some(r"C:\Users\me")],
        &empty_shares
    ));
    // Device paths \\.\ and \\?\GLOBALROOT are blocked
    assert!(other_hosts_share(r"\\.\pipe\foo", &[], &empty_shares));
    assert!(other_hosts_share(
        r"\\?\GLOBALROOT\Device\Harddisk0",
        &[],
        &empty_shares
    ));
    // Long local drive path \\?\C:\ is allowed
    assert!(!other_hosts_share(r"\\?\C:\Users\me", &[], &empty_shares));
    // WSL local shares are allowed
    assert!(!other_hosts_share(
        r"\\wsl$\Ubuntu\home",
        &[],
        &empty_shares
    ));
    assert!(!other_hosts_share(
        r"\\wsl.localhost\Ubuntu\home",
        &[],
        &empty_shares
    ));
    // Pane-owned share is allowed (case-insensitive)
    let pane_shares = pane_shares_from_folders([Some("//NAS/Projects/app")]);
    assert!(!other_hosts_share(
        r"\\nas\projects\other",
        &[],
        &pane_shares
    ));
    // Chosen mode in expanded_path bypasses share guard
    assert!(
        expanded_path(
            r"\\evil\share\dir",
            OwnShares::Owned(&[]),
            PathStyle::Windows,
            r"C:\Users\me",
            r"C:\srv",
            &empty_shares
        )
        .is_none()
    );
    assert_eq!(
        expanded_path(
            r"\\evil\share\dir",
            OwnShares::Chosen,
            PathStyle::Windows,
            r"C:\Users\me",
            r"C:\srv",
            &empty_shares
        )
        .as_deref(),
        Some(r"\\evil\share\dir")
    );
}

#[test]
fn create_directory_validates_names_and_handles_duplicates() {
    let root = make_temp_dir("create");
    let root_str = root.to_string_lossy().to_string();
    let shares = HashSet::new();

    // Valid creation with surrounding whitespace trimmed
    let created = create_directory(
        &root_str,
        "  new-folder  ",
        &root_str,
        &root_str,
        PathStyle::Posix,
        &shares,
    )
    .expect("create valid dir");
    assert_eq!(created.path, root.join("new-folder").to_string_lossy());
    assert!(root.join("new-folder").is_dir());

    // Duplicate returns FolderExists (409)
    let dup = create_directory(
        &root_str,
        "new-folder",
        &root_str,
        &root_str,
        PathStyle::Posix,
        &shares,
    )
    .unwrap_err();
    assert_eq!((dup.code(), dup.status()), ("folder_exists", 409));

    // Invalid names return InvalidName (400)
    let too_long = "a".repeat(256);
    for bad in [
        "",
        "   ",
        ".",
        "..",
        "a/b",
        "a\\b",
        "bad\0name",
        too_long.as_str(),
    ] {
        let err = create_directory(
            &root_str,
            bad,
            &root_str,
            &root_str,
            PathStyle::Posix,
            &shares,
        )
        .unwrap_err();
        assert_eq!(
            (err.code(), err.status()),
            ("invalid_name", 400),
            "bad={bad:?}"
        );
    }

    // Non-existent parent returns InvalidCwd (400)
    let missing_parent = root.join("does-not-exist").to_string_lossy().to_string();
    let err = create_directory(
        &missing_parent,
        "child",
        &root_str,
        &root_str,
        PathStyle::Posix,
        &shares,
    )
    .unwrap_err();
    assert_eq!((err.code(), err.status()), ("invalid_cwd", 400));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn list_directories_filters_hidden_follows_symlinks_and_skips_dangling_links() {
    let root = make_temp_dir("list");
    let root_str = root.to_string_lossy().to_string();
    let shares = HashSet::new();

    fs::create_dir(root.join("alpha")).unwrap();
    fs::create_dir(root.join(".hidden-dir")).unwrap();
    fs::write(root.join("file10.txt"), "12345").unwrap();
    fs::write(root.join("file2.txt"), "12").unwrap();
    fs::write(root.join(".dotfile"), "x").unwrap();

    // Symlink to directory, symlink to file, and dangling symlink
    let ext = make_temp_dir("list-ext");
    fs::write(ext.join("linked.txt"), "hello").unwrap();
    symlink(&ext, root.join("link-dir")).unwrap();
    symlink(ext.join("linked.txt"), root.join("link-file.txt")).unwrap();
    symlink(root.join("nonexistent-target"), root.join("dangling")).unwrap();

    // Default: no hidden, no files
    let listing = list_directories(
        &root_str,
        ListDirectoriesOptions::default(),
        &root_str,
        &root_str,
        PathStyle::Posix,
        &shares,
    )
    .expect("list default");
    assert_eq!(listing.directories, vec!["alpha", "link-dir"]);
    assert!(listing.files.is_none());
    assert!(!listing.truncated);
    assert!(listing.parent.is_some());

    // Hidden + files
    let full = list_directories(
        &root_str,
        ListDirectoriesOptions {
            hidden: true,
            with_files: true,
            base: None,
        },
        &root_str,
        &root_str,
        PathStyle::Posix,
        &shares,
    )
    .expect("list full");
    assert_eq!(full.directories, vec![".hidden-dir", "alpha", "link-dir"]);
    let file_names: Vec<&str> = full
        .files
        .as_ref()
        .unwrap()
        .iter()
        .map(|f| f.name.as_str())
        .collect();
    assert_eq!(
        file_names,
        vec![".dotfile", "file2.txt", "file10.txt", "link-file.txt"]
    );

    let _ = fs::remove_dir_all(&root);
    let _ = fs::remove_dir_all(&ext);
}

#[test]
fn directory_listing_sorts_naturally_truncates_at_500_and_handles_root_parent() {
    let dirs: Vec<String> = (0..505).map(|i| format!("dir-{i}")).collect();
    let listing = directory_listing("/", "/home/u", dirs, None, false);
    assert_eq!(listing.parent, None);
    assert_eq!(listing.directories.len(), MAX_DIRECTORY_ENTRIES);
    assert!(listing.truncated);
    // Natural numeric ordering: dir-2 comes before dir-10
    let pos2 = listing
        .directories
        .iter()
        .position(|d| d == "dir-2")
        .unwrap();
    let pos10 = listing
        .directories
        .iter()
        .position(|d| d == "dir-10")
        .unwrap();
    assert!(pos2 < pos10);
}

#[test]
fn expanded_directory_returns_none_for_regular_file_and_missing_path() {
    let root = make_temp_dir("expanded");
    let root_str = root.to_string_lossy().to_string();
    let file_path = root.join("regular.txt");
    fs::write(&file_path, "hi").unwrap();
    let shares = HashSet::new();

    assert_eq!(
        expanded_directory(
            &root_str,
            OwnShares::Owned(&[]),
            PathStyle::Posix,
            &root_str,
            &root_str,
            &shares
        )
        .as_deref(),
        Some(root_str.as_str())
    );
    assert!(
        expanded_directory(
            &file_path.to_string_lossy(),
            OwnShares::Owned(&[]),
            PathStyle::Posix,
            &root_str,
            &root_str,
            &shares
        )
        .is_none()
    );
    assert!(
        expanded_directory(
            &root.join("missing").to_string_lossy(),
            OwnShares::Owned(&[]),
            PathStyle::Posix,
            &root_str,
            &root_str,
            &shares
        )
        .is_none()
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn list_directories_returns_error_on_file_or_missing_path() {
    let root = make_temp_dir("list-err");
    let root_str = root.to_string_lossy().to_string();
    let file_path = root.join("not-a-dir.txt");
    fs::write(&file_path, "data").unwrap();
    let shares = HashSet::new();

    let err_file = list_directories(
        &file_path.to_string_lossy(),
        ListDirectoriesOptions::default(),
        &root_str,
        &root_str,
        PathStyle::Posix,
        &shares,
    )
    .unwrap_err();
    assert!(matches!(err_file, DirectoryError::InvalidCwd));

    let err_missing = list_directories(
        &root.join("nope").to_string_lossy(),
        ListDirectoriesOptions::default(),
        &root_str,
        &root_str,
        PathStyle::Posix,
        &shares,
    )
    .unwrap_err();
    assert!(matches!(err_missing, DirectoryError::InvalidCwd));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn compare_dir_names_is_case_insensitive_and_numeric() {
    let mut names = vec!["b10", "B2", "a1", "A20", "a3"];
    names.sort_by(|a, b| compare_dir_names(a, b));
    assert_eq!(names, vec!["a1", "a3", "A20", "B2", "b10"]);
}
