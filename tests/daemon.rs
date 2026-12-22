//! the whole-machine daemon, run for a few seconds over a temporary root.

mod common;

use common::{Env, id};
use std::fs;
use std::io::{BufRead, BufReader};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

/// starts the daemon and waits until its watchers are in place.
fn start(env: &Env, root: &str, extra: &[&str], seconds: u64) -> Child {
    spawn(env, &[root], extra, Some(seconds)).0
}

/// the daemon command over `roots`, running until `seconds` pass or, with None, until it is
/// asked to stop.
fn daemon_cmd(env: &Env, roots: &[&str], extra: &[&str], seconds: Option<u64>) -> Command {
    let mut cmd = env.cmd();
    cmd.arg("daemon");
    for r in roots {
        cmd.args(["--root", r]);
    }
    if let Some(s) = seconds {
        cmd.args(["--seconds", &s.to_string()]);
    }
    cmd.args(extra).stderr(Stdio::piped());
    cmd
}

fn spawn(env: &Env, roots: &[&str], extra: &[&str], seconds: Option<u64>) -> (Child, String) {
    ready(daemon_cmd(env, roots, extra, seconds).spawn().unwrap())
}

/// waits for the line the daemon prints once its watchers are in place and returns it.
fn ready(mut child: Child) -> (Child, String) {
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            err.read_line(&mut line).unwrap() > 0,
            "the daemon exited before it was ready"
        );
        if line.contains("daemon recording changes") {
            break;
        }
    }
    // keep reading so the daemon never blocks on a full pipe
    std::thread::spawn(move || for _ in err.lines() {});
    // FSEvents can deliver events from just before the stream started, so changes begin a
    // moment later. There is nothing in the ledger or on disk to wait on for this
    std::thread::sleep(Duration::from_millis(500));
    (child, line)
}

/// polls `done` for up to ten seconds, so a slow runner gets time without a fixed sleep.
fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let end = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < end, "timed out waiting for {what}");
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// every file row of the ledger as (kind, target).
fn file_rows(env: &Env) -> Vec<(String, String)> {
    env.log()
        .into_iter()
        .filter(|a| a["kind"].as_str().unwrap().starts_with("file_"))
        .map(|a| {
            (
                a["kind"].as_str().unwrap().to_string(),
                a["target"].as_str().unwrap().to_string(),
            )
        })
        .collect()
}

fn finish(mut child: Child) {
    assert!(child.wait().unwrap().success());
}

/// a daemon that runs until `stop`. Unix has no deadline and is ended with SIGTERM once the
/// test has seen its rows. Windows has no signal to send from here, so it gets a deadline
/// long enough to run out only after the test has waited for its rows.
fn spawn_until_stopped(env: &Env, roots: &[&str], extra: &[&str]) -> Child {
    let seconds = if cfg!(windows) { Some(20) } else { None };
    spawn(env, roots, extra, seconds).0
}

/// ends a daemon from `spawn_until_stopped` and checks it stopped cleanly.
fn stop(d: Child) {
    #[cfg(unix)]
    let status = stop_with(d, libc::SIGTERM);
    #[cfg(not(unix))]
    let status = exit_of(d, Duration::from_secs(40));
    assert!(status.success(), "{status:?}");
}

/// sends `sig` and waits for the daemon to exit.
#[cfg(unix)]
fn stop_with(d: Child, sig: libc::c_int) -> std::process::ExitStatus {
    // SAFETY: the pid is a child of this test that has not been waited for yet
    assert_eq!(unsafe { libc::kill(d.id() as libc::pid_t, sig) }, 0);
    exit_of(d, Duration::from_secs(10))
}

