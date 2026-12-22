//! prune cases the earlier tests left open: a post-image stored again while the archive is
//! built, a build folder left by a killed prune and the shared hold while the plan is made.
//! Every test takes one process-wide lock, since some hold the ledger in this process while
//! others start a footprints child. Every command gets its own data folder, Trash folder and
//! home folder.

use footprints::prune::{self, Disposal, Selectors};
use footprints::store::{Action, Kind, Store, now_ms};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::process::{Command, Output};
use std::sync::{Mutex, MutexGuard};

const HOUR_MS: i64 = 60 * 60 * 1000;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

struct T {
    home: tempfile::TempDir,
    trash: tempfile::TempDir,
    user: tempfile::TempDir,
}

impl T {
    fn new() -> T {
        T {
            home: tempfile::tempdir().unwrap(),
            trash: tempfile::tempdir().unwrap(),
            user: tempfile::tempdir().unwrap(),
        }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    fn run(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_footprints"))
            .args(args)
            .env("FOOTPRINTS_HOME", self.home())
            .env("FOOTPRINTS_TRASH_DIR", self.trash.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("NO_COLOR", "1")
            .current_dir(self.user.path())
            .output()
            .unwrap()
    }

    /// a recorded file write `hours` old with its own two images.
    fn write(&self, session: &str, hours: i64) -> i64 {
        let store = Store::open(self.home()).unwrap();
        let mut a = Action::new("demo", session, Kind::FileWrite, "/demo/f");
        a.time_ms = now_ms() - hours * HOUR_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(&b"before\n".repeat(5000)).unwrap());
        a.post_hash = Some(store.blobs.put(&b"after\n".repeat(5000)).unwrap());
        a.reversible = true;
        store.insert(&a).unwrap()
    }

    fn ids(&self) -> Vec<i64> {
        let out = self.run(&["log", "--all", "--json"]);
        assert!(out.status.success(), "{}", stderr(&out));
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v.as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_i64().unwrap())
            .collect()
    }

    /// a build folder as a killed prune leaves it: a half-copied archive inside.
    fn stale_build(&self) -> std::path::PathBuf {
        let dir = self.home().join("pruning");
        fs::create_dir_all(dir.join("footprints-archive")).unwrap();
        fs::write(dir.join("footprints-archive").join("blob"), b"a copy").unwrap();
        dir
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn a_post_image_stored_again_during_the_build_keeps_its_blob() {
    let _g = serial();
    let base = tempfile::tempdir().unwrap();
    let home = base.path().join("home");
    let old_pre = b"old before\n".repeat(1000);
    let shared = b"the same bytes again\n".repeat(1000);
    let (old_pre_hash, shared_hash) = {
        let store = Store::open(&home).unwrap();
        let mut a = Action::new("demo", "old", Kind::FileWrite, "/demo/old");
        a.time_ms = now_ms() - 72 * HOUR_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(&old_pre).unwrap());
        a.post_hash = Some(store.blobs.put(&shared).unwrap());
        a.reversible = true;
        store.insert(&a).unwrap();
        (a.pre_hash.unwrap(), a.post_hash.unwrap())
    };
    let sel = Selectors {
        older_than_ms: Some(24 * HOUR_MS),
        ..Default::default()
    };
    let keep = Disposal::Folder(base.path().join("kept"));
    let hh = home.clone();
    let mut new_id = 0;
    // a hook records a write whose new contents are the bytes the old row's post-image holds,
    // after the plan marked that blob as freed
    let out = prune::run_paused(&home, &sel, &keep, &mut || {
        let store = Store::open(&hh).unwrap();
        let mut a = Action::new("agent", "new", Kind::FileWrite, "/demo/new");
        a.pre_hash = Some(store.blobs.put(b"new before").unwrap());
        a.post_hash = Some(store.blobs.put(&shared).unwrap());
        a.reversible = true;
        new_id = store.insert(&a).unwrap();
    })
    .unwrap();
    assert!(out.pruned);
    let store = Store::open(&home).unwrap();
    assert!(store.get(new_id).unwrap().is_some());
    assert!(
        store.blobs.get(&old_pre_hash).is_err(),
        "the old row's own pre-image is freed"
    );
    assert_eq!(
        store.blobs.get(&shared_hash).unwrap(),
        shared,
        "the new row's post-image is still stored"
    );
}

#[test]
fn a_prune_with_nothing_to_prune_removes_a_stale_build_folder() {
    let _g = serial();
    let t = T::new();
    let id = t.write("s", 72);
    let dir = t.stale_build();
    // a dry run changes nothing on disk, so the folder waits for a confirmed prune
    for args in [&["--session", "nothing-matches"][..], &["--all"][..]] {
        let out = t.run(&[&["prune"][..], args].concat());
        assert!(out.status.success(), "{}", stderr(&out));
        assert!(
            dir.join("footprints-archive").join("blob").exists(),
            "a dry run left the build folder alone"
        );
    }
    let out = t.run(&["prune", "--session", "nothing-matches", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!dir.exists(), "the stale build folder is removed");
    assert_eq!(t.ids(), [id], "nothing was pruned");
}

#[test]
fn a_stale_build_folder_is_left_while_another_prune_holds_the_prune_lock() {
    let _g = serial();
    let t = T::new();
    let id = t.write("s", 72);
    let dir = t.stale_build();
    let lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(t.home().join("locks").join("prune.lock"))
        .unwrap();
    lock.lock().unwrap();
    let out = t.run(&["prune", "--session", "nothing-matches", "--yes"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        dir.join("footprints-archive").join("blob").exists(),
        "a folder a prune at work may own is left alone"
    );
    drop(lock);
    assert_eq!(t.ids(), [id]);
}

#[test]
fn a_budget_check_with_nothing_to_prune_removes_a_stale_build_folder() {
    let _g = serial();
    let t = T::new();
    // under a day old, so the check over budget finds nothing it may prune
    let id = t.write("s", 2);
    fs::write(
        t.home().join("budget.json"),
        serde_json::to_vec(&json!({ "max_bytes": 1000, "set_ms": now_ms() })).unwrap(),
    )
    .unwrap();
    let dir = t.stale_build();
    let out = t.run(&["log"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("nothing was pruned: no action finished more than 24 hours ago"),
        "{}",
        stderr(&out)
    );
    assert!(!dir.exists(), "the stale build folder is removed");
    assert_eq!(t.ids(), [id]);
}

/// true when another handle can take the ledger lock shared right now, as a hook does.
fn shared_hold_free(home: &Path) -> bool {
    let f = fs::File::open(home.join("locks").join("ledger.lock")).unwrap();
    match f.try_lock_shared() {
        Ok(()) => true,
        Err(fs::TryLockError::WouldBlock) => false,
        Err(fs::TryLockError::Error(e)) => panic!("locking the ledger lock: {e}"),
    }
}

#[test]
fn the_plan_is_made_with_the_ledger_shared() {
    let _g = serial();
    let t = T::new();
    t.write("s", 72);
    let store = prune::open(t.home()).unwrap();
    assert!(
        shared_hold_free(t.home()),
        "a hook can open the ledger while the plan is made"
    );
    let plan = prune::plan(
        &store,
        &Selectors {
            all: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(plan.actions.len(), 1);
    assert!(shared_hold_free(t.home()));
    drop(store);
    assert!(shared_hold_free(t.home()));
}
