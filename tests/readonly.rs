//! the Windows read-only attribute is recorded as mode 0o444 or 0o644 and put back on undo.
//! Agents are played by small `sh` scripts that call the native `attrib`.

#![cfg(windows)]

mod common;

use common::{Env, id};
use footprints::store::{Action, Kind, Store};
use serde_json::json;
use std::fs;
use std::path::Path;
use std::sync::Mutex;

/// one test at a time: a test that holds the ledger in this process must not overlap a child
/// spawned by another test, which could inherit the open handle
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn readonly(p: &Path) -> bool {
    fs::metadata(p).unwrap().permissions().readonly()
}

fn set_readonly(p: &Path, ro: bool) {
    let mut perms = fs::metadata(p).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    perms.set_readonly(ro);
    fs::set_permissions(p, perms).unwrap();
}

/// runs `script` as the agent through the wrapper, in a named session
fn agent(env: &Env, session: &str, script: &str) {
    fs::write(env.path("agent.sh"), script).unwrap();
    env.ok(&["run", "--session", session, "--", "sh", "agent.sh"]);
}

fn undo(env: &Env, a: &serde_json::Value) -> serde_json::Value {
    let out = env.ok(&["undo", &id(a), "--json"]);
    serde_json::from_str(&out).unwrap()
}

fn undo_again(env: &Env, u: &serde_json::Value) {
    env.ok(&["undo", &u["undo_action"].as_i64().unwrap().to_string()]);
}

#[test]
fn an_edited_read_only_file_gets_its_bytes_and_attribute_back() {
    let _g = serial();
    let env = Env::new();
    let f = env.path("f.txt");
    fs::write(&f, "v1\n").unwrap();
    set_readonly(&f, true);
    agent(&env, "s", "attrib -R f.txt\nprintf 'v2\\n' > f.txt\n");
    assert!(!readonly(&f));
    let a = env.find("file_write", &f);
    assert_eq!(a["pre_mode"], 0o444, "{a}");
    let u = undo(&env, &a);
    assert_eq!(fs::read(&f).unwrap(), b"v1\n");
    assert!(readonly(&f), "the attribute is back");
    undo_again(&env, &u);
    assert_eq!(fs::read(&f).unwrap(), b"v2\n");
    assert!(!readonly(&f), "undoing the undo makes it writable again");
}

#[test]
fn a_deleted_read_only_file_is_recreated_with_its_attribute() {
    let _g = serial();
    let env = Env::new();
    let f = env.path("f.txt");
    fs::write(&f, "keep me\n").unwrap();
    set_readonly(&f, true);
    agent(&env, "s", "attrib -R f.txt\nrm f.txt\n");
    assert!(!f.exists());
    undo(&env, &env.find("file_delete", &f));
    assert_eq!(fs::read(&f).unwrap(), b"keep me\n");
    assert!(readonly(&f));
}

#[test]
fn a_file_the_agent_marked_read_only_is_restored_writable() {
    let _g = serial();
    let env = Env::new();
    let f = env.path("f.txt");
    fs::write(&f, "v1\n").unwrap();
    agent(&env, "s", "printf 'v2\\n' > f.txt\nattrib +R f.txt\n");
    assert!(readonly(&f));
    let u = undo(&env, &env.find("file_write", &f));
    assert_eq!(fs::read(&f).unwrap(), b"v1\n");
    assert!(!readonly(&f));
    undo_again(&env, &u);
    assert_eq!(fs::read(&f).unwrap(), b"v2\n");
    assert!(
        readonly(&f),
        "undoing the undo puts the agent's attribute back"
    );
}

#[test]
fn a_read_only_file_the_agent_created_is_deleted_by_undo() {
    let _g = serial();
    let env = Env::new();
    let f = env.path("new.txt");
    agent(&env, "s", "printf 'x\\n' > new.txt\nattrib +R new.txt\n");
    assert!(readonly(&f));
    undo(&env, &env.find("file_create", &f));
    assert!(!f.exists());
}

