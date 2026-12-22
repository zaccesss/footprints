//! paths a recorder cannot look at or read: a folder a command locked or a file with mode 000.
//! The shell hook and `footprints run` name each one in the command's note and finish the
//! command, so it is never left pending and the paths after it are not lost. A run that
//! cannot be finished is left for a later recover and never stops another run. Every test
//! takes one process-wide lock, since some hold the ledger in this process while others
//! start a footprints child.
#![cfg(unix)]

mod common;

use common::{Env, id};
use serde_json::{Value, json};
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard};

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

const LOCK_FOLDER: &str = "echo a1 > aa.txt; echo z1 > zz.txt; chmod 000 sub";
const LOCK_FILE: &str = "echo a1 > aa.txt; echo b1 > bb.txt; chmod 000 bb.txt; echo z1 > zz.txt";

/// gives a path its mode back when the test ends, even on a failed assertion, so the
/// temporary folder can be removed.
struct Unlock(Vec<PathBuf>);

impl Drop for Unlock {
    fn drop(&mut self) {
        for p in &self.0 {
            let mode = if p.is_dir() || p.extension().is_none() {
                0o755
            } else {
                0o644
            };
            let _ = fs::set_permissions(p, fs::Permissions::from_mode(mode));
        }
    }
}

/// aa.txt, bb.txt, zz.txt and sub/f.txt as they were before the command.
fn tree(env: &Env) -> Unlock {
    fs::write(env.path("aa.txt"), "a0\n").unwrap();
    fs::write(env.path("bb.txt"), "b0\n").unwrap();
    fs::write(env.path("zz.txt"), "z0\n").unwrap();
    fs::create_dir_all(env.path("sub")).unwrap();
    fs::write(env.path("sub/f.txt"), "f0\n").unwrap();
    Unlock(vec![env.path("sub"), env.path("bb.txt")])
}

/// false when permissions do not apply (running as root), so the test has nothing to show.
fn denied(p: &Path) -> bool {
    if p.is_dir() {
        fs::read_dir(p).is_err()
    } else {
        fs::read(p).is_err()
    }
}

fn count(log: &[Value], kind: &str, env: &Env, rel: &str) -> usize {
    let p = env.path(rel);
    let p = p.to_string_lossy();
    log.iter()
        .filter(|a| a["kind"] == kind && a["target"] == *p)
        .count()
}

fn none_under(log: &[Value], p: &Path) {
    let p = p.to_string_lossy();
    assert!(
        log.iter()
            .all(|a| !a["target"].as_str().unwrap().starts_with(&*p)),
        "a path that could not be looked at or read was recorded: {log:#?}"
    );
}

/// the command whose text holds `marker`.
fn command<'a>(log: &'a [Value], marker: &str) -> &'a Value {
    log.iter()
        .find(|a| a["kind"] == "command" && a["target"].as_str().unwrap().contains(marker))
        .unwrap_or_else(|| panic!("no command with {marker}: {log:#?}"))
}

/// aa.txt and zz.txt each written once under the command, which is finished and names `gap`.
fn check_rows(env: &Env, log: &[Value], marker: &str, gap: &str) {
    assert!(log.iter().all(|a| a["status"] != "pending"), "{log:#?}");
    assert_eq!(count(log, "file_write", env, "aa.txt"), 1, "{log:#?}");
    assert_eq!(count(log, "file_write", env, "zz.txt"), 1, "{log:#?}");
    let cmd = command(log, marker);
    assert_eq!(cmd["status"], "recorded", "{cmd:#}");
    let note = cmd["note"].as_str().unwrap();
    assert!(note.contains(gap), "{note}");
    assert!(note.contains("2 file change(s) recorded"), "{note}");
    for rel in ["aa.txt", "zz.txt"] {
        let row = log
            .iter()
            .find(|a| a["kind"] == "file_write" && a["target"] == *env.path(rel).to_string_lossy())
            .unwrap();
        assert_eq!(row["parent_id"], cmd["id"]);
        assert_eq!(row["reversible"], true);
    }
}

