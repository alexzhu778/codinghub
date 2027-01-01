//! 1:1 port of Ovis `server/file-view.unicode.property.test.ts`.

use std::fs;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};

use ovis_file_view_edit::file_view::paths_by_name;
use ovis_file_view_edit::unicode_norm::{to_nfc, to_nfd};

struct TempDir {
    path: PathBuf,
}

impl TempDir {
    fn new(prefix: &str) -> Self {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        let n = SEQ.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = std::env::temp_dir().join(format!("{prefix}-{pid}-{n}"));
        let _ = fs::remove_dir_all(&path);
        fs::create_dir_all(&path).expect("create temp dir");
        Self { path }
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.path);
    }
}

struct XorShift64(u64);

impl XorShift64 {
    fn next_u64(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x << 13;
        x ^= x >> 7;
        x ^= x << 17;
        self.0 = x;
        x
    }

    fn next_usize(&mut self, bound: usize) -> usize {
        (self.next_u64() as usize) % bound
    }
}

// Original: "an absolute file lookup matches a canonically equivalent spelling in every component (#1219)"
#[test]
fn absolute_file_lookup_matches_canonically_equivalent_spelling_in_every_component() {
    let units = ["é", "Å", "ñ", "ö", "한"];
    let tmp = TempDir::new("ovis-normalized-name");
    let mut rng = XorShift64(0xDEAD_BEEF_CAFE_1219);

    for _ in 0..100 {
        let folder_len = 1 + rng.next_usize(8);
        let stem_len = 1 + rng.next_usize(8);
        let composed = (rng.next_u64() & 1) == 0;

        let mut folder = String::from("é");
        for _ in 0..folder_len {
            folder.push_str(units[rng.next_usize(units.len())]);
        }
        let mut stem = String::from("ö");
        for _ in 0..stem_len {
            stem.push_str(units[rng.next_usize(units.len())]);
        }
        stem.push_str(".md");

        let stored_folder = if composed {
            to_nfc(&folder)
        } else {
            to_nfd(&folder)
        };
        let stored_file = if composed {
            to_nfc(&stem)
        } else {
            to_nfd(&stem)
        };

        let directory = tmp.path.join(&stored_folder);
        let full_path = directory.join(&stored_file);
        fs::create_dir_all(&directory).expect("mkdir");
        fs::write(&full_path, "fixture").expect("write fixture");

        let full_str = full_path.to_string_lossy().into_owned();
        let searched = if composed {
            to_nfd(&full_str)
        } else {
            to_nfc(&full_str)
        };

        let found: Vec<String> = paths_by_name(&searched)
            .into_iter()
            .map(|m| to_nfc(&m))
            .collect();
        assert_eq!(found, vec![to_nfc(&full_str)]);

        fs::remove_dir_all(&directory).expect("cleanup iteration dir");
    }
}
