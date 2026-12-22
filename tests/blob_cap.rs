//! `FOOTPRINTS_MAX_BLOB_BYTES` caps every blob footprints reads, its own manifests included. A
//! manifest the cap keeps it from reading is an error and never an empty list. These are the
//! two places where an empty list once lost data: a prune that archived only part of what its
//! rows named and a recover that closed a killed run while its staging area still held the
//! only copy of what the files were.

use serde_json::{Value, json};
use std::collections::BTreeSet;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

/// far below the size of any manifest these tests make.
const CAP: &str = "600";

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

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

    fn dir(&self) -> PathBuf {
        footprints::platform::canonical(self.work.path()).unwrap()
    }

    /// footprints with or without the cap set for it.
    fn cmd(&self, capped: bool) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_footprints"));
        c.env("FOOTPRINTS_HOME", self.home())
            .env("FOOTPRINTS_TRASH_DIR", self.trash.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("NO_COLOR", "1")
            .env_remove("FOOTPRINTS_MAX_BLOB_BYTES")
            .current_dir(self.dir())
            .stdin(Stdio::null());
        if capped {
            c.env("FOOTPRINTS_MAX_BLOB_BYTES", CAP);
        }
        c
    }

    fn run(&self, capped: bool, args: &[&str]) -> Output {
        self.cmd(capped).args(args).output().unwrap()
    }

    fn ok(&self, capped: bool, args: &[&str]) -> Output {
        let out = self.run(capped, args);
        assert!(
            out.status.success(),
            "footprints {args:?} failed: {}\n{}",
            text(&out.stdout),
            text(&out.stderr)
        );
        out
    }

    fn hook(&self, phase: &str, payload: &Value) {
        let mut child = self
            .cmd(false)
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
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert!(out.stderr.is_empty(), "{}", text(&out.stderr));
    }

    fn sql(&self) -> rusqlite::Connection {
        rusqlite::Connection::open(self.home().join("ledger.db")).unwrap()
    }

    fn ids(&self) -> Vec<i64> {
        let c = self.sql();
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
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

/// the blobs under a data folder or an archive, by hash.
fn blobs(root: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for shard in fs::read_dir(root.join("blobs")).unwrap() {
        let shard = shard.unwrap();
        if !shard.file_type().unwrap().is_dir() {
            continue;
        }
        for e in fs::read_dir(shard.path()).unwrap() {
            out.insert(format!(
                "{}{}",
                shard.file_name().to_string_lossy(),
                e.unwrap().file_name().to_string_lossy()
            ));
        }
    }
    out
}

/// the size a stored blob expands to.
fn expanded(home: &Path, hash: &str) -> usize {
    let p = home.join("blobs").join(&hash[..2]).join(&hash[2..]);
    zstd::decode_all(&fs::read(p).unwrap()[..]).unwrap().len()
}

#[test]
fn a_prune_under_a_cap_smaller_than_a_manifest_archives_and_deletes_nothing() {
    let t = T::new();
    let dir = t.dir();
    for i in 1..=12 {
        fs::write(dir.join(format!("f{i}.txt")), format!("file {i}\n")).unwrap();
    }
    // a run, whose manifest lists the files it staged, then a shell command through the hooks,
    // whose manifest also names a stored copy of every file
    t.ok(
        false,
        &[
            "run",
            "--session",
            "s-run",
            "--",
            "sh",
            "-c",
            "printf big > big.bin",
        ],
    );
    let bash = |event: &str| {
        json!({
            "session_id": "s-bash",
            "cwd": dir,
            "hook_event_name": event,
            "tool_name": "Bash",
            "tool_input": { "command": "printf x > f1.txt" },
            "tool_use_id": "tu_b",
        })
    };
    t.hook("pre", &bash("PreToolUse"));
    fs::write(dir.join("f1.txt"), "x").unwrap();
    t.hook("post", &bash("PostToolUse"));
    let aged = 3 * DAY_MS;
    t.sql()
        .execute_batch(&format!(
            "UPDATE actions SET time_ms = time_ms - {aged}, end_time_ms = end_time_ms - {aged}"
        ))
        .unwrap();
    let manifests: Vec<(i64, String)> = {
        let c = t.sql();
        let mut s = c
            .prepare("SELECT id, manifest_hash FROM actions WHERE manifest_hash IS NOT NULL")
            .unwrap();
        s.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    };
    assert_eq!(manifests.len(), 2, "the run and the shell command");
    for (_, m) in &manifests {
        assert!(expanded(t.home(), m) > CAP.parse().unwrap());
    }
    let first = manifests[0].0;
    let (ids, stored) = (t.ids(), blobs(t.home()));
    assert!(stored.len() >= 14, "{stored:?}");
    let unchanged = |what: &str| {
        assert_eq!(t.ids(), ids, "{what}: no action may go");
        assert_eq!(blobs(t.home()), stored, "{what}: no stored copy may go");
        assert!(t.archives().is_empty(), "{what}: no archive may be written");
        assert!(
            !t.home().join("pruning").exists(),
            "{what}: no build folder"
        );
    };
    let refusal = |err: &str| {
        assert!(
            err.contains(&format!(
                "action #{first} names a manifest that cannot be read"
            )),
            "{err}"
        );
        assert!(err.contains("FOOTPRINTS_MAX_BLOB_BYTES"), "{err}");
        assert!(err.contains("Nothing was pruned"), "{err}");
    };

    // the prune refuses whole, with and without --yes
    for args in [&["prune", "--all", "--yes"][..], &["prune", "--all"][..]] {
        let out = t.run(true, args);
        assert_eq!(
            out.status.code(),
            Some(3),
            "{args:?}: {}",
            text(&out.stderr)
        );
        let err = text(&out.stderr);
        assert!(err.starts_with("footprints: refused: "), "{err}");
        refusal(&err);
        unchanged("prune under the cap");
    }

    // setting a budget still works and says why its check would prune nothing
    let set = t.ok(true, &["budget", "1KB"]);
    let said = text(&set.stdout);
    assert!(said.contains("Size budget set to 1.0 KB"), "{said}");
    assert!(
        said.contains(&format!(
            "The next check would prune nothing: action #{first} names a manifest"
        )),
        "{said}"
    );
    // the automatic check skips with that reason and one warning
    let out = t.ok(true, &["log"]);
    let err = text(&out.stderr);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(
        err.starts_with("footprints: warning: the size budget check failed: "),
        "{err}"
    );
    refusal(&err);
    let budget: Value =
        serde_json::from_slice(&fs::read(t.home().join("budget.json")).unwrap()).unwrap();
    assert_eq!(budget["last"]["done"], "skipped");
    let reason = budget["last"]["reason"].as_str().unwrap();
    assert!(reason.starts_with("failed: "), "{reason}");
    refusal(reason);
    unchanged("the budget check under the cap");

    // with the cap lifted the same prune archives every copy and leaves none behind
    fs::remove_file(t.home().join("budget.json")).unwrap();
    let out = t.ok(false, &["prune", "--all", "--yes"]);
    assert!(
        text(&out.stdout).contains(&format!("Pruned {} action(s)", ids.len())),
        "{}",
        text(&out.stdout)
    );
    assert!(t.ids().is_empty());
    let archive = t.archives().remove(0);
    assert_eq!(
        blobs(&archive),
        stored,
        "the archive holds every stored copy"
    );
    assert!(blobs(t.home()).is_empty(), "{:?}", blobs(t.home()));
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

/// the id and status of the run recorded for `session`, with its staging folder if it has one.
fn run_row(t: &T, session: &str) -> (i64, String, Option<String>) {
    t.sql()
        .query_row(
            "SELECT id, status, staging FROM actions WHERE session = ?1 AND kind = 'command'",
            [session],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
        )
        .unwrap()
}

#[test]
fn a_recover_under_a_cap_keeps_the_run_and_its_staging_area_for_later() {
    let t = T::new();
    let dir = t.dir();
    for i in 1..=20 {
        fs::write(dir.join(format!("file{i}.txt")), format!("original {i}\n")).unwrap();
    }
    // a run that changes one file and is then killed before it can record anything. Its
    // command waits to be told to stop
    let waiter = Waiter::new();
    let mut wrapper = t
        .cmd(false)
        .args(["run", "--session", "killed", "--", "sh", "-c"])
        .arg(waiter.script("printf 'changed\\n' > file1.txt; ", "0.1"))
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(60);
    // the loop marks itself running only after the change, so once the mark is there the
    // change is made and the stop below cannot come before the loop looks for it
    while !waiter.running() {
        assert!(Instant::now() < deadline, "the run never changed the file");
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(fs::read(dir.join("file1.txt")).unwrap(), b"changed\n");
    wrapper.kill().unwrap();
    wrapper.wait().unwrap();
    // lets the command the dead wrapper left behind come to its end
    drop(waiter);

    let (id, status, staging) = run_row(&t, "killed");
    assert_eq!(status, "pending");
    let staging = PathBuf::from(staging.expect("a killed run keeps its staging area"));
    let staged = staging.join("file1.txt");
    assert_eq!(fs::read(&staged).unwrap(), b"original 1\n");
    let manifest: String = t
        .sql()
        .query_row(
            "SELECT manifest_hash FROM actions WHERE id = ?1",
            [id],
            |r| r.get(0),
        )
        .unwrap();
    assert!(expanded(t.home(), &manifest) > CAP.parse().unwrap());
    // old enough that the clean-up would take it for an area nothing refers to
    #[cfg(unix)]
    fs::File::open(&staging)
        .unwrap()
        .set_modified(std::time::SystemTime::now() - Duration::from_secs(2 * 3600))
        .unwrap();

    // under the cap the run is neither recorded nor closed and its staging area stays
    for _ in 0..2 {
        let out = t.ok(true, &["recover"]);
        let said = text(&out.stdout);
        assert_eq!(said.lines().count(), 1, "{said}");
        assert!(
            said.starts_with(&format!("#{id} was left for a later recover: ")),
            "{said}"
        );
        assert!(said.contains("FOOTPRINTS_MAX_BLOB_BYTES"), "{said}");
        assert!(said.contains("Its staging area is kept"), "{said}");
        let (_, status, now) = run_row(&t, "killed");
        assert_eq!(status, "pending", "the run is still to be recovered");
        assert_eq!(now.map(PathBuf::from), Some(staging.clone()));
        assert_eq!(
            fs::read(&staged).unwrap(),
            b"original 1\n",
            "the only copy of what the file was is still there"
        );
    }

    // with the cap lifted the same run is recovered in full
    let out = t.ok(false, &["recover"]);
    let said = text(&out.stdout);
    assert!(
        said.contains(&format!("recovered #{id} from an interrupted run")),
        "{said}"
    );
    let (_, status, now) = run_row(&t, "killed");
    assert_eq!(status, "recorded");
    assert_eq!(now, None);
    assert!(
        !staging.exists(),
        "a recovered run's staging area is removed"
    );
    // and the change it made can be undone to the exact bytes
    let target = dir.join("file1.txt");
    let change: i64 = t
        .sql()
        .query_row(
            "SELECT id FROM actions WHERE kind = 'file_write' AND target = ?1",
            [target.to_string_lossy().into_owned()],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(fs::read(&target).unwrap(), b"changed\n");
    t.ok(false, &["undo", &change.to_string()]);
    assert_eq!(fs::read(&target).unwrap(), b"original 1\n");
}
