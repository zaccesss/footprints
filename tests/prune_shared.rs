//! a prune must not make other footprints processes wait while it builds its archive. Each case
//! pauses a prune with its archive complete and lets a real hook, undo or run use the ledger
//! at that point, once for `footprints prune --yes` and once for the automatic budget check.
//!
//! the prune runs in this process, through the functions the binary calls, with the seam they
//! take. Nothing depends on timing: before the prune goes on the other process has either
//! finished or is known to hold the ledger. Every test takes one process-wide lock, since each
//! holds the ledger lock in this process while children are started.

use footprints::budget::{self, Done, Seams};
use footprints::prune::{self, Disposal, Selectors};
use footprints::store::{Action, Busy, Kind, Store};
use footprints::undo::{self, UndoOpts};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const HOUR_MS: i64 = 60 * 60 * 1000;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    footprints::store::now_ms()
}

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

fn hash(bytes: &[u8]) -> String {
    footprints::blob::hash_bytes(bytes)
}

/// which of the two callers of the prune runs.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Caller {
    /// the automatic size budget check
    Budget,
    /// `footprints prune --older-than 1d --yes`
    Prune,
}

/// how a paused prune ended.
#[derive(Debug, PartialEq)]
enum Went {
    Pruned,
    InUse,
    Changed,
}

struct T {
    home: tempfile::TempDir,
    work: tempfile::TempDir,
    trash: tempfile::TempDir,
    user: tempfile::TempDir,
}