fn exit_of(mut d: Child, within: Duration) -> std::process::ExitStatus {
    let end = Instant::now() + within;
    loop {
        if let Some(s) = d.try_wait().unwrap() {
            return s;
        }
        if Instant::now() > end {
            d.kill().unwrap();
            panic!("the daemon did not stop");
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// true once the ledger has a row of `kind` for `path`.
fn has_row(env: &Env, kind: &str, path: &std::path::Path) -> bool {
    let p = path.to_string_lossy();
    file_rows(env).iter().any(|(k, t)| k == kind && *t == *p)
}

#[test]
fn daemon_with_a_snapshot_records_any_process_and_undo_restores_bytes() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    fs::write(env.path("root/edit.txt"), "before\n").unwrap();
    fs::write(env.path("root/doomed.bin"), [0u8, 1, 2, 255]).unwrap();
    let d = start(&env, "root", &["--snapshot"], 5);
    fs::write(env.path("root/edit.txt"), "after\n").unwrap();
    fs::write(env.path("root/new.txt"), "fresh\n").unwrap();
    fs::remove_file(env.path("root/doomed.bin")).unwrap();
    finish(d);

    let log = env.log();
    assert_eq!(log[0]["kind"], "command");
    assert_eq!(log[0]["status"], "recorded");
    assert!(log.iter().all(|a| a["agent"] == "unknown"));
    let edit = env.find("file_write", &env.path("root/edit.txt"));
    let new = env.find("file_create", &env.path("root/new.txt"));
    let gone = env.find("file_delete", &env.path("root/doomed.bin"));
    for a in [&edit, &new, &gone] {
        assert_eq!(a["reversible"], true, "{a}");
        assert_eq!(a["parent_id"], log[0]["id"]);
    }
    env.ok(&["undo", &id(&edit)]);
    env.ok(&["undo", &id(&new)]);
    env.ok(&["undo", &id(&gone)]);
    assert_eq!(
        fs::read_to_string(env.path("root/edit.txt")).unwrap(),
        "before\n"
    );
    assert!(!env.path("root/new.txt").exists());
    assert_eq!(
        fs::read(env.path("root/doomed.bin")).unwrap(),
        [0u8, 1, 2, 255]
    );
}

#[test]
fn without_a_snapshot_only_a_second_change_is_reversible() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    fs::write(env.path("root/f.txt"), "v0\n").unwrap();
    let d = start(&env, "root", &[], 8);
    fs::write(env.path("root/f.txt"), "v1\n").unwrap();
    // the second write only has a pre-image once the daemon has recorded the first
    wait_until("the first change to be recorded", || {
        file_rows(&env).iter().any(|(k, _)| k == "file_write")
    });
    fs::write(env.path("root/f.txt"), "v2\n").unwrap();
    finish(d);
    let changes: Vec<_> = env
        .log()
        .into_iter()
        .filter(|a| a["kind"] == "file_write")
        .collect();
    assert_eq!(changes.len(), 2, "{changes:?}");
    assert_eq!(changes[0]["reversible"], false);
    assert!(
        changes[0]["note"]
            .as_str()
            .unwrap()
            .contains("no pre-image")
    );
    assert_eq!(changes[1]["reversible"], true);
    env.ok(&["undo", &id(&changes[1])]);
    assert_eq!(fs::read_to_string(env.path("root/f.txt")).unwrap(), "v1\n");
}

#[test]
fn a_change_the_wrapper_records_is_joined_not_duplicated() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    fs::write(env.path("root/a.txt"), "one\n").unwrap();
    let d = spawn_until_stopped(&env, &["root"], &["--snapshot"]);
    env.ok(&[
        "run",
        "--dir",
        "root",
        "--agent",
        "demo",
        "--",
        "sh",
        "-c",
        "echo two > a.txt",
    ]);
    // the join leaves no row of its own, so a later plain write stands in for it: the daemon
    // takes events in order, so once this one has its row the wrapper's change was handled
    let marker = env.path("root/marker.txt");
    fs::write(&marker, "m\n").unwrap();
    wait_until("the marker row", || has_row(&env, "file_create", &marker));
    stop(d);
    let log = env.log();
    let a = env.path("root/a.txt");
    let a = a.to_string_lossy();
    let writes: Vec<_> = log
        .iter()
        .filter(|r| r["kind"] == "file_write" && r["target"] == *a)
        .collect();
    assert_eq!(writes.len(), 1, "{log:?}");
    assert_eq!(writes[0]["agent"], "demo");
    let daemon = log.iter().find(|r| r["tool"] == "daemon").unwrap();
    let note = daemon["note"].as_str().unwrap();
    assert!(
        note.starts_with("1 change(s) recorded and 1 already recorded"),
        "{note}"
    );
}

#[test]
fn a_second_daemon_on_the_same_ledger_is_refused() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    let d = start(&env, "root", &[], 3);
    let out = env.run(&["daemon", "--root", "root", "--seconds", "1"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("already recording"));
    finish(d);
}