#[test]
fn a_hook_pre_and_post_pair_restores_the_attribute() {
    let _g = serial();
    let env = Env::new();
    let f = env.path("f.txt");
    fs::write(&f, "v1\n").unwrap();
    set_readonly(&f, true);
    let body = |event: &str| {
        json!({
            "session_id": "sess-ro",
            "cwd": env.dir(),
            "hook_event_name": event,
            "tool_name": "Write",
            "tool_input": { "file_path": f, "content": "v2\n" },
            "tool_use_id": "tu_ro",
        })
        .to_string()
    };
    assert!(
        env.with_stdin(&["hook", "pre"], &body("PreToolUse"))
            .status
            .success()
    );
    set_readonly(&f, false);
    fs::write(&f, "v2\n").unwrap();
    assert!(
        env.with_stdin(&["hook", "post"], &body("PostToolUse"))
            .status
            .success()
    );
    undo(&env, &env.find("file_write", &f));
    assert_eq!(fs::read(&f).unwrap(), b"v1\n");
    assert!(readonly(&f));
}

#[test]
fn the_daemon_with_a_snapshot_restores_the_attribute() {
    use std::io::{BufRead, BufReader};
    use std::process::Stdio;
    let _g = serial();
    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    let f = env.path("root/f.txt");
    fs::write(&f, "v1\n").unwrap();
    set_readonly(&f, true);
    let mut child = env
        .cmd()
        .args(["daemon", "--root", "root", "--seconds", "5", "--snapshot"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    loop {
        line.clear();
        assert!(
            err.read_line(&mut line).unwrap() > 0,
            "the daemon exited early"
        );
        if line.contains("daemon recording changes") {
            break;
        }
    }
    std::thread::spawn(move || for _ in err.lines() {});
    std::thread::sleep(std::time::Duration::from_millis(500));
    set_readonly(&f, false);
    fs::write(&f, "v2\n").unwrap();
    assert!(child.wait().unwrap().success());
    undo(&env, &env.find("file_write", &f));
    assert_eq!(fs::read(&f).unwrap(), b"v1\n");
    assert!(readonly(&f));
}

#[test]
fn a_session_undo_across_a_read_only_and_a_normal_file_finishes() {
    let _g = serial();
    let env = Env::new();
    let (ro, rw) = (env.path("ro.txt"), env.path("rw.txt"));
    fs::write(&ro, "ro1\n").unwrap();
    fs::write(&rw, "rw1\n").unwrap();
    set_readonly(&ro, true);
    agent(
        &env,
        "pair",
        "attrib -R ro.txt\nprintf 'ro2\\n' > ro.txt\nprintf 'rw2\\n' > rw.txt\n",
    );
    let out = env.ok(&["undo", "--session", "pair"]);
    assert!(out.contains("2 action(s) undone"), "{out}");
    assert_eq!(fs::read(&ro).unwrap(), b"ro1\n");
    assert_eq!(fs::read(&rw).unwrap(), b"rw1\n");
    assert!(readonly(&ro));
    assert!(!readonly(&rw));
}

#[test]
fn a_row_without_a_mode_restores_bytes_over_a_file_that_is_read_only_now() {
    let _g = serial();
    let env = Env::new();
    let f = env.path("f.txt");
    fs::write(&f, "v2\n").unwrap();
    set_readonly(&f, true);
    let action = {
        // a row from a ledger written before the attribute was recorded
        let store = Store::open(env.home.path()).unwrap();
        let mut a = Action::new("agent", "old", Kind::FileWrite, &f.to_string_lossy());
        a.pre_hash = Some(store.blobs.put(b"v1\n").unwrap());
        a.pre_size = Some(3);
        a.post_hash = Some(store.blobs.put(b"v2\n").unwrap());
        a.post_size = Some(3);
        a.pre_mode = None;
        a.reversible = true;
        store.insert(&a).unwrap()
    };
    let out = env.ok(&["undo", &action.to_string(), "--json"]);
    let u: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(fs::read(&f).unwrap(), b"v1\n");
    // the undo recorded the attribute it replaced, so undoing it brings that back
    undo_again(&env, &u);
    assert_eq!(fs::read(&f).unwrap(), b"v2\n");
    assert!(readonly(&f));
}

#[test]
fn a_run_beside_a_read_only_file_leaves_no_staging_folder() {
    let _g = serial();
    let env = Env::new();
    let f = env.path("f.txt");
    fs::write(&f, "v1\n").unwrap();
    set_readonly(&f, true);
    agent(&env, "s", "printf 'x\\n' > other.txt\n");
    let staging = env.home.path().join("staging");
    let left: Vec<_> = fs::read_dir(&staging)
        .map(|rd| rd.flatten().map(|e| e.path()).collect())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left:?}");
    assert!(readonly(&f), "the original is untouched");
}