impl T {
    fn new() -> T {
        T {
            home: tempfile::tempdir().unwrap(),
            work: tempfile::tempdir().unwrap(),
            trash: tempfile::tempdir().unwrap(),
            user: tempfile::tempdir().unwrap(),
        }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    /// the working folder as the ledger names it.
    fn dir(&self) -> PathBuf {
        footprints::platform::canonical(self.work.path()).unwrap()
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_footprints"));
        c.env("FOOTPRINTS_HOME", self.home())
            .env("FOOTPRINTS_TRASH_DIR", self.trash.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("NO_COLOR", "1")
            .current_dir(self.dir());
        c
    }

    /// runs footprints to its end. A command still going after a minute fails the test.
    fn ok(&self, args: &[&str]) -> Output {
        let child = self
            .cmd()
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let out = finish(child, &format!("footprints {args:?}"));
        assert!(
            out.status.success(),
            "footprints {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    /// one hook call with its payload on standard input. A hook that waits on the ledger
    /// fails the test after a minute instead of hanging it.
    fn hook(&self, phase: &str, payload: &Value) {
        let mut child = self
            .cmd()
            .args(["hook", phase])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes());
        let out = finish(child, &format!("hook {phase}"));
        assert!(out.status.success());
        assert!(
            out.stderr.is_empty(),
            "hook {phase}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// a Claude Code Write payload for `file` in the working folder.
    fn write_payload(&self, event: &str, file: &Path) -> Value {
        json!({
            "session_id": "agent",
            "cwd": self.dir(),
            "hook_event_name": event,
            "tool_name": "Write",
            "tool_input": { "file_path": file, "content": "x" },
            "tool_use_id": "tu_during",
        })
    }

    /// a real hook pair around `change`, as an agent's Write call makes them.
    fn hook_pair(&self, file: &Path, change: &[u8]) {
        self.hook("pre", &self.write_payload("PreToolUse", file));
        fs::write(file, change).unwrap();
        self.hook("post", &self.write_payload("PostToolUse", file));
    }

    /// a recorded file write `hours` old, from `before` to `after`.
    fn write(&self, session: &str, target: &str, hours: i64, before: &[u8], after: &[u8]) -> i64 {
        let store = Store::open(self.home()).unwrap();
        let mut a = Action::new("demo", session, Kind::FileWrite, target);
        a.time_ms = now_ms() - hours * HOUR_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(before).unwrap());
        a.pre_size = Some(before.len() as i64);
        a.post_hash = Some(store.blobs.put(after).unwrap());
        a.post_size = Some(after.len() as i64);
        a.reversible = true;
        store.insert(&a).unwrap()
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.home().join("ledger.db")).unwrap()
    }

    /// the ids in the ledger, read without the ledger lock so it works at any point.
    fn ids(&self) -> Vec<i64> {
        let c = self.sql();
        let mut s = c.prepare("SELECT id FROM actions ORDER BY id").unwrap();
        s.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// the id and status of the one action recorded for `target`.
    fn action_for(&self, target: &Path) -> (i64, String) {
        self.sql()
            .query_row(
                "SELECT id, status FROM actions WHERE target = ?1",
                [target.to_string_lossy().into_owned()],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap()
    }

    fn stored(&self, bytes: &[u8]) -> bool {
        let h = hash(bytes);
        self.home()
            .join("blobs")
            .join(&h[..2])
            .join(&h[2..])
            .exists()
    }

    fn archives(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(self.trash.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        v.sort();
        v
    }

    fn budget(&self) -> Value {
        serde_json::from_slice(&fs::read(self.home().join("budget.json")).unwrap()).unwrap()
    }

    /// runs the prune of `caller` with `built` as its seam and says how it ended. For the
    /// budget a budget is set first that the two old sessions have to go to meet.
    fn prune(&self, caller: Caller, built: &mut dyn FnMut()) -> Went {
        let keep = Disposal::Folder(self.trash.path().to_path_buf());
        match caller {
            Caller::Budget => {
                let max = prune::data_size(self.home()) - 450_000;
                let b = json!({ "max_bytes": max, "set_ms": now_ms() });
                fs::write(
                    self.home().join("budget.json"),
                    serde_json::to_vec(&b).unwrap(),
                )
                .unwrap();
                let seams = Seams {
                    built: Some(built),
                    ..Default::default()
                };
                let ran = budget::check_seamed(self.home(), now_ms(), &keep, seams)
                    .unwrap()
                    .expect("the check ran and saved its outcome");
                assert!(ran.saved);
                let last = self.budget()["last"].clone();
                match ran.check.done {
                    Done::Pruned => {
                        assert_eq!(last["done"], "pruned");
                        Went::Pruned
                    }
                    Done::Skipped => {
                        assert_eq!(last["done"], "skipped");
                        assert_eq!(last["reason"].as_str(), ran.check.reason.as_deref());
                        match ran.check.reason.as_deref() {
                            Some("ledger in use") => Went::InUse,
                            Some("the ledger changed while the archive was being built") => {
                                Went::Changed
                            }
                            other => panic!("skipped for another reason: {other:?}"),
                        }
                    }
                    other => panic!("the check ended as {other:?}"),
                }
            }
            Caller::Prune => {
                let sel = Selectors {
                    older_than_ms: Some(24 * HOUR_MS),
                    ..Default::default()
                };
                match prune::run_paused(self.home(), &sel, &keep, built) {
                    Ok(out) => {
                        assert!(out.pruned);
                        Went::Pruned
                    }
                    Err(e) if e.is::<Busy>() => Went::InUse,
                    Err(e) => {
                        let c = e
                            .downcast_ref::<prune::Changed>()
                            .unwrap_or_else(|| panic!("{e:#}"));
                        assert_eq!(
                            c.to_string(),
                            "the ledger changed while the archive was being built, so nothing \
                             was pruned. Run the command again"
                        );
                        Went::Changed
                    }
                }
            }
        }
    }
}

/// waits up to a minute for a child, so one that waits on the ledger fails the test instead of
/// hanging it. A minute is far more than any of these commands takes, even on a loaded machine.
fn finish(mut child: Child, what: &str) -> Output {
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            let _ = child.wait();
            panic!("{what} did not finish within a minute");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

/// the files a wrapped `sh` loop is driven by, kept in a folder of their own so they outlive
/// the folder the command runs in. The loop marks itself running, ends when told to stop or
/// after its own time limit and then removes the mark. On drop it is told to stop and the drop
/// waits up to ten seconds for the mark to go, so no test leaves a loop running.
struct Waiter {
    ctl: tempfile::TempDir,
}

impl Waiter {
    fn new() -> Waiter {
        Waiter {
            ctl: tempfile::tempdir().unwrap(),
        }
    }

    fn file(&self, name: &str) -> PathBuf {
        self.ctl.path().join(name)
    }

    /// `name` as `sh` reads it. Git for Windows takes forward slashes in a drive path.
    fn sh_path(&self, name: &str) -> String {
        self.file(name).display().to_string().replace('\\', "/")
    }

    /// `before`, then a loop that waits at most 600 rounds of `pause` seconds for the stop file.
    /// It also ends once the folder of these files is gone, which an absolute path shows even
    /// on macOS, where `[ -e . ]` stays true in a removed folder.
    fn script(&self, before: &str, pause: &str) -> String {
        let (running, stop) = (self.sh_path("running"), self.sh_path("stop"));
        let ctl = self.ctl.path().display().to_string().replace('\\', "/");
        format!(
            "{before}touch '{running}'; i=0; \
             while [ ! -e '{stop}' ] && [ -d '{ctl}' ] && [ $i -lt 600 ]; \
             do sleep {pause}; i=$((i+1)); done; rm -f '{running}'"
        )
    }

    fn running(&self) -> bool {
        self.file("running").exists()
    }

    fn stop(&self) {
        let _ = fs::write(self.file("stop"), "");
    }
}

impl Drop for Waiter {
    fn drop(&mut self) {
        self.stop();
        let deadline = Instant::now() + Duration::from_secs(10);
        while self.running() && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
    }
}

/// the copies of two old sessions of about 300 KB each, oldest first, then those of a new one.
fn copies() -> [Vec<u8>; 6] {
    [1, 2, 3, 4, 5, 6].map(|seed| noise(seed, 150_000))
}

/// records the three sessions and returns the ids of the two old ones and of the new one.
fn two_old_one_new(t: &T, c: &[Vec<u8>; 6]) -> (Vec<i64>, i64) {
    let s1 = t.write("s1", "/demo/s1", 72, &c[0], &c[1]);
    let s2 = t.write("s2", "/demo/s2", 60, &c[2], &c[3]);
    let new = t.write("s3", "/demo/s3", 1, &c[4], &c[5]);
    (vec![s1, s2], new)
}

fn hooks_record_while_the_archive_is_built(caller: Caller) {
    let _g = serial();
    let t = T::new();
    let c = copies();
    let (old, new) = two_old_one_new(&t, &c);
    let file = t.dir().join("made-during.txt");
    let mut during = None;
    let went = t.prune(caller, &mut || {
        // the archive is complete and nothing is deleted yet. The hooks must run to their end
        // now: a hook that waited for the prune would never return, since the prune is waiting
        // here
        assert_eq!(t.archives().len(), 1);
        assert_eq!(t.ids().len(), 3);
        t.hook_pair(&file, b"made during the prune\n");
        during = Some(t.action_for(&file));
    });
    assert_eq!(went, Went::Pruned);
    let (id, status) = during.expect("the hooks recorded an action during the pause");
    assert_eq!(status, "recorded");
    // the hook's action is still there afterwards and only the old sessions went
    assert_eq!(t.ids(), [new, id]);
    assert_eq!(t.action_for(&file), (id, "recorded".to_string()));
    let archive = &t.archives()[0];
    let archived = rusqlite::Connection::open(archive.join("ledger.db")).unwrap();
    let n: i64 = archived
        .query_row("SELECT COUNT(*) FROM actions", [], |r| r.get(0))
        .unwrap();
    assert_eq!(n, old.len() as i64);
    // and its change can be undone like any other
    t.ok(&["undo", &id.to_string()]);
    assert!(!file.exists());
}

#[test]
fn hooks_record_while_a_budget_prune_builds_its_archive() {
    hooks_record_while_the_archive_is_built(Caller::Budget);
}

#[test]
fn hooks_record_while_prune_yes_builds_its_archive() {
    hooks_record_while_the_archive_is_built(Caller::Prune);
}

fn a_copy_a_hook_stores_again_survives(caller: Caller) {
    let _g = serial();
    let t = T::new();
    let c = copies();
    let (_, new) = two_old_one_new(&t, &c);
    // a file that holds the very bytes of a copy the prune is about to delete
    let same = &c[0];
    let file = t.dir().join("same-bytes.bin");
    fs::write(&file, same).unwrap();
    let went = t.prune(caller, &mut || {
        // the pre hook stores the file's bytes as its pre-image. The store already holds
        // them, so nothing new is written and only the new row says they are still needed
        t.hook_pair(&file, b"changed by the agent\n");
    });
    assert_eq!(went, Went::Pruned);
    let (id, status) = t.action_for(&file);
    assert_eq!(status, "recorded");
    assert_eq!(t.ids(), [new, id]);
    assert!(t.stored(same), "the copy the hook's action needs was kept");
    for gone in &c[1..4] {
        assert!(!t.stored(gone), "a copy nothing names any more was deleted");
    }
    // undoing the new action puts back the exact bytes
    t.ok(&["undo", &id.to_string()]);
    assert_eq!(&fs::read(&file).unwrap(), same);
}

#[test]
fn a_copy_a_hook_stores_again_survives_a_budget_prune() {
    a_copy_a_hook_stores_again_survives(Caller::Budget);
}

#[test]
fn a_copy_a_hook_stores_again_survives_prune_yes() {
    a_copy_a_hook_stores_again_survives(Caller::Prune);
}

fn an_undo_of_a_planned_action_stops_the_prune(caller: Caller) {
    let _g = serial();
    let t = T::new();
    let c = copies();
    // the oldest action is a real change to a real file, so it can be undone
    let file = t.dir().join("edited.bin");
    fs::write(&file, &c[1]).unwrap();
    let s1 = t.write("s1", &file.to_string_lossy(), 72, &c[0], &c[1]);
    let s2 = t.write("s2", "/demo/s2", 60, &c[2], &c[3]);
    let new = t.write("s3", "/demo/s3", 1, &c[4], &c[5]);
    let went = t.prune(caller, &mut || {
        assert_eq!(t.archives().len(), 1, "the archive was in place");
        match caller {
            // through the binary, as a person at a terminal undoes
            Caller::Prune => {
                t.ok(&["undo", &s1.to_string()]);
            }
            // through the library, as the menu bar app undoes. The binary would also run a
            // budget check of its own here, which is not what this case is about
            Caller::Budget => {
                let store = Store::open(t.home()).unwrap();
                undo::undo_one(&store, s1, &UndoOpts::cli(false)).unwrap();
            }
        }
    });
    assert_eq!(went, Went::Changed);
    assert_eq!(
        fs::read(&file).unwrap(),
        c[0],
        "the undo itself went through"
    );
    // nothing was deleted: every row is there with the undo's own and so is every copy
    let ids = t.ids();
    assert_eq!(&ids[..3], &[s1, s2, new]);
    assert_eq!(ids.len(), 4);
    for kept in &c {
        assert!(t.stored(kept));
    }
    // no archive is left where archives go and the build folder is gone
    assert!(t.archives().is_empty(), "{:?}", t.archives());
    assert!(!t.home().join("pruning").exists());
    // run again with nothing in its way, the prune goes through with the row as it is now
    assert_eq!(t.prune(caller, &mut || {}), Went::Pruned);
    assert_eq!(t.archives().len(), 1);
}

#[test]
fn an_undo_of_a_planned_action_stops_a_budget_prune() {
    an_undo_of_a_planned_action_stops_the_prune(Caller::Budget);
}

#[test]
fn an_undo_of_a_planned_action_stops_prune_yes() {
    an_undo_of_a_planned_action_stops_the_prune(Caller::Prune);
}

fn a_run_that_keeps_the_ledger_stops_the_prune_as_in_use(caller: Caller) {
    let _g = serial();
    let t = T::new();
    let c = copies();
    let (old, new) = two_old_one_new(&t, &c);
    // the wrapped command waits to be told to stop, so the run holds the ledger for as long
    // as the test needs it to and no longer
    let waiter = Waiter::new();
    let mut keeper: Option<Child> = None;
    let went = t.prune(caller, &mut || {
        let child = t
            .cmd()
            .args(["run", "--session", "keeper", "--", "sh", "-c"])
            .arg(waiter.script("", "0.1"))
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        keeper = Some(child);
        // the run has the ledger open once its own command is in it
        let deadline = Instant::now() + Duration::from_secs(60);
        while t.ids().len() < 4 {
            assert!(Instant::now() < deadline, "the run never started");
            std::thread::sleep(Duration::from_millis(10));
        }
    });
    // checked while the run still holds the ledger, before anything else can change it
    let ids = t.ids();
    let untouched = went == Went::InUse
        && ids[..3] == [old[0], old[1], new]
        && c.iter().all(|b| t.stored(b))
        && t.archives().is_empty()
        && !t.home().join("pruning").exists();
    waiter.stop();
    let out = finish(keeper.expect("the run was started"), "the run");
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        untouched,
        "went {went:?}, ids {ids:?}, archives {:?}",
        t.archives()
    );
}

#[test]
fn a_run_that_keeps_the_ledger_stops_a_budget_prune_as_in_use() {
    a_run_that_keeps_the_ledger_stops_the_prune_as_in_use(Caller::Budget);
}

#[test]
fn a_run_that_keeps_the_ledger_stops_prune_yes_as_in_use() {
    a_run_that_keeps_the_ledger_stops_the_prune_as_in_use(Caller::Prune);
}
