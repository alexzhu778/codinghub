//! 1:1 port of `snapshot.other1.property.test.ts` and `snapshot.paths.property.test.ts`.

use indexmap::IndexMap;
use serde_json::json;

use ovis_herdr_layout::snapshot::{SnapshotOptions, build_snapshot};
use ovis_herdr_layout::types::HcTerminal;

struct SplitMix64(u64);

impl SplitMix64 {
    fn next_u64(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn range(&mut self, min: i64, max: i64) -> i64 {
        let span = (max - min + 1) as u64;
        min + (self.next_u64() % span) as i64
    }

    fn bool(&mut self) -> bool {
        (self.next_u64() & 1) == 1
    }
}

#[test]
// snapshot.other1.property.test.ts:
// "a pane's fixed pixel extent leaves the rest of the tab to its weighted sibling (#4011)"
fn fixed_pixel_extent_leaves_rest_to_weighted_sibling() {
    let mut rng = SplitMix64(4011);
    for _ in 0..200 {
        let px = rng.range(110, 890);
        let weight = rng.range(1, 40);
        let row = rng.bool();
        let root = json!({
            "type": if row { "row" } else { "column" },
            "id": "root",
            "children": [
                { "type": "block", "id": "fixed", "content": { "terminal": "t1" }, "size": { "px": px } },
                { "type": "block", "id": "weighted", "content": { "terminal": "t2" }, "size": { "weight": weight } },
            ]
        });
        let layout = json!({ "spaces": [{ "id": "s1", "name": "work", "tabs": [{ "id": "tab1", "name": "", "root": root }] }] });
        let t1 = HcTerminal::live("t1", "/work");
        let t2 = HcTerminal::live("t2", "/work");
        let snap = build_snapshot(
            &[t1, t2],
            Some(&layout),
            "0.1.17",
            SnapshotOptions::default(),
        );
        let extents: Vec<i64> = snap.layouts[0]
            .panes
            .iter()
            .map(|p| if row { p.rect.width } else { p.rect.height })
            .collect();
        assert_eq!(
            extents,
            vec![px, 1000 - px],
            "px={px}, weight={weight}, row={row}"
        );
    }
}

#[test]
// snapshot.paths.property.test.ts:
// "an unnamed workspace uses the last folder of a Windows path regardless of slash spelling (#3046)"
fn unnamed_workspace_uses_last_folder_of_windows_path_regardless_of_slash() {
    let alphabet = ['a', 'Z', '7', '_', '한', 'é'];
    let mut rng = SplitMix64(3046);
    let gen_folder = |rng: &mut SplitMix64| -> String {
        let len = rng.range(1, 10) as usize;
        (0..len)
            .map(|_| alphabet[(rng.next_u64() as usize) % alphabet.len()])
            .collect()
    };

    for _ in 0..200 {
        let parent = gen_folder(&mut rng);
        let leaf = gen_folder(&mut rng);
        let trailing = rng.bool();
        let cwd = format!("D:\\{parent}\\{leaf}{}", if trailing { "\\" } else { "" });

        let mut t1 = HcTerminal::live("t1", &cwd);
        let mut lbls = IndexMap::new();
        lbls.insert("herdr.space".to_string(), "s1".to_string());
        t1.labels = Some(lbls);

        let layout_backslash = json!({
            "spaces": [{
                "id": "s1",
                "name": "",
                "folder": cwd,
                "tabs": [{ "id": "tab1", "name": "", "root": { "type": "block", "id": "p1", "content": { "terminal": "t1" } } }]
            }]
        });
        let snap1 = build_snapshot(
            std::slice::from_ref(&t1),
            Some(&layout_backslash),
            "0.1.17",
            SnapshotOptions::default(),
        );
        assert_eq!(snap1.workspaces[0].label, leaf);

        let forward_cwd = cwd.replace('\\', "/");
        let layout_forward = json!({
            "spaces": [{
                "id": "s1",
                "name": "",
                "folder": forward_cwd,
                "tabs": [{ "id": "tab1", "name": "", "root": { "type": "block", "id": "p1", "content": { "terminal": "t1" } } }]
            }]
        });
        let snap2 = build_snapshot(
            &[t1],
            Some(&layout_forward),
            "0.1.17",
            SnapshotOptions::default(),
        );
        assert_eq!(snap2.workspaces[0].label, leaf);
    }
}