#[test]
fn platform_only_sources_are_refused_elsewhere() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    let mut flags = Vec::new();
    if !cfg!(target_os = "linux") {
        flags.push(("--fanotify", "--fanotify is only available on Linux"));
    }
    if !cfg!(windows) {
        flags.push(("--usn", "--usn is only available on Windows"));
    }
    if cfg!(target_os = "macos") {
        assert_eq!(flags.len(), 2, "macOS has neither source");
    }
    for (flag, message) in flags {
        let out = env.run(&["daemon", "--root", "root", "--seconds", "1", flag]);
        assert_eq!(out.status.code(), Some(1), "{flag}");
        let err = String::from_utf8_lossy(&out.stderr);
        assert!(err.contains(message), "{flag}: {err}");
    }
    assert!(env.log().is_empty(), "a refused start records nothing");
}

/// the number of events the parent row says the daemon read.
#[cfg(windows)]
fn event_count(env: &Env) -> u64 {
    let log = env.log();
    let parent = log.iter().find(|a| a["tool"] == "daemon").unwrap();
    let note = parent["note"].as_str().unwrap();
    let before = note.split(" event(s)").next().unwrap();
    before.rsplit(' ').next().unwrap().parse().unwrap()
}

#[cfg(windows)]
#[test]
fn usn_journal_reader_runs_when_the_volume_can_be_opened() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    // CI runners are administrators; elsewhere opening the volume fails and that is reported
    let probe = env.run(&["daemon", "--root", "root", "--seconds", "1", "--usn"]);
    if !probe.status.success() {
        let err = String::from_utf8_lossy(&probe.stderr);
        assert!(
            std::env::var_os("GITHUB_ACTIONS").is_none(),
            "GitHub runners are administrators, so the journal must open there: {err}"
        );
        assert!(err.contains("administrator"), "{err}");
        return;
    }
    // the same change with notify alone, for the event count to compare against
    let plain = Env::new();
    fs::create_dir(plain.path("root")).unwrap();
    let (d, _) = spawn(&plain, &["root"], &["--snapshot"], Some(4));
    fs::write(plain.path("root/u.txt"), "usn\n").unwrap();
    finish(d);
    let notify_only = event_count(&plain);

    let (d, line) = spawn(&env, &["root"], &["--snapshot", "--usn"], Some(4));
    assert!(line.contains("(notify, usn)"), "{line}");
    fs::write(env.path("root/u.txt"), "usn\n").unwrap();
    finish(d);
    let a = env.find("file_create", &env.path("root/u.txt"));
    assert_eq!(a["reversible"], true);
    // notify alone reports the same create, so only extra events prove the journal is read
    let with_usn = event_count(&env);
    assert!(
        with_usn > notify_only,
        "{with_usn} events with the journal, {notify_only} without"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn fanotify_without_the_capability_is_reported() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    let out = env.run(&["daemon", "--root", "root", "--seconds", "1", "--fanotify"]);
    let err = String::from_utf8_lossy(&out.stderr);
    if out.status.success() {
        // running with CAP_SYS_ADMIN, where fanotify works and is named as a source
        assert!(err.contains("(notify, fanotify)"), "{err}");
    } else {
        assert_eq!(out.status.code(), Some(1), "{err}");
        assert!(err.contains("CAP_SYS_ADMIN"), "{err}");
        assert!(env.log().is_empty(), "a refused start records nothing");
    }
}

#[test]
fn a_file_moved_in_from_outside_survives_a_session_undo() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    fs::write(env.path("outside.txt"), "the only copy\n").unwrap();
    // an existing file, last written an hour ago
    fs::File::options()
        .write(true)
        .open(env.path("outside.txt"))
        .unwrap()
        .set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    let d = start(&env, "root", &["--snapshot"], 4);
    fs::rename(env.path("outside.txt"), env.path("root/moved.txt")).unwrap();
    finish(d);
    let moved = env.find("file_create", &env.path("root/moved.txt"));
    assert_eq!(moved["reversible"], false, "{moved}");
    let session = moved["session"].as_str().unwrap().to_string();
    env.ok(&["undo", "--session", &session]);
    assert_eq!(
        fs::read_to_string(env.path("root/moved.txt")).unwrap(),
        "the only copy\n"
    );
}

