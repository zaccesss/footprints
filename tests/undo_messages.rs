//! refusal and undo messages quote file names, sessions and hashes an agent chose. Each is
//! printed through one escape, so a name can never start a forged line or send a control
//! sequence to the terminal.

#![cfg(unix)]

mod common;

use common::{Env, id};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Output, Stdio};

const SESSION: &str = "sess\nstate: reversible\u{202e}";
const NAME: &str = "a\u{1b}[2Jb\r\nstate: reversible\u{202e}.txt";

fn payload(env: &Env, event: &str, input: serde_json::Value) -> String {
    json!({
        "session_id": SESSION,
        "transcript_path": "/tmp/transcript.jsonl",
        "cwd": env.dir(),
        "hook_event_name": event,
        "tool_name": "Write",
        "tool_input": input,
        "tool_use_id": "tu_msg",
    })
    .to_string()
}

fn hook(env: &Env, phase: &str, body: &str) {
    let out = env.with_stdin(&["hook", phase], body);
    assert!(out.status.success());
}

/// no raw control character and no bidirectional override anywhere in the text
fn assert_clean(text: &str) {
    for c in text.chars() {
        let bad = (c.is_control() && c != '\n') || ('\u{202a}'..='\u{202e}').contains(&c);
        assert!(!bad, "raw {c:?} in {text:?}");
    }
    for line in text.lines() {
        assert!(!line.starts_with("state"), "forged line in {text:?}");
        assert!(
            !line.starts_with('b'),
            "a line starts inside the name: {text:?}"
        );
    }
}

/// an edit recorded through the hooks, of a file whose name is hostile
fn recorded_edit(env: &Env) -> (std::path::PathBuf, String) {
    let path = env.path(NAME);
    fs::write(&path, "before\n").unwrap();
    let input = json!({ "file_path": path, "content": "after\n" });
    hook(env, "pre", &payload(env, "PreToolUse", input.clone()));
    fs::write(&path, "after\n").unwrap();
    hook(env, "post", &payload(env, "PostToolUse", input));
    let a = env.find("file_write", &path);
    assert_eq!(a["reversible"], true, "{a}");
    (path, id(&a))
}

#[test]
fn a_refused_undo_of_a_hostile_name_prints_only_its_own_lines() {
    let env = Env::new();
    let (path, id) = recorded_edit(&env);
    fs::write(&path, "changed by someone else\n").unwrap();

    let out = env.run(&["undo", &id]);
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8(out.stderr).unwrap();
    assert_clean(&err);
    assert_eq!(err.lines().count(), 4, "{err}");
    assert!(err.starts_with("footprints: refused: conflict: "), "{err}");
    assert!(
        err.contains("\\x1b[2Jb\\r\\nstate: reversible\\u{202e}.txt"),
        "{err}"
    );

    let out = env.run(&["undo", "--session", SESSION]);
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8(out.stderr).unwrap();
    assert_clean(&err);
    assert_eq!(err.lines().count(), 6, "{err}");
    assert!(
        err.contains("session \"sess\\nstate: reversible\\u{202e}\""),
        "{err}"
    );
    assert_eq!(
        fs::read_to_string(&path).unwrap(),
        "changed by someone else\n"
    );
}

