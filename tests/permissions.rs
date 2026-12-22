//! every file footprints writes holds or describes copies of user files, so each one is 0600
//! and each folder 0700 whatever umask footprints was started under. The binary is started
//! through `sh` with a loose umask, then the data folder, a copy of it taken during a run, the
//! archive folder and the export file are walked.
//!
//! one test here changes the umask of this whole process. It also holds a `Store` while it
//! does. Every test takes the lock below first, so no other test starts a child or creates a
//! file meanwhile.

#![cfg(unix)]

use footprints::store::{Action, Kind, Store};
use serde_json::json;
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

/// every entry under `dir`, including `dir` itself, that is not 0700 for a folder or 0600 for
/// a file, with the number of files seen.
fn loose_entries(dir: &Path) -> (Vec<String>, usize) {
    fn walk(p: &Path, loose: &mut Vec<String>, files: &mut usize) {
        let md = fs::symlink_metadata(p).unwrap();
        let mode = md.permissions().mode() & 0o7777;
        if md.is_dir() {
            if mode != 0o700 {
                loose.push(format!("{} is {mode:o}", p.display()));
            }
            for e in fs::read_dir(p).unwrap() {
                walk(&e.unwrap().path(), loose, files);
            }
        } else {
            *files += 1;
            if mode != 0o600 {
                loose.push(format!("{} is {mode:o}", p.display()));
            }
        }
    }
    let mut loose = Vec::new();
    let mut files = 0;
    walk(dir, &mut loose, &mut files);
    (loose, files)
}

/// the names of every entry under `dir`, relative to it.
fn names(dir: &Path) -> Vec<String> {
    fn walk(root: &Path, p: &Path, out: &mut Vec<String>) {
        for e in fs::read_dir(p).unwrap() {
            let e = e.unwrap();
            out.push(e.path().strip_prefix(root).unwrap().display().to_string());
            if e.file_type().unwrap().is_dir() {
                walk(root, &e.path(), out);
            }
        }
    }
    let mut out = Vec::new();
    walk(dir, dir, &mut out);
    out.sort();
    out
}

struct T {
    _root: tempfile::TempDir,
    /// made by footprints itself, so its own mode is checked too
    home: PathBuf,
    /// made by footprints itself when the first archive goes there
    archives: PathBuf,
    user: PathBuf,
    work: PathBuf,
    umask: &'static str,
}

impl T {
    fn new(umask: &'static str) -> T {
        let root = tempfile::tempdir().unwrap();
        let r = footprints::platform::canonical(root.path()).unwrap();
        let (user, work) = (r.join("user"), r.join("work"));
        fs::create_dir(&user).unwrap();
        fs::create_dir(&work).unwrap();
        T {
            home: r.join("data"),
            archives: r.join("archives"),
            user,
            work,
            umask,
            _root: root,
        }
    }