#[test]
fn a_root_inside_a_folder_named_like_a_skipped_one_is_recorded() {
    // issue 64: a project under ~/work/target or a clone kept inside a .git folder was
    // watched but nothing in it was ever recorded
    let env = Env::new();
    let names = ["target", ".git", "node_modules"];
    let roots: Vec<String> = names.iter().map(|n| format!("{n}/app")).collect();
    for r in &roots {
        fs::create_dir_all(env.path(r)).unwrap();
        fs::write(env.path(&format!("{r}/a.txt")), "one\n").unwrap();
    }
    let refs: Vec<&str> = roots.iter().map(String::as_str).collect();
    let d = spawn_until_stopped(&env, &refs, &["--snapshot"]);
    for r in &roots {
        fs::write(env.path(&format!("{r}/a.txt")), "two\n").unwrap();
    }
    wait_until("a row for every root", || {
        roots
            .iter()
            .all(|r| has_row(&env, "file_write", &env.path(&format!("{r}/a.txt"))))
    });
    stop(d);
    for r in &roots {
        let f = env.path(&format!("{r}/a.txt"));
        let a = env.find("file_write", &f);
        assert_eq!(a["reversible"], true, "{a}");
        env.ok(&["undo", &id(&a)]);
        assert_eq!(fs::read(&f).unwrap(), b"one\n", "{r}");
    }
}

#[test]
fn skipped_folders_below_a_root_are_still_ignored() {
    // the root itself sits under a folder named target, which must not stop the skipping
    // of the same names inside it
    let env = Env::new();
    let root = "target/app";
    for sub in ["node_modules/dep", ".git", "target/debug"] {
        fs::create_dir_all(env.path(&format!("{root}/{sub}"))).unwrap();
    }
    fs::write(env.path(&format!("{root}/a.txt")), "one\n").unwrap();
    let d = spawn_until_stopped(&env, &[root], &["--snapshot"]);
    // the skipped files are written first, so by the time the last write has its row any
    // event for them has long been seen
    for f in [
        "node_modules/dep/index.js",
        ".git/HEAD",
        "target/debug/out.o",
    ] {
        fs::write(env.path(&format!("{root}/{f}")), "two\n").unwrap();
    }
    let a = env.path(&format!("{root}/a.txt"));
    fs::write(&a, "two\n").unwrap();
    wait_until("the a.txt row", || has_row(&env, "file_write", &a));
    // stopping records anything still settling, so a stray row would show up here too
    stop(d);
    assert_eq!(
        file_rows(&env),
        vec![("file_write".to_string(), a.to_string_lossy().into_owned())]
    );
}

#[test]
fn daemon_refuses_bad_roots() {
    let env = Env::new();
    fs::write(env.path("plain.txt"), "not a folder\n").unwrap();
    let home = footprints::platform::canonical(env.home.path()).unwrap();
    let inside = home.join("blobs");
    let cases = [
        (env.path("missing"), "does not exist"),
        (env.path("plain.txt"), "is not a directory"),
        (inside.clone(), "is inside the footprints data directory"),
    ];
    // make sure the data folder exists, so the last root is refused for where it is
    env.ok(&["log"]);
    assert!(inside.is_dir());
    for (root, message) in &cases {
        let r = root.to_string_lossy();
        let out = env.run(&["daemon", "--root", &r, "--seconds", "1"]);
        let err = String::from_utf8_lossy(&out.stderr);
        assert_eq!(out.status.code(), Some(1), "{r}: {err}");
        assert!(err.contains(message), "{r}: {err}");
    }
    assert!(env.log().is_empty(), "a refused start records nothing");
    assert_eq!(fs::read(env.path("plain.txt")).unwrap(), b"not a folder\n");
}

#[test]
fn two_roots_are_both_recorded() {
    let env = Env::new();
    for r in ["one", "two"] {
        fs::create_dir(env.path(r)).unwrap();
        fs::write(env.path(&format!("{r}/f.txt")), format!("{r} before\n")).unwrap();
    }
    let seconds = if cfg!(windows) { Some(20) } else { None };
    let (d, line) = spawn(&env, &["one", "two"], &["--snapshot"], seconds);
    assert!(line.contains("under 2 root(s)"), "{line}");
    for r in ["one", "two"] {
        fs::write(env.path(&format!("{r}/f.txt")), "after\n").unwrap();
    }
    wait_until("a row for both roots", || {
        ["one", "two"]
            .iter()
            .all(|r| has_row(&env, "file_write", &env.path(&format!("{r}/f.txt"))))
    });
    stop(d);
    for r in ["one", "two"] {
        let f = env.path(&format!("{r}/f.txt"));
        let a = env.find("file_write", &f);
        env.ok(&["undo", &id(&a)]);
        assert_eq!(fs::read(&f).unwrap(), format!("{r} before\n").as_bytes());
    }
}