#[test]
fn a_successful_undo_of_a_hostile_name_prints_one_line() {
    let env = Env::new();
    let (path, id) = recorded_edit(&env);
    let out = env.run(&["undo", &id]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let text = String::from_utf8(out.stdout).unwrap();
    assert_clean(&text);
    assert_eq!(text.lines().count(), 1, "{text}");
    assert_eq!(fs::read_to_string(&path).unwrap(), "before\n");
}

#[test]
fn an_unknown_session_is_quoted_on_one_line() {
    let env = Env::new();
    let out = env.run(&["undo", "--session", SESSION]);
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8(out.stderr).unwrap();
    assert_clean(&err);
    assert_eq!(err.lines().count(), 1, "{err}");
}

/// footprints run with HOME, USERPROFILE and the Trash inside the test's own folder too, fed
/// `input` on stdin when there is one
fn fp(env: &Env, args: &[&str], input: Option<&str>) -> Output {
    let home = env.home.path();
    let mut child = env
        .cmd()
        .args(args)
        .env("HOME", home)
        .env("USERPROFILE", home)
        .env("FOOTPRINTS_TRASH_DIR", home.join("trash"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdin = child.stdin.take().unwrap();
    if let Some(text) = input {
        // a hook may exit before reading all of its input, which is not a test failure
        match stdin.write_all(text.as_bytes()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(e) => panic!("writing the hook payload: {e}"),
        }
    }
    drop(stdin);
    child.wait_with_output().unwrap()
}

fn log(env: &Env) -> Vec<Value> {
    let out = fp(env, &["log", "--all", "--json"], None);
    assert!(out.status.success());
    serde_json::from_slice::<Value>(&out.stdout)
        .unwrap()
        .as_array()
        .unwrap()
        .clone()
}

/// the newest action of `kind` whose target is `path`
fn find(env: &Env, kind: &str, path: &Path) -> Value {
    let p = path.to_string_lossy();
    log(env)
        .into_iter()
        .rev()
        .find(|a| a["kind"] == kind && a["target"] == *p)
        .unwrap_or_else(|| panic!("no {kind} action for {p}"))
}

fn write_payload(env: &Env, event: &str, path: &Path, content: &str) -> String {
    json!({
        "session_id": "plain",
        "cwd": env.dir(),
        "hook_event_name": event,
        "tool_name": "Write",
        "tool_input": { "file_path": path, "content": content },
        "tool_use_id": "tu_plain",
    })
    .to_string()
}

/// the hooks around one Write call, with the write itself in between
fn write_call(env: &Env, path: &Path, content: &str) {
    let out = fp(
        env,
        &["hook", "pre"],
        Some(&write_payload(env, "PreToolUse", path, content)),
    );
    assert!(out.status.success());
    fs::write(path, content).unwrap();
    let out = fp(
        env,
        &["hook", "post"],
        Some(&write_payload(env, "PostToolUse", path, content)),
    );
    assert!(out.status.success());
}

/// puts a folder's mode back however the test ends, so the temporary folder can be removed
struct Reopen(PathBuf);

impl Drop for Reopen {
    fn drop(&mut self) {
        let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
    }
}

fn set_mode(dir: &Path, mode: u32) {
    fs::set_permissions(dir, fs::Permissions::from_mode(mode)).unwrap();
}

/// true when `dir` cannot be entered, so a look inside it is refused. Root can enter any
/// folder, so the tests that need it skip themselves there.
fn cannot_enter(dir: &Path) -> bool {
    fs::symlink_metadata(dir.join("probe"))
        .err()
        .map(|e| e.kind())
        == Some(std::io::ErrorKind::PermissionDenied)
}

#[derive(Clone, Copy)]
enum Change {
    Edit,
    Create,
    Delete,
}

/// a change inside `sub`, recorded the way an agent makes it: through the Write hooks for an
/// edit or a create and through `footprints run` for a delete. Gives the file, its bytes after
/// the change (none once deleted) and the action's id.
fn recorded(env: &Env, change: Change) -> (PathBuf, Option<&'static str>, String) {
    let sub = env.path("sub");
    fs::create_dir_all(&sub).unwrap();
    match change {
        Change::Edit => {
            let f = sub.join("f.txt");
            fs::write(&f, "before\n").unwrap();
            write_call(env, &f, "after\n");
            let a = find(env, "file_write", &f);
            (f, Some("after\n"), id(&a))
        }
        Change::Create => {
            let f = sub.join("c.txt");
            write_call(env, &f, "made\n");
            let a = find(env, "file_create", &f);
            (f, Some("made\n"), id(&a))
        }
        Change::Delete => {
            let gone = sub.join("gone");
            fs::create_dir(&gone).unwrap();
            let f = gone.join("f.txt");
            fs::write(&f, "gone\n").unwrap();
            let out = fp(
                env,
                &[
                    "run",
                    "--agent",
                    "a",
                    "--session",
                    "plain",
                    "--",
                    "sh",
                    "-c",
                    "rm -rf sub/gone",
                ],
                None,
            );
            assert!(
                out.status.success(),
                "{}",
                String::from_utf8_lossy(&out.stderr)
            );
            let a = find(env, "file_delete", &f);
            (f, None, id(&a))
        }
    }
}

#[derive(Clone, Copy)]
enum Mode {
    Plain,
    Forced,
    Session,
}

/// undoes `change` while `sub` cannot be entered. The undo must be refused with exit status 3
/// and a message that names `sub`, with the file and the ledger exactly as they were.
fn refused_in_a_folder_that_cannot_be_entered(change: Change, mode: Mode) {
    let env = Env::new();
    let (f, after, id) = recorded(&env, change);
    let sub = env.path("sub");
    let ledger = log(&env);
    let _reopen = Reopen(sub.clone());
    set_mode(&sub, 0o600);
    if !cannot_enter(&sub) {
        // running as root, where permissions do not apply
        return;
    }
    let args: Vec<&str> = match mode {
        Mode::Plain => vec!["undo", &id],
        Mode::Forced => vec!["undo", &id, "--force"],
        Mode::Session => vec!["undo", "--session", "plain"],
    };
    let out = fp(&env, &args, None);
    set_mode(&sub, 0o755);
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert_eq!(
        err,
        format!(
            "footprints: refused: {} cannot be undone because {} cannot be opened: permission \
             denied. Nothing was changed\n",
            f.display(),
            sub.display()
        )
    );
    match after {
        Some(bytes) => assert_eq!(fs::read_to_string(&f).unwrap(), bytes),
        None => assert!(!f.parent().unwrap().exists(), "nothing was restored"),
    }
    assert_eq!(
        log(&env),
        ledger,
        "nothing is marked undone and no undo action is recorded"
    );
}

#[test]
fn an_edit_in_a_folder_that_cannot_be_entered_is_refused_by_name() {
    refused_in_a_folder_that_cannot_be_entered(Change::Edit, Mode::Plain);
}

#[test]
fn a_forced_edit_in_a_folder_that_cannot_be_entered_is_refused_by_name() {
    refused_in_a_folder_that_cannot_be_entered(Change::Edit, Mode::Forced);
}

#[test]
fn a_create_in_a_folder_that_cannot_be_entered_is_refused_by_name() {
    refused_in_a_folder_that_cannot_be_entered(Change::Create, Mode::Plain);
}

#[test]
fn a_forced_create_in_a_folder_that_cannot_be_entered_is_refused_by_name() {
    refused_in_a_folder_that_cannot_be_entered(Change::Create, Mode::Forced);
}

#[test]
fn a_delete_in_a_folder_that_cannot_be_entered_is_refused_by_name() {
    refused_in_a_folder_that_cannot_be_entered(Change::Delete, Mode::Plain);
}

#[test]
fn a_forced_delete_in_a_folder_that_cannot_be_entered_is_refused_by_name() {
    refused_in_a_folder_that_cannot_be_entered(Change::Delete, Mode::Forced);
}

#[test]
fn a_session_in_a_folder_that_cannot_be_entered_is_refused_by_name() {
    refused_in_a_folder_that_cannot_be_entered(Change::Edit, Mode::Session);
}

#[test]
fn a_write_hook_in_a_folder_that_cannot_be_entered_records_nothing() {
    let env = Env::new();
    let sub = env.path("sub");
    fs::create_dir_all(&sub).unwrap();
    let f = sub.join("f.txt");
    fs::write(&f, "there all along\n").unwrap();
    let _reopen = Reopen(sub.clone());
    set_mode(&sub, 0o600);
    if !cannot_enter(&sub) {
        // running as root, where permissions do not apply
        return;
    }
    let out = fp(
        &env,
        &["hook", "pre"],
        Some(&write_payload(&env, "PreToolUse", &f, "after\n")),
    );
    set_mode(&sub, 0o755);
    assert!(out.status.success(), "a hook error never blocks the tool");
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        format!(
            "footprints: hook error: looking at {}: Permission denied (os error 13)\n",
            f.display()
        )
    );
    assert!(
        log(&env).is_empty(),
        "nothing is recorded, least of all a create"
    );

    // the folder opens again and the tool writes, so the post hook finds no pre-image
    fs::write(&f, "after\n").unwrap();
    let out = fp(
        &env,
        &["hook", "post"],
        Some(&write_payload(&env, "PostToolUse", &f, "after\n")),
    );
    assert!(out.status.success());
    let rows = log(&env);
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["kind"], "file_write", "{rows:?}");
    assert_eq!(rows[0]["reversible"], false, "{rows:?}");

    // so an undo can never delete the file that was there all along
    let out = fp(&env, &["undo", &id(&rows[0])], None);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read_to_string(&f).unwrap(), "after\n");
}

#[test]
fn a_restore_that_cannot_make_its_folder_names_the_folder_above() {
    let env = Env::new();
    let (f, _, id) = recorded(&env, Change::Delete);
    let sub = env.path("sub");
    let ledger = log(&env);
    let _reopen = Reopen(sub.clone());
    set_mode(&sub, 0o555);
    if fs::create_dir(sub.join("probe")).is_ok() {
        // running as root, where permissions do not apply
        return;
    }
    let out = fp(&env, &["undo", &id], None);
    set_mode(&sub, 0o755);
    let err = String::from_utf8(out.stderr).unwrap();
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert_eq!(
        err,
        format!(
            "footprints: error: making a folder in {} for {}: Permission denied (os error 13)\n",
            sub.display(),
            f.display()
        )
    );
    assert!(!f.parent().unwrap().exists(), "nothing was made");
    assert_eq!(log(&env), ledger);
}
