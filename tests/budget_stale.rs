//! the automatic check reads `budget.json` and then walks the data folder, which can take a
//! while. An import, a `budget off` or a new size that lands after that read must still stop
//! the check: once when it first has the ledger to itself and once more in the final step of
//! its prune. Each case puts one of the three at one of those two moments through a seam, so
//! nothing depends on timing. The last cases cover a lock file that cannot be opened.
//!
//! every test takes one process-wide lock, since some hold the ledger lock in this process
//! while children are started.

use footprints::budget::{self, Done, Ran, Seams};
use footprints::prune::{self, Disposal};
use footprints::store::{Action, Busy, Kind, Store};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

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

/// what another process does to `budget.json` while a check is at work.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Other {
    /// leaves the note of an import that restored an archive
    Import,
    /// `footprints budget off`
    Off,
    /// `footprints budget 100GB`
    NewSize,
}

const OTHERS: [Other; 3] = [Other::Import, Other::Off, Other::NewSize];

impl Other {
    /// the reason a check gives for stopping after this.
    fn reason(self) -> &'static str {
        match self {
            Other::Import => "an archive was imported while the check ran",
            Other::Off => "the size budget was turned off while the check ran",
            Other::NewSize => "the size budget was set again while the check ran",
        }
    }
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

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_footprints"));
        c.env("FOOTPRINTS_HOME", self.home())
            .env("FOOTPRINTS_TRASH_DIR", self.trash.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("NO_COLOR", "1")
            .current_dir(footprints::platform::canonical(self.work.path()).unwrap())
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "footprints {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            stderr(&out)
        );
        out
    }

    /// a recorded file write `hours` old whose two copies take about 300 KB together.
    fn write(&self, session: &str, hours: i64, seed: u64) -> i64 {
        let store = Store::open(self.home()).unwrap();
        let (before, after) = (noise(seed, 150_000), noise(seed + 1, 150_000));
        let target = format!("/demo/{session}");
        let mut a = Action::new("demo", session, Kind::FileWrite, &target);
        a.time_ms = now_ms() - hours * HOUR_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(&before).unwrap());
        a.pre_size = Some(before.len() as i64);
        a.post_hash = Some(store.blobs.put(&after).unwrap());
        a.post_size = Some(after.len() as i64);
        a.reversible = true;
        store.insert(&a).unwrap()
    }

    /// three old sessions and a new one under a budget that the two oldest must go to meet.
    fn over_budget(&self) -> Vec<i64> {
        let ids = vec![
            self.write("s1", 72, 1),
            self.write("s2", 60, 3),
            self.write("s3", 48, 5),
            self.write("s4", 1, 7),
        ];
        self.set_budget(prune::data_size(self.home()) - 450_000);
        ids
    }

    fn set_budget(&self, max: u64) {
        let b = json!({ "max_bytes": max, "set_ms": now_ms() });
        fs::write(self.budget_file(), serde_json::to_vec(&b).unwrap()).unwrap();
    }

    fn budget_file(&self) -> PathBuf {
        self.home().join("budget.json")
    }

    fn budget(&self) -> Value {
        serde_json::from_slice(&fs::read(self.budget_file()).unwrap()).unwrap()
    }

    /// the ids in the ledger, read without the ledger lock so it works at any point.
    fn ids(&self) -> Vec<i64> {
        let c = rusqlite::Connection::open(self.home().join("ledger.db")).unwrap();
        let mut s = c.prepare("SELECT id FROM actions ORDER BY id").unwrap();
        s.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    fn archives(&self) -> Vec<PathBuf> {
        fs::read_dir(self.trash.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }

    fn folder(&self) -> Disposal {
        Disposal::Folder(self.trash.path().to_path_buf())
    }

    /// does what `other` does, as another process would while the check is at work.
    fn meanwhile(&self, other: Other, now: i64) {
        match other {
            Other::Import => {
                let line = budget::note_import_with(self.home(), now, &mut || {});
                assert!(line.is_some_and(|l| l.contains("is still set")));
            }
            Other::Off => {
                self.ok(&["budget", "off"]);
            }
            Other::NewSize => {
                self.ok(&["budget", "100GB"]);
            }
        }
    }

    /// checks that a check stopped for `other`: with the right reason and record, nothing
    /// pruned, no archive kept and no build folder left.
    fn stopped(&self, other: Other, now: i64, ran: Option<Ran>, ids: &[i64]) {
        let ran = ran.unwrap_or_else(|| panic!("{other:?}: a check that stopped is returned"));
        assert_eq!(ran.check.done, Done::Skipped, "{other:?}");
        assert_eq!(
            ran.check.reason.as_deref(),
            Some(other.reason()),
            "{other:?}"
        );
        assert_eq!(ran.check.actions, 0, "{other:?}");
        match other {
            // the budget still stands, so the skip is recorded beside the import's note
            Other::Import => {
                assert!(ran.saved);
                let b = self.budget();
                assert_eq!(b["import_ms"], now);
                assert_eq!(b["last"]["done"], "skipped");
                assert_eq!(b["last"]["reason"], other.reason());
            }
            // a budget turned off stays off
            Other::Off => {
                assert!(!ran.saved);
                assert!(!self.budget_file().exists());
            }
            // a new budget keeps its value and starts with no record
            Other::NewSize => {
                assert!(!ran.saved);
                let b = self.budget();
                assert_eq!(b["max_bytes"], 100_000_000_000u64);
                assert!(b.get("last").is_none(), "{b}");
            }
        }
        assert_eq!(self.ids(), ids, "{other:?}: nothing may be pruned");
        assert!(
            self.archives().is_empty(),
            "{other:?}: {:?}",
            self.archives()
        );
        assert!(!self.home().join("pruning").exists(), "{other:?}");
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

#[test]
fn a_change_after_the_first_read_stops_the_check_before_it_plans() {
    let _g = serial();
    for other in OTHERS {
        let t = T::new();
        let ids = t.over_budget();
        let now = now_ms();
        let mut built = false;
        let ran = budget::check_seamed(
            t.home(),
            now,
            &t.folder(),
            Seams {
                // the check has read the budget and walked the folder and is about to ask
                // for the ledger
                walked: Some(&mut || t.meanwhile(other, now)),
                built: Some(&mut || built = true),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(
            !built,
            "{other:?}: the check built an archive for a budget that had already changed"
        );
        t.stopped(other, now, ran, &ids);
    }
}

#[test]
fn a_change_while_the_archive_is_built_stops_the_prune_at_its_final_step() {
    let _g = serial();
    for other in OTHERS {
        let t = T::new();
        let ids = t.over_budget();
        let now = now_ms();
        let mut seen = 0;
        let ran = budget::check_seamed(
            t.home(),
            now,
            &t.folder(),
            Seams {
                built: Some(&mut || {
                    // the archive is complete and in place. Nothing is deleted yet
                    seen = t.archives().len();
                    assert_eq!(t.ids(), ids);
                    t.meanwhile(other, now);
                }),
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(seen, 1, "{other:?}: the archive had been built");
        t.stopped(other, now, ran, &ids);
    }
}

/// records an 80 hour old session, prunes it into an archive outside the folder the check
/// uses and sets a budget that the restored session would be the first to go for. Returns
/// the archive and the id it holds.
fn archived_session(t: &T) -> (PathBuf, i64) {
    let s0 = t.write("s0", 80, 9);
    let aside = t.user.path().join("archives");
    fs::create_dir(&aside).unwrap();
    let out = t
        .cmd()
        .args(["prune", "--session", "s0", "--yes"])
        .env("FOOTPRINTS_TRASH_DIR", &aside)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let archive = fs::read_dir(&aside)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    (archive, s0)
}

#[test]
fn an_import_leaves_its_note_before_it_lets_the_ledger_go() {
    let _g = serial();
    let t = T::new();
    let (archive, s0) = archived_session(&t);
    let mut ids = t.over_budget();
    ids.insert(0, s0);
    let now = now_ms();
    let ran = budget::check_seamed(
        t.home(),
        now,
        &t.folder(),
        Seams {
            // the check read the budget before the import. Now the import runs to its end
            walked: Some(&mut || {
                let store = Store::open(t.home()).unwrap();
                prune::import(&store, &archive).unwrap();
                let line = budget::note_import_then(store, now, &mut || {
                    // the note is in the file while the import still holds the ledger, so
                    // no check can have the ledger to itself and not find the note
                    assert_eq!(t.budget()["import_ms"], now);
                    let err = Store::open_exclusive(t.home())
                        .err()
                        .expect("the import still has the ledger open");
                    assert!(err.is::<Busy>(), "{err:#}");
                });
                assert!(line.is_some_and(|l| l.contains("is still set")));
            }),
            ..Default::default()
        },
    )
    .unwrap();
    // the restored action is still there, though it is the oldest and the folder is over
    t.stopped(Other::Import, now, ran, &ids);
}

#[test]
fn a_check_cannot_prune_while_an_import_still_has_the_ledger() {
    let _g = serial();
    let t = T::new();
    let (archive, s0) = archived_session(&t);
    let mut ids = t.over_budget();
    ids.insert(0, s0);
    let now = now_ms();
    let mut importing = None;
    let ran = budget::check_seamed(
        t.home(),
        now,
        &t.folder(),
        Seams {
            // the import has restored its actions and saved its note but not finished
            walked: Some(&mut || {
                let store = Store::open(t.home()).unwrap();
                prune::import(&store, &archive).unwrap();
                assert!(budget::note_import_with(t.home(), now, &mut || {}).is_some());
                importing = Some(store);
            }),
            ..Default::default()
        },
    )
    .unwrap()
    .expect("the skip is recorded");
    assert_eq!(ran.check.done, Done::Skipped);
    assert_eq!(ran.check.reason.as_deref(), Some("ledger in use"));
    assert_eq!(t.ids(), ids);
    drop(importing);
    // once the import is over and the skipped check is due again, the note holds it back
    let later = now + HOUR_MS + 1;
    let ran = budget::check_with(t.home(), later, &t.folder(), &mut || {}).unwrap();
    assert!(ran.is_none(), "{ran:?}");
    assert_eq!(
        t.ids(),
        ids,
        "the restored action was pruned straight back out"
    );
    assert!(t.archives().is_empty());
}

/// one line on standard error that warns about the lock file and says how to fix it.
fn lock_warning(t: &T, lock: &Path, what: &str, fix: &str) {
    let out = t.ok(&["log"]);
    let err = stderr(&out);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with("footprints: warning: "), "{err}");
    assert!(err.contains(&lock.display().to_string()), "{err}");
    assert!(err.contains(what) && err.contains(fix), "{err}");
    // it is advice about one file, not the report of a check that failed half way
    assert!(!err.contains("check failed"), "{err}");
}

#[test]
fn a_budget_lock_that_cannot_be_opened_stops_the_check_and_the_budget_commands() {
    let _g = serial();
    let t = T::new();
    let ids = t.over_budget();
    let lock = t.home().join("locks").join("budget.lock");
    // a folder where the lock file belongs
    fs::create_dir_all(&lock).unwrap();
    let file = fs::read(t.budget_file()).unwrap();
    // the check prunes nothing and warns once, after every command, until the folder is gone
    for _ in 0..2 {
        lock_warning(&t, &lock, "is a folder", "Remove that folder yourself");
        assert_eq!(t.ids(), ids);
        assert!(t.archives().is_empty());
        assert!(!t.home().join("pruning").exists());
        assert_eq!(fs::read(t.budget_file()).unwrap(), file);
    }
    // neither budget command can change the budget and both say why, with the same fix
    for args in [&["budget", "off"][..], &["budget", "5MB"][..]] {
        let out = t.run(args);
        assert_eq!(out.status.code(), Some(3), "{args:?}: {}", stderr(&out));
        let err = stderr(&out);
        assert!(err.starts_with("footprints: refused: "), "{err}");
        assert!(err.contains(&lock.display().to_string()), "{err}");
        assert!(err.contains("Remove that folder yourself"), "{err}");
        assert_eq!(fs::read(t.budget_file()).unwrap(), file, "{args:?}");
    }
    // showing the budget needs no lock
    t.ok(&["budget"]);
    // with the folder gone the check runs and prunes as it would have
    fs::remove_dir(&lock).unwrap();
    let out = t.ok(&["log"]);
    assert!(
        stderr(&out).contains("pruned 2 action(s) from 2 session(s)"),
        "{}",
        stderr(&out)
    );
    assert_eq!(t.ids(), &ids[2..]);
}

#[cfg(unix)]
#[test]
fn a_budget_lock_this_account_may_not_write_is_named_the_same_way() {
    use std::os::unix::fs::PermissionsExt;
    let _g = serial();
    let t = T::new();
    let ids = t.over_budget();
    let lock = t.home().join("locks").join("budget.lock");
    fs::write(&lock, "").unwrap();
    fs::set_permissions(&lock, fs::Permissions::from_mode(0o400)).unwrap();
    if fs::OpenOptions::new().write(true).open(&lock).is_ok() {
        // running as root, where permissions do not apply
        return;
    }
    lock_warning(&t, &lock, "cannot be opened", "Remove that file yourself");
    assert_eq!(t.ids(), ids);
    assert!(t.archives().is_empty());
    let out = t.run(&["budget", "off"]);
    assert_eq!(out.status.code(), Some(3), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("Remove that file yourself"),
        "{}",
        stderr(&out)
    );
    assert!(t.budget_file().exists());
}
