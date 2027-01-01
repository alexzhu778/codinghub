use std::fs;

use ovis_store_primitives::{
    PreferenceStore, PreferencesChange, PreferencesHttpRequest, handle_preferences_request,
};
use serde_json::json;
use tempfile::tempdir;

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

    fn next_range(&mut self, max_exclusive: usize) -> usize {
        (self.next_u64() as usize) % max_exclusive
    }
}

fn unique_nats(rng: &mut XorShift64, min_len: usize, max_len: usize) -> Vec<u64> {
    let len = min_len + rng.next_range(max_len - min_len + 1);
    let mut out = Vec::with_capacity(len);
    while out.len() < len {
        let val = rng.next_u64() % 1000;
        if !out.contains(&val) {
            out.push(val);
        }
    }
    out
}

// Original: preferences.state.property.test.ts > "a stale whole-list PUT never replaces the pins already saved at a newer revision (#4858)"
#[test]
fn property_stale_whole_list_put_never_replaces_pins_at_newer_revision() {
    let mut rng = XorShift64(0x4858_cafe_babe_1234);
    for _ in 0..50 {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("preferences-id.json"),
            json!({ "state_id": "a".repeat(32) }).to_string(),
        )
        .unwrap();
        let mut store = PreferenceStore::new(dir.path());

        let earlier = unique_nats(&mut rng, 1, 8);
        let newer = unique_nats(&mut rng, 1, 8);
        let stale: Vec<String> = earlier
            .iter()
            .map(|id| format!("local:earlier-{id}"))
            .collect();
        let fresh: Vec<String> = newer.iter().map(|id| format!("local:newer-{id}")).collect();

        let first = store
            .set(
                PreferencesChange {
                    pins: Some(stale.clone()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();
        let second = store
            .set(
                PreferencesChange {
                    pins: Some(fresh.clone()),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        let req = PreferencesHttpRequest::put(
            json!({
                "settings": {},
                "pins": stale,
                "expected_revision": first.revision,
            })
            .to_string(),
        );
        let reply = handle_preferences_request(&req, &mut store);
        assert_eq!(reply.status, 409);

        let reloaded = PreferenceStore::new(dir.path()).get();
        assert_eq!(reloaded.revision, second.revision);
        assert_eq!(reloaded.pins, Some(fresh));
    }
}

// Original: preferences.state.property.test.ts > "replacing a damaged preferences document saves its original bytes before replacement (#1564)"
#[test]
fn property_replacing_damaged_preferences_saves_original_bytes_before_replacement() {
    let mut rng = XorShift64(0x1564_dead_beef_5678);
    for _ in 0..50 {
        let dir = tempdir().unwrap();
        fs::write(
            dir.path().join("preferences-id.json"),
            json!({ "state_id": "a".repeat(32) }).to_string(),
        )
        .unwrap();
        let path = dir.path().join("preferences.json");
        let extra_len = rng.next_range(97);
        let mut damage = Vec::with_capacity(extra_len + 1);
        damage.push(0u8);
        for _ in 0..extra_len {
            damage.push((rng.next_u64() & 0xff) as u8);
        }
        fs::write(&path, &damage).unwrap();

        let mut store = PreferenceStore::new(dir.path());
        store
            .set(
                PreferencesChange {
                    pins: Some(vec!["local:fixture".to_string()]),
                    ..Default::default()
                },
                None,
            )
            .unwrap();

        let backup = dir.path().join("preferences.json.bad");
        assert!(backup.exists());
        assert_eq!(fs::read(&backup).unwrap(), damage);
        assert_eq!(
            PreferenceStore::new(dir.path()).get().pins,
            Some(vec!["local:fixture".to_string()])
        );
    }
}