fn folder_gap(env: &Env, rel: &str, n: usize) -> String {
    format!(
        "{} could not be entered, so changes to {n} file(s) inside it were not recorded",
        env.path(rel).display()
    )
}

fn read_gap(env: &Env, rel: &str) -> String {
    format!(
        "{} could not be read, so its change was not recorded",
        env.path(rel).display()
    )
}

fn payload(env: &Env, event: &str, command: &str, tu: &str) -> String {
    json!({
        "session_id": "sess-gap",
        "cwd": env.dir(),
        "hook_event_name": event,
        "tool_name": "Bash",
        "tool_input": { "command": command },
        "tool_use_id": tu,
    })
    .to_string()
}

fn hook(env: &Env, phase: &str, body: &str) {
    let out = env.with_stdin(&["hook", phase], body);
    assert!(out.status.success(), "hooks must never fail the tool call");
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// plays one Bash call through the hook, running `command` for real between pre and post.
fn bash(env: &Env, command: &str, tu: &str) {
    hook(env, "pre", &payload(env, "PreToolUse", command, tu));
    let st = std::process::Command::new("sh")
        .args(["-c", command])
        .current_dir(env.dir())
        .status()
        .unwrap();
    assert!(st.success());
    hook(env, "post", &payload(env, "PostToolUse", command, tu));
}

fn run(env: &Env, args: &[&str]) -> std::process::Output {
    let mut all = vec!["run", "--agent", "t"];
    all.extend_from_slice(args);
    env.run(&all)
}

fn ok_run(env: &Env, args: &[&str]) -> String {
    let out = run(env, args);
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

#[test]
fn the_shell_hook_records_a_locked_folder_as_a_gap_and_finishes_the_command() {
    let _g = serial();
    let env = Env::new();
    let _unlock = tree(&env);
    bash(&env, LOCK_FOLDER, "tu_1");
    if !denied(&env.path("sub")) {
        return;
    }
    let log = env.log();
    check_rows(&env, &log, "chmod 000 sub", &folder_gap(&env, "sub", 1));
    none_under(&log, &env.path("sub"));

    // a second call changes nothing and adds no row to the first
    bash(&env, "true", "tu_2");
    let again = env.log();
    check_rows(&env, &again, "chmod 000 sub", &folder_gap(&env, "sub", 1));
    assert_eq!(again.len(), log.len() + 1, "{again:#?}");

    // the recorded write still undoes to the bytes it replaced
    env.ok(&["undo", &id(&env.find("file_write", &env.path("zz.txt")))]);
    assert_eq!(fs::read_to_string(env.path("zz.txt")).unwrap(), "z0\n");
}

#[test]
fn run_records_a_locked_folder_as_a_gap_and_finishes_the_command() {
    let _g = serial();
    let env = Env::new();
    let _unlock = tree(&env);
    let out = run(&env, &["--", "sh", "-c", LOCK_FOLDER]);
    if !denied(&env.path("sub")) {
        return;
    }
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = env.log();
    check_rows(&env, &log, "chmod 000 sub", &folder_gap(&env, "sub", 1));
    none_under(&log, &env.path("sub"));

    // the next run has nothing to recover and adds only its own command
    ok_run(&env, &["--", "true"]);
    let again = env.log();
    check_rows(&env, &again, "chmod 000 sub", &folder_gap(&env, "sub", 1));
    assert_eq!(again.len(), log.len() + 1, "{again:#?}");

    env.ok(&["undo", &id(&env.find("file_write", &env.path("aa.txt")))]);
    assert_eq!(fs::read_to_string(env.path("aa.txt")).unwrap(), "a0\n");
}

#[test]
fn the_shell_hook_records_an_unreadable_file_as_a_gap_and_keeps_the_next_pre_image() {
    let _g = serial();
    let env = Env::new();
    let _unlock = tree(&env);
    bash(&env, LOCK_FILE, "tu_1");
    if !denied(&env.path("bb.txt")) {
        return;
    }
    let log = env.log();
    check_rows(&env, &log, "chmod 000 bb.txt", &read_gap(&env, "bb.txt"));
    none_under(&log, &env.path("bb.txt"));

    // the next pre hook skips the file it cannot read and keeps every other pre-image
    bash(&env, "echo z2 > zz.txt", "tu_2");
    let again = env.log();
    let cmd = command(&again, "z2");
    assert_eq!(cmd["status"], "recorded");
    let note = cmd["note"].as_str().unwrap();
    assert!(note.contains("1 file change(s) recorded"), "{note}");
    assert!(
        note.contains(&format!(
            "{} could not be read before the command, so its old contents were not stored",
            env.path("bb.txt").display()
        )),
        "{note}"
    );
    assert_eq!(count(&again, "file_write", &env, "zz.txt"), 2, "{again:#?}");
    none_under(&again, &env.path("bb.txt"));
    let z2 = env.find("file_write", &env.path("zz.txt"));
    assert_eq!(z2["parent_id"], cmd["id"]);
    env.ok(&["undo", &id(&z2)]);
    assert_eq!(fs::read_to_string(env.path("zz.txt")).unwrap(), "z1\n");

    // a later call makes bb.txt readable and edits it. Its pre hook could not read it, so the
    // edit is a write that cannot be undone, never a create an undo would delete
    bash(&env, "chmod 644 bb.txt; echo b2 > bb.txt", "tu_3");
    let last = env.log();
    let b2 = env.find("file_write", &env.path("bb.txt"));
    assert_eq!(b2["reversible"], false, "{b2:#}");
    assert_eq!(b2["parent_id"], command(&last, "echo b2")["id"]);
    assert_eq!(count(&last, "file_create", &env, "bb.txt"), 0, "{last:#?}");
    assert_eq!(count(&last, "file_write", &env, "bb.txt"), 1, "{last:#?}");
    assert!(!env.run(&["undo", &id(&b2)]).status.success());
    assert_eq!(fs::read_to_string(env.path("bb.txt")).unwrap(), "b2\n");
}

#[test]
fn run_records_an_unreadable_file_as_a_gap_and_finishes_the_command() {
    let _g = serial();
    let env = Env::new();
    let _unlock = tree(&env);
    let out = run(&env, &["--", "sh", "-c", LOCK_FILE]);
    if !denied(&env.path("bb.txt")) {
        return;
    }
    assert_eq!(
        out.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let log = env.log();
    check_rows(&env, &log, "chmod 000 bb.txt", &read_gap(&env, "bb.txt"));
    none_under(&log, &env.path("bb.txt"));

    ok_run(&env, &["--", "true"]);
    let again = env.log();
    check_rows(&env, &again, "chmod 000 bb.txt", &read_gap(&env, "bb.txt"));
    assert_eq!(again.len(), log.len() + 1, "{again:#?}");

    env.ok(&["undo", &id(&env.find("file_write", &env.path("aa.txt")))]);
    assert_eq!(fs::read_to_string(env.path("aa.txt")).unwrap(), "a0\n");
}

/// a fault the ledger raises from now on, standing in for a finish that fails part-way.
fn fault(env: &Env, sql: &str) {
    let store = footprints::store::Store::open(env.home.path()).unwrap();
    store.execute_raw(sql).unwrap();
}

/// a run whose wrapper is killed once `script` has run, so it is left pending.
fn killed_run(env: &Env, dir: &Path, script: &str) {
    let out = run(
        env,
        &[
            "--dir",
            dir.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            &format!("{script}; kill -9 $PPID"),
        ],
    );
    assert!(!out.status.success());
}

/// moves every staging area two hours into the past.
fn age_staging(env: &Env) {
    let then = std::time::SystemTime::now() - std::time::Duration::from_secs(2 * 60 * 60);
    for e in fs::read_dir(env.home.path().join("staging")).unwrap() {
        fs::File::open(e.unwrap().path())
            .unwrap()
            .set_modified(then)
            .unwrap();
    }
}

#[test]
fn a_run_that_cannot_be_recovered_is_left_and_never_stops_a_later_run() {
    let _g = serial();
    let env = Env::new();
    let _unlock = tree(&env);
    let other = tempfile::tempdir().unwrap();
    let third = tempfile::tempdir().unwrap();
    let third_dir = footprints::platform::canonical(third.path()).unwrap();

    killed_run(&env, &env.dir(), "echo a1 > aa.txt; echo z1 > zz.txt");
    assert_eq!(env.log()[0]["id"], 1);
    // the second row of #1 cannot go in, after the first one did
    fault(
        &env,
        "CREATE TRIGGER stuck BEFORE INSERT ON actions WHEN NEW.parent_id = 1 \
         AND NEW.target LIKE '%zz.txt' BEGIN SELECT RAISE(ABORT, 'injected fault \u{1b}[31mred'); \
         END;",
    );
    // the start of this run already tries #1 and leaves it
    killed_run(&env, other.path(), "echo c1 > c.txt");

    // the stuck run has waited for over an hour, which is when an unused staging area goes
    age_staging(&env);
    // a later run in a third folder recovers the second run, starts and records
    let err = ok_run(
        &env,
        &[
            "--dir",
            third_dir.to_str().unwrap(),
            "--",
            "sh",
            "-c",
            "echo o > o.txt",
        ],
    );
    assert!(err.contains("#1 was left for a later recover"), "{err}");
    // the reason is printed escaped, so an escape sequence in it never reaches the terminal
    assert!(err.contains("injected fault \\x1b[31mred"), "{err}");
    assert!(!err.contains('\u{1b}'), "{err:?}");
    assert!(err.contains("recovered #2"), "{err}");
    assert_eq!(fs::read_to_string(third_dir.join("o.txt")).unwrap(), "o\n");
    let log = env.log();
    let o = third_dir.join("o.txt");
    assert!(
        log.iter()
            .any(|a| a["kind"] == "file_create" && a["target"] == *o.to_string_lossy()),
        "{log:#?}"
    );
    let c = footprints::platform::canonical(other.path())
        .unwrap()
        .join("c.txt");
    assert!(
        log.iter()
            .any(|a| a["kind"] == "file_create" && a["target"] == *c.to_string_lossy()),
        "{log:#?}"
    );
    // #1 stays pending with none of its rows, not even the one that went in first
    let first = log.iter().find(|a| a["id"] == 1).unwrap();
    assert_eq!(first["status"], "pending");
    assert!(log.iter().all(|a| a["parent_id"] != 1), "{log:#?}");

    let rec = env.run(&["recover"]);
    assert!(rec.status.success());
    let text = String::from_utf8_lossy(&rec.stdout);
    assert!(text.contains("#1 was left for a later recover"), "{text}");
    assert!(!text.contains('\u{1b}'), "{text:?}");

    fault(&env, "DROP TRIGGER stuck;");
    let text = env.ok(&["recover"]);
    assert!(
        text.contains("recovered #1 from an interrupted run with 2 file change(s)"),
        "{text}"
    );
    let log = env.log();
    assert_eq!(count(&log, "file_write", &env, "aa.txt"), 1, "{log:#?}");
    assert_eq!(count(&log, "file_write", &env, "zz.txt"), 1, "{log:#?}");
    assert!(log.iter().all(|a| a["status"] == "recorded"), "{log:#?}");
    // the staging area was kept while #1 waited, so its old contents come back
    let zz = env.find("file_write", &env.path("zz.txt"));
    assert_eq!(zz["reversible"], true, "{zz:#}");
    env.ok(&["undo", &id(&zz)]);
    assert_eq!(fs::read_to_string(env.path("zz.txt")).unwrap(), "z0\n");
}

#[test]
fn a_finish_whose_last_step_fails_leaves_no_rows_until_it_is_recovered() {
    let _g = serial();
    let env = Env::new();
    let _unlock = tree(&env);
    // the rows go in but the command cannot be marked finished
    fault(
        &env,
        "CREATE TRIGGER stuck BEFORE UPDATE ON actions WHEN OLD.id = 1 \
         AND NEW.status = 'recorded' BEGIN SELECT RAISE(ABORT, 'injected fault'); END;",
    );
    let out = run(
        &env,
        &["--", "sh", "-c", "echo a1 > aa.txt; echo z1 > zz.txt"],
    );
    assert_eq!(out.status.code(), Some(1));
    for _ in 0..2 {
        let log = env.log();
        let first = log.iter().find(|a| a["id"] == 1).unwrap();
        assert_eq!(first["status"], "pending");
        assert!(
            log.iter().all(|a| a["kind"] == "command"),
            "no row of #1 went in: {log:#?}"
        );
        // every later run starts and leaves #1 for later
        let err = ok_run(&env, &["--", "true"]);
        assert!(err.contains("#1 was left for a later recover"), "{err}");
    }
    fault(&env, "DROP TRIGGER stuck;");
    env.ok(&["recover"]);
    let log = env.log();
    assert_eq!(count(&log, "file_write", &env, "aa.txt"), 1, "{log:#?}");
    assert_eq!(count(&log, "file_write", &env, "zz.txt"), 1, "{log:#?}");
    assert!(log.iter().all(|a| a["status"] == "recorded"), "{log:#?}");
}

#[test]
fn a_locked_folder_of_many_files_is_named_once_with_a_count() {
    let _g = serial();
    let env = Env::new();
    let _unlock = tree(&env);
    for i in 0..300 {
        fs::write(env.path(&format!("sub/g{i}.txt")), "g\n").unwrap();
    }
    let out = run(&env, &["--", "sh", "-c", LOCK_FOLDER]);
    if !denied(&env.path("sub")) {
        return;
    }
    assert!(out.status.success());
    let log = env.log();
    let note = command(&log, "chmod 000 sub")["note"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(note.contains(&folder_gap(&env, "sub", 301)), "{note}");
    assert!(note.len() < 1000, "{} bytes: {note}", note.len());
    none_under(&log, &env.path("sub"));

    // the shell hook writes the same short note
    fs::set_permissions(env.path("sub"), fs::Permissions::from_mode(0o755)).unwrap();
    bash(&env, "chmod 000 sub", "tu_1");
    let log = env.log();
    let note = log
        .iter()
        .find(|a| a["kind"] == "command" && a["target"] == "chmod 000 sub")
        .unwrap()["note"]
        .as_str()
        .unwrap();
    assert!(note.contains(&folder_gap(&env, "sub", 301)), "{note}");
    assert!(note.len() < 1000, "{} bytes: {note}", note.len());
}

#[test]
fn many_unreadable_files_name_the_first_five_and_count_the_rest() {
    let _g = serial();
    let env = Env::new();
    let names: Vec<String> = (0..8).map(|i| format!("u{i}.txt")).collect();
    for n in &names {
        fs::write(env.path(n), "u\n").unwrap();
    }
    let _unlock = Unlock(names.iter().map(|n| env.path(n)).collect());
    let out = run(&env, &["--", "sh", "-c", "chmod 000 u*.txt"]);
    if !denied(&env.path("u0.txt")) {
        return;
    }
    assert!(out.status.success());
    let log = env.log();
    assert_eq!(log.len(), 1, "{log:#?}");
    let note = log[0]["note"].as_str().unwrap();
    for n in &names[..5] {
        assert!(note.contains(&read_gap(&env, n)), "{note}");
    }
    for n in &names[5..] {
        assert!(!note.contains(&*env.path(n).to_string_lossy()), "{note}");
    }
    assert!(
        note.contains("3 more file(s) could not be read, so their changes were not recorded"),
        "{note}"
    );
}
