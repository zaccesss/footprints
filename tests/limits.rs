//! the capture limits and symlinks. Anything over a limit is recorded but never shown as
//! reversible. An undo of it changes nothing. The limits are set small through the
//! environment of each footprints process, so no test needs large files.

mod common;

use common::{Env, id};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::Path;
use std::process::{Command, Output, Stdio};

/// footprints with HOME, USERPROFILE, LOCALAPPDATA and the Trash inside the test's own folder
/// and the given limits set
fn cmd(env: &Env, vars: &[(&str, &str)]) -> Command {
    let home = env.home.path();
    let mut c = env.cmd();
    c.env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home)
        .env("FOOTPRINTS_TRASH_DIR", home.join("trash"));
    for (k, v) in vars {
        c.env(k, v);
    }
    c
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn fp(env: &Env, vars: &[(&str, &str)], args: &[&str]) -> Output {
    cmd(env, vars).args(args).output().unwrap()
}

fn ok(env: &Env, vars: &[(&str, &str)], args: &[&str]) -> String {
    let out = fp(env, vars, args);
    assert!(
        out.status.success(),
        "footprints {args:?} failed: {}\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

fn log(env: &Env) -> Vec<Value> {
    serde_json::from_str::<Value>(&ok(env, &[], &["log", "--all", "--json"]))
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

fn find(env: &Env, kind: &str, path: &Path) -> Value {
    let p = path.to_string_lossy();
    log(env)
        .into_iter()
        .rev()
        .find(|a| a["kind"] == kind && a["target"] == *p)
        .unwrap_or_else(|| panic!("no {kind} action for {p}"))
}

fn note(a: &Value) -> String {
    a["note"].as_str().unwrap_or_default().to_string()
}

/// an undo that must be refused: exit 3 with `why` in the message
fn undo_refused(env: &Env, a: &Value, why: &str) {
    let out = fp(env, &[], &["undo", &id(a)]);
    assert_eq!(out.status.code(), Some(3), "{}", text(&out.stderr));
    let err = text(&out.stderr);
    assert!(err.contains(why), "{err}");
}

/// one hook call with `body` on stdin, under the given limits
fn hook(env: &Env, vars: &[(&str, &str)], phase: &str, body: &str) {
    let mut child = cmd(env, vars)
        .args(["hook", phase])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(body.as_bytes())
        .unwrap();
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "{}", text(&out.stderr));
}

fn payload(env: &Env, event: &str, tool: &str, input: Value, tu: &str) -> String {
    json!({
        "session_id": "limits",
        "cwd": env.dir(),
        "hook_event_name": event,
        "tool_name": tool,
        "tool_input": input,
        "tool_use_id": tu,
    })
    .to_string()
}

/// a Write call through the hooks, with the write itself in between
fn write_call(env: &Env, vars: &[(&str, &str)], path: &Path, content: &[u8]) {
    let input = json!({ "file_path": path, "content": "ignored" });
    hook(
        env,
        vars,
        "pre",
        &payload(env, "PreToolUse", "Write", input.clone(), "tu_w"),
    );
    fs::write(path, content).unwrap();
    hook(
        env,
        vars,
        "post",
        &payload(env, "PostToolUse", "Write", input, "tu_w"),
    );
}

/// a Bash call through the hooks; `change` runs between them as the command would
fn bash_call(env: &Env, vars: &[(&str, &str)], tu: &str, change: impl FnOnce()) {
    let input = json!({ "command": "make the change" });
    hook(
        env,
        vars,
        "pre",
        &payload(env, "PreToolUse", "Bash", input.clone(), tu),
    );
    change();
    hook(
        env,
        vars,
        "post",
        &payload(env, "PostToolUse", "Bash", input, tu),
    );
}

const SMALL: &[(&str, &str)] = &[("FOOTPRINTS_MAX_FILE_BYTES", "1000")];

#[test]
fn a_pre_image_over_the_limit_is_not_reversible() {
    let env = Env::new();
    let f = env.path("big.txt");
    fs::write(&f, "o".repeat(5000)).unwrap();
    write_call(&env, SMALL, &f, b"small\n");
    let a = find(&env, "file_write", &f);
    assert_eq!(a["status"], "recorded");
    assert_eq!(a["reversible"], false);
    assert!(
        note(&a).contains("the old contents were not stored because it is larger than 1000 bytes"),
        "{a}"
    );
    undo_refused(&env, &a, "is marked not reversible");
    assert_eq!(fs::read(&f).unwrap(), b"small\n");
}

#[test]
fn a_post_image_over_the_limit_is_not_reversible() {
    let env = Env::new();
    let f = env.path("grows.txt");
    fs::write(&f, "small\n").unwrap();
    let big = "n".repeat(5000);
    write_call(&env, SMALL, &f, big.as_bytes());
    let a = find(&env, "file_write", &f);
    assert_eq!(a["reversible"], false);
    assert!(
        note(&a).contains("the new contents were not stored because it is larger than 1000 bytes"),
        "{a}"
    );
    undo_refused(&env, &a, "is marked not reversible");
    assert_eq!(fs::read_to_string(&f).unwrap(), big);
}

#[test]
fn run_records_a_large_file_change_as_not_reversible() {
    let env = Env::new();
    fs::write(env.path("big.txt"), "a".repeat(5000)).unwrap();
    fs::write(env.path("small.txt"), "s1\n").unwrap();
    let script = "printf '%5000s' '' | tr ' ' b > big.txt; echo s2 > small.txt";
    ok(&env, SMALL, &["run", "--", "sh", "-c", script]);
    let big = find(&env, "file_write", &env.path("big.txt"));
    assert_eq!(big["reversible"], false);
    assert!(
        note(&big).contains("the old contents were not stored (larger than 1000 bytes"),
        "{big}"
    );
    assert!(big["pre_hash"].is_null(), "{big}");
    undo_refused(&env, &big, "is marked not reversible");
    assert_eq!(fs::read(env.path("big.txt")).unwrap(), vec![b'b'; 5000]);
    // the small file in the same run is still stored and restored
    let small = find(&env, "file_write", &env.path("small.txt"));
    assert_eq!(small["reversible"], true);
    ok(&env, &[], &["undo", &id(&small)]);
    assert_eq!(fs::read(env.path("small.txt")).unwrap(), b"s1\n");
}

/// a command row and nothing else, with a note that says the snapshot was not taken
fn only_the_command_was_recorded(env: &Env, file: &Path, now: &[u8]) {
    let log = log(env);
    assert_eq!(log.len(), 1, "no file actions are guessed: {log:?}");
    assert_eq!(log[0]["kind"], "command");
    assert!(note(&log[0]).contains("too large to snapshot"), "{log:?}");
    assert_eq!(fs::read(file).unwrap(), now);
}

fn five_files(env: &Env) {
    for i in 0..5 {
        fs::write(env.path(&format!("f{i}.txt")), format!("file {i}\n")).unwrap();
    }
}

#[test]
fn bash_snapshot_over_the_time_cap_is_reported() {
    let env = Env::new();
    five_files(&env);
    let f = env.path("f2.txt");
    bash_call(
        &env,
        &[("FOOTPRINTS_SNAPSHOT_SECONDS", "0")],
        "tu_t",
        || {
            fs::write(&f, "changed\n").unwrap();
        },
    );
    only_the_command_was_recorded(&env, &f, b"changed\n");
    assert!(note(&log(&env)[0]).contains("0 seconds"));
}

#[test]
fn bash_snapshot_over_the_file_cap_is_reported() {
    let env = Env::new();
    five_files(&env);
    let f = env.path("f2.txt");
    bash_call(&env, &[("FOOTPRINTS_MAX_FILES", "2")], "tu_n", || {
        fs::write(&f, "changed\n").unwrap();
    });
    only_the_command_was_recorded(&env, &f, b"changed\n");
    assert!(note(&log(&env)[0]).contains("over 2 files"));
}

/// the byte budget stops a cold snapshot early, but the hashes it did read are cached, so
/// each later call gets further until one is complete
#[test]
fn a_shell_snapshot_over_the_byte_budget_gets_further_each_call() {
    let env = Env::new();
    let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
    for name in ["a.txt", "b.txt", "c.txt"] {
        let p = env.path(name);
        fs::write(&p, format!("{name} {}\n", "x".repeat(53))).unwrap();
        assert_eq!(fs::metadata(&p).unwrap().len(), 60);
        // the cache only trusts files that have not changed for a while
        fs::File::options()
            .write(true)
            .open(&p)
            .unwrap()
            .set_modified(old)
            .unwrap();
    }
    let budget = [("FOOTPRINTS_SNAPSHOT_BUDGET_BYTES", "100")];
    let c = env.path("c.txt");
    for (n, tu) in ["tu_1", "tu_2", "tu_3"].into_iter().enumerate() {
        let last = n == 2;
        bash_call(&env, &budget, tu, || {
            if last {
                fs::write(&c, "c changed\n").unwrap();
            }
        });
        let cmd = log(&env)
            .into_iter()
            .find(|a| a["kind"] == "command" && a["tool_use_id"] == tu)
            .unwrap();
        assert_eq!(
            note(&cmd).contains("too large to snapshot"),
            !last,
            "call {}: {cmd}",
            n + 1
        );
    }
    let a = find(&env, "file_write", &c);
    assert_eq!(a["reversible"], true);
    ok(&env, &[], &["undo", &id(&a)]);
    assert_eq!(
        fs::read(&c).unwrap(),
        format!("c.txt {}\n", "x".repeat(53)).as_bytes()
    );
}

#[test]
fn run_refuses_a_directory_over_the_file_cap() {
    let env = Env::new();
    five_files(&env);
    let out = fp(
        &env,
        &[("FOOTPRINTS_MAX_FILES", "2")],
        &["run", "--", "sh", "-c", "echo ran > marker.txt"],
    );
    assert_eq!(out.status.code(), Some(1));
    let err = text(&out.stderr);
    assert!(err.contains("holds more than 2 files"), "{err}");
    assert!(!env.path("marker.txt").exists(), "the child never ran");
    assert!(log(&env).is_empty());
    let staging = env.home.path().join("staging");
    assert!(
        !staging.exists() || fs::read_dir(&staging).unwrap().next().is_none(),
        "no staging area is left behind"
    );
}

#[cfg(unix)]
#[test]
fn a_file_replaced_by_a_symlink_is_not_reversible() {
    let env = Env::new();
    fs::write(env.path("conf"), "own copy\n").unwrap();
    fs::write(env.path("shared.conf"), "shared\n").unwrap();
    ok(
        &env,
        &[],
        &[
            "run",
            "--session",
            "ln",
            "--",
            "sh",
            "-c",
            "rm conf; ln -s shared.conf conf",
        ],
    );
    let a = find(&env, "file_write", &env.path("conf"));
    assert_eq!(a["reversible"], false);
    assert!(
        note(&a).contains("it is now a symlink to shared.conf"),
        "{a}"
    );
    let out = ok(&env, &[], &["undo", "--session", "ln"]);
    assert!(out.contains("0 action(s) undone"), "{out}");
    assert_eq!(
        fs::read_link(env.path("conf")).unwrap(),
        Path::new("shared.conf")
    );
    assert_eq!(fs::read(env.path("shared.conf")).unwrap(), b"shared\n");
}

#[cfg(unix)]
#[test]
fn a_new_or_repointed_symlink_is_recorded_not_restored() {
    let env = Env::new();
    fs::write(env.path("one"), "one\n").unwrap();
    fs::write(env.path("two"), "two\n").unwrap();
    std::os::unix::fs::symlink("one", env.path("moved")).unwrap();
    ok(
        &env,
        &[],
        &[
            "run",
            "--session",
            "ln",
            "--",
            "sh",
            "-c",
            "ln -s one fresh; rm moved; ln -s two moved",
        ],
    );
    let fresh = find(&env, "file_create", &env.path("fresh"));
    assert_eq!(fresh["reversible"], false);
    assert!(
        note(&fresh).contains("it is now a symlink to one"),
        "{fresh}"
    );
    let moved = find(&env, "file_write", &env.path("moved"));
    assert_eq!(moved["reversible"], false);
    assert!(
        note(&moved).contains("it was a symlink to one before"),
        "{moved}"
    );
    assert!(
        note(&moved).contains("it is now a symlink to two"),
        "{moved}"
    );
    for a in [&fresh, &moved] {
        undo_refused(&env, a, "is marked not reversible");
    }
    let out = ok(&env, &[], &["undo", "--session", "ln"]);
    assert!(out.contains("0 action(s) undone"), "{out}");
    assert_eq!(fs::read_link(env.path("fresh")).unwrap(), Path::new("one"));
    assert_eq!(fs::read_link(env.path("moved")).unwrap(), Path::new("two"));
    assert_eq!(fs::read(env.path("one")).unwrap(), b"one\n");
    assert_eq!(fs::read(env.path("two")).unwrap(), b"two\n");
}