    /// footprints started by a shell that set the loose umask first.
    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c")
            .arg(format!("umask {}; exec \"$0\" \"$@\"", self.umask))
            .arg(env!("CARGO_BIN_EXE_footprints"))
            .args(args)
            .env("FOOTPRINTS_HOME", &self.home)
            .env("FOOTPRINTS_TRASH_DIR", &self.archives)
            .env("HOME", &self.user)
            .env("USERPROFILE", &self.user)
            .env("XDG_DATA_HOME", self.user.join("xdg"))
            .env("NO_COLOR", "1")
            .current_dir(&self.work);
        c
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.cmd(args).stdin(Stdio::null()).output().unwrap();
        assert!(
            out.status.success(),
            "footprints {args:?} under umask {}: {}\n{}",
            self.umask,
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn hook(&self, phase: &str, body: &serde_json::Value) {
        let mut child = self
            .cmd(&["hook", phase])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.to_string().as_bytes())
            .unwrap();
        let out = child.wait_with_output().unwrap();
        assert!(out.status.success());
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
}

/// run, a hook pair, a short daemon, the budget, `prune --yes` into a folder and `export -o`,
/// all under `umask`, then every folder and file they made is checked.
fn everything_is_private_under(umask: &'static str) {
    let t = T::new(umask);
    fs::write(t.work.join("b.txt"), "b before\n").unwrap();
    // a copy of the data folder taken while the run is going, so the run's lock file, its
    // staging copies and the WAL files of an open ledger are checked as well. `cp -p` keeps
    // each mode as it was
    let during = t.user.join("during");
    let script = format!(
        "echo new > a.txt; echo b after > b.txt; cp -Rp \"$FOOTPRINTS_HOME\" '{}'",
        during.display()
    );
    t.ok(&["run", "--session", "perm", "--", "sh", "-c", &script]);
    // the wrapped command itself got the caller's umask back, so its own file follows it
    let want = 0o666 & !u32::from_str_radix(umask, 8).unwrap();
    let made = fs::metadata(t.work.join("a.txt"))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    assert_eq!(
        made, want,
        "the command's own file follows the caller's umask"
    );

    let file = t.work.join("c.txt");
    let call = |event: &str| {
        json!({
            "session_id": "perm-hook",
            "cwd": t.work,
            "hook_event_name": event,
            "tool_name": "Write",
            "tool_input": { "file_path": file, "content": "c\n" },
            "tool_use_id": "tu_perm",
        })
    };
    t.hook("pre", &call("PreToolUse"));
    fs::write(&file, "c\n").unwrap();
    t.hook("post", &call("PostToolUse"));

    let root = t.work.to_str().unwrap();
    t.ok(&["daemon", "--root", root, "--seconds", "1"]);
    t.ok(&["budget", "1GB"]);
    t.ok(&["log"]);
    let export = t.user.join("export.json");
    t.ok(&["export", "--otel", "-o", export.to_str().unwrap()]);
    let pruned = t.ok(&["prune", "--session", "perm", "--yes"]);
    assert!(
        String::from_utf8_lossy(&pruned.stdout).contains("Pruned"),
        "{}",
        String::from_utf8_lossy(&pruned.stdout)
    );

    let have = names(&t.home);
    for want in [
        "ledger.db",
        "blobs",
        "locks",
        "locks/ledger.lock",
        "locks/budget.lock",
        "budget.json",
    ] {
        assert!(have.iter().any(|n| n == want), "no {want} in {have:?}");
    }
    let seen = names(&during);
    assert!(
        seen.iter().any(|n| n.starts_with("staging")),
        "the copy was taken during the run: {seen:?}"
    );
    assert!(
        seen.iter()
            .any(|n| n.starts_with("locks/") && n.ends_with(".lock") && n != "locks/ledger.lock"),
        "the run's own lock file: {seen:?}"
    );
    let archive = fs::read_dir(&t.archives)
        .unwrap()
        .next()
        .expect("an archive")
        .unwrap()
        .path();
    for name in ["ledger.db", "README.txt", "blobs"] {
        assert!(archive.join(name).exists(), "{name}");
    }

    let mut loose = Vec::new();
    let mut files = 0;
    for dir in [&t.home, &during, &t.archives] {
        let (l, n) = loose_entries(dir);
        loose.extend(l);
        files += n;
    }
    let (l, _) = loose_entries(&export);
    loose.extend(l);
    assert!(loose.is_empty(), "under umask {umask}: {loose:#?}");
    assert!(files >= 10, "{files} files checked");
}

#[test]
fn every_file_footprints_creates_is_private_under_umask_022() {
    let _serial = serial();
    everything_is_private_under("022");
}

#[test]
fn every_file_footprints_creates_is_private_under_umask_000() {
    let _serial = serial();
    everything_is_private_under("000");
}

/// puts the umask back when the test ends, even when it fails.
struct Umask(libc::mode_t);

impl Umask {
    fn set(mask: libc::mode_t) -> Umask {
        // SAFETY: umask only changes this process's file creation mask and cannot fail
        Umask(unsafe { libc::umask(mask) })
    }
}

impl Drop for Umask {
    fn drop(&mut self) {
        // SAFETY: as above
        unsafe { libc::umask(self.0) };
    }
}

/// the menu bar app opens the ledger through the library and never tightens its umask, so
/// the library must make every file private by itself.
#[test]
fn a_store_opened_by_a_library_user_under_a_loose_umask_is_private() {
    let _serial = serial();
    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("data");
    let _mask = Umask::set(0o022);
    let store = Store::open(&home).unwrap();
    let mut a = Action::new("app", "s", Kind::FileWrite, "/demo/f");
    a.pre_hash = Some(store.blobs.put(b"library before\n").unwrap());
    a.post_hash = Some(store.blobs.put(b"library after\n").unwrap());
    a.reversible = true;
    store.insert(&a).unwrap();
    // checked while the ledger is still open, so its WAL files are there too
    let have = names(&home);
    for want in ["ledger.db", "ledger.db-wal", "locks/ledger.lock"] {
        assert!(have.iter().any(|n| n == want), "no {want} in {have:?}");
    }
    let (loose, files) = loose_entries(&home);
    assert!(loose.is_empty(), "{loose:#?}");
    assert!(files >= 5, "{files} files checked");
    drop(store);
}