#[test]
fn daemon_snapshot_refuses_over_the_file_cap() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    for n in 0..3 {
        fs::write(env.path(&format!("root/{n}.txt")), "x\n").unwrap();
    }
    let out = env
        .cmd()
        .env("FOOTPRINTS_MAX_FILES", "2")
        .args(["daemon", "--root", "root", "--snapshot", "--seconds", "1"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("more than 2 files"), "{err}");
    assert!(
        err.contains("--snapshot cannot take a complete pre-image"),
        "{err}"
    );
    // the refused start leaves no daemon behind that a later one would call killed
    assert!(env.log().is_empty(), "{:?}", env.log());
    // and without --snapshot the same root is accepted
    let (d, _) = spawn(&env, &["root"], &[], Some(1));
    finish(d);
}

#[test]
fn a_killed_daemon_is_closed_by_the_next_one() {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    let (mut first, _) = spawn(&env, &["root"], &[], None);
    first.kill().unwrap();
    first.wait().unwrap();
    let log = env.log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["status"], "pending");
    let killed = id(&log[0]);

    let (d, _) = spawn(&env, &["root"], &[], Some(1));
    finish(d);
    let log = env.log();
    let row = log.iter().find(|a| id(a) == killed).unwrap();
    assert_eq!(row["status"], "recorded", "{row}");
    assert!(row["end_time_ms"].as_i64().is_some(), "{row}");
    assert!(
        row["note"]
            .as_str()
            .unwrap()
            .contains("stopped without shutting down cleanly"),
        "{row}"
    );
    let next = log
        .iter()
        .find(|a| a["tool"] == "daemon" && id(a) != killed)
        .unwrap();
    assert!(
        !next["note"]
            .as_str()
            .unwrap()
            .contains("without shutting down"),
        "{next}"
    );
}

/// a daemon started without --seconds stops cleanly on `sig`, keeping what it recorded.
#[cfg(unix)]
fn stops_cleanly_on(sig: libc::c_int) {
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    fs::write(env.path("root/f.txt"), "before\n").unwrap();
    let (d, _) = spawn(&env, &["root"], &["--snapshot"], None);
    fs::write(env.path("root/f.txt"), "after\n").unwrap();
    wait_until("the change to be recorded", || !file_rows(&env).is_empty());
    let status = stop_with(d, sig);
    assert!(status.success(), "signal {sig}: {status:?}");
    let log = env.log();
    let parent = log.iter().find(|a| a["tool"] == "daemon").unwrap();
    assert_eq!(parent["status"], "recorded", "{parent}");
    let note = parent["note"].as_str().unwrap();
    assert!(note.starts_with("1 change(s) recorded"), "{note}");
    assert!(!note.contains("stopped early"), "{note}");
    let a = env.find("file_write", &env.path("root/f.txt"));
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read(env.path("root/f.txt")).unwrap(), b"before\n");
}

#[cfg(unix)]
#[test]
fn sigterm_stops_the_daemon_after_recording() {
    stops_cleanly_on(libc::SIGTERM);
}

#[cfg(unix)]
#[test]
fn sigint_stops_the_daemon_after_recording() {
    stops_cleanly_on(libc::SIGINT);
}

#[cfg(unix)]
#[test]
fn an_empty_home_is_not_a_data_folder() {
    // with FOOTPRINTS_HOME unset an empty HOME once put the ledger under ./.local in the
    // folder the daemon was started from
    let env = Env::new();
    let out = env
        .cmd()
        .env_remove("FOOTPRINTS_HOME")
        .env("HOME", "")
        .args(["daemon", "--root", ".", "--seconds", "1"])
        .output()
        .unwrap();
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(
        !env.dir().join(".local").exists(),
        "a ledger was made in the working folder"
    );
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert_eq!(
        err,
        "footprints: error: HOME is not set and FOOTPRINTS_HOME is empty\n"
    );
    assert_eq!(fs::read_dir(env.dir()).unwrap().count(), 0);
}
