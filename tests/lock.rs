//! the ledger lock goes with the process that holds it: a `footprints run` that is killed
//! while it has the ledger open never leaves a prune refused for good.
//!
//! every folder footprints could reach (its data folder, the archive folder and the home
//! folder) is a temporary one. The test holds a `Store` in this process to set the ledger up,
//! so it takes the process-wide lock below before it starts any child.

use footprints::store::{Action, Kind, Store};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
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
            .current_dir(self.dir())
            .stdin(Stdio::null());
        c
    }

    fn output(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn ids(&self) -> Vec<i64> {
        let out = self.output(&["log", "--all", "--json"]);
        assert!(out.status.success());
        let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        v.as_array()
            .unwrap()
            .iter()
            .map(|a| a["id"].as_i64().unwrap())
            .collect()
    }

    fn archives(&self) -> Vec<PathBuf> {
        fs::read_dir(self.trash.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect()
    }
}

/// waits up to ten seconds for `done`, failing the test with `what` if it never comes.
fn wait_for(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(20));
    }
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

/// the wrapper and the loop it started. On drop the wrapper is killed if it still runs, then
/// the loop is stopped, however the test ended.
struct Wrapped {
    child: Child,
    waiter: Waiter,
}

impl Drop for Wrapped {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn a_killed_run_gives_the_ledger_lock_back() {
    let _serial = serial();
    let t = T::new();
    let old = {
        let store = Store::open(t.home()).unwrap();
        let mut a = Action::new("demo", "old", Kind::Command, "echo old");
        a.time_ms = footprints::store::now_ms() - 40 * DAY_MS;
        a.end_time_ms = Some(a.time_ms);
        store.insert(&a).unwrap()
    };
    // the wrapped command marks itself running, then waits for the test to let it go
    let waiter = Waiter::new();
    let script = waiter.script("", "0.05");
    let mut run = Wrapped {
        child: t
            .cmd()
            .args(["run", "--session", "killed", "--", "sh", "-c", &script])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap(),
        waiter,
    };
    wait_for("the wrapped command to start", || run.waiter.running());

    // while the wrapper is alive it holds the ledger, so the prune is refused
    let out = t.output(&["prune", "--all", "--yes"]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(err.contains("refused: another footprints process"), "{err}");
    assert!(t.archives().is_empty());

    run.child.kill().unwrap();
    run.child.wait().unwrap();

    // the hold went with the process, even though the command it started is still running:
    // the next prune goes ahead and keeps the killed run's session for `footprints recover`
    let out = t.output(&["prune", "--all", "--yes"]);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("Kept 1 session(s) still being recorded: killed"),
        "{text}"
    );
    assert!(!t.ids().contains(&old));
    assert_eq!(t.archives().len(), 1);
    // on Unix the loop is known to outlive the wrapper, so the lock was free while it ran
    if cfg!(unix) {
        assert!(run.waiter.running(), "the command outlived its wrapper");
    }
    drop(run);
}
