//! the automatic budget check follows any command footprints itself completed. A `run` whose
//! wrapped command failed is one of those: footprints recorded it in full and only passes the
//! command's exit status on. The help and the budget's own description say the same.

use footprints::store::{Action, Kind, Store};
use serde_json::{Value, json};
use std::fs;
use std::process::{Command, Output};

const HOUR_MS: i64 = 60 * 60 * 1000;

/// bytes zstd cannot shrink, so each blob takes about `n` bytes on disk.
fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

struct T {
    home: tempfile::TempDir,
    work: tempfile::TempDir,
    trash: tempfile::TempDir,
    user: tempfile::TempDir,
}

impl T {
    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_footprints"))
            .args(args)
            .env("FOOTPRINTS_HOME", self.home.path())
            .env("FOOTPRINTS_TRASH_DIR", self.trash.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("NO_COLOR", "1")
            .current_dir(footprints::platform::canonical(self.work.path()).unwrap())
            .output()
            .unwrap()
    }

    /// a recorded file write `hours` old whose two copies take about 300 KB together.
    fn write(&self, session: &str, hours: i64, seed: u64) -> i64 {
        let store = Store::open(self.home.path()).unwrap();
        let (before, after) = (noise(seed, 150_000), noise(seed + 1, 150_000));
        let mut a = Action::new("demo", session, Kind::FileWrite, "/demo/file");
        a.time_ms = footprints::store::now_ms() - hours * HOUR_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(&before).unwrap());
        a.pre_size = Some(before.len() as i64);
        a.post_hash = Some(store.blobs.put(&after).unwrap());
        a.post_size = Some(after.len() as i64);
        a.reversible = true;
        store.insert(&a).unwrap()
    }
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

#[test]
fn a_run_whose_command_fails_keeps_its_status_and_still_gets_its_check() {
    let t = T {
        home: tempfile::tempdir().unwrap(),
        work: tempfile::tempdir().unwrap(),
        trash: tempfile::tempdir().unwrap(),
        user: tempfile::tempdir().unwrap(),
    };
    let old = [t.write("s1", 72, 1), t.write("s2", 60, 3)];
    let new = t.write("s3", 1, 5);
    let max = footprints::prune::data_size(t.home.path()) - 450_000;
    let budget = t.home.path().join("budget.json");
    let set = json!({ "max_bytes": max, "set_ms": footprints::store::now_ms() });
    fs::write(&budget, serde_json::to_vec(&set).unwrap()).unwrap();

    let out = t.run(&["run", "--session", "r1", "--", "sh", "-c", "exit 3"]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains("recorded command #"), "{err}");
    assert!(
        err.contains("size budget") && err.contains("pruned 2 action(s) from 2 session(s)"),
        "the check ran after the failed command: {err}"
    );
    let last =
        serde_json::from_slice::<Value>(&fs::read(&budget).unwrap()).unwrap()["last"].clone();
    assert_eq!(last["done"], "pruned");
    assert_eq!(fs::read_dir(t.trash.path()).unwrap().count(), 1);
    let log = t.run(&["log", "--all", "--json"]);
    let ids: Vec<i64> = serde_json::from_slice::<Value>(&log.stdout)
        .unwrap()
        .as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_i64().unwrap())
        .collect();
    assert!(old.iter().all(|id| !ids.contains(id)), "{ids:?}");
    assert!(ids.contains(&new), "{ids:?}");

    // the help and the budget's own description both say what happens
    for args in [&["budget", "--help"][..], &["budget"][..]] {
        let out = t.run(args);
        assert!(out.status.success(), "{}", text(&out.stderr));
        let said = text(&out.stdout);
        assert!(
            said.contains(
                "after a run, recover, daemon, log, show, diff or undo that footprints itself \
                 completed. A run counts whatever the exit status of the command it wrapped."
            ),
            "{args:?}: {said}"
        );
        assert!(!said.contains("successful"), "{args:?}: {said}");
    }
}
