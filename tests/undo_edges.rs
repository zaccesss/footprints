//! undo refusals at the command line. Each one exits with status 3, says why and leaves every
//! file on disk exactly as it was.

mod common;

use common::{Env, id};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

/// footprints with HOME, USERPROFILE, LOCALAPPDATA and the Trash inside the test's own folder,
/// so nothing here can reach the real home or the real Trash
fn cmd(env: &Env) -> Command {
    let home = env.home.path();
    let mut c = env.cmd();
    c.env("HOME", home)
        .env("USERPROFILE", home)
        .env("LOCALAPPDATA", home)
        .env("FOOTPRINTS_TRASH_DIR", home.join("trash"));
    c
}

fn fp(env: &Env, args: &[&str]) -> Output {
    cmd(env).args(args).output().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn ok(env: &Env, args: &[&str]) -> String {
    let out = fp(env, args);
    assert!(
        out.status.success(),
        "footprints {args:?} failed: {}\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

/// runs a command that must be refused and returns what it printed on stderr
fn refused(env: &Env, args: &[&str]) -> String {
    let out = fp(env, args);
    assert_eq!(
        out.status.code(),
        Some(3),
        "footprints {args:?}: {}\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stderr)
}

fn log(env: &Env) -> Vec<Value> {
    serde_json::from_str::<Value>(&ok(env, &["log", "--all", "--json"]))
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

fn by_id(env: &Env, a: &Value) -> Value {
    log(env).into_iter().find(|b| b["id"] == a["id"]).unwrap()
}

/// an agent's shell script run through the wrapper in `session`
fn agent(env: &Env, session: &str, script: &str) {
    ok(
        env,
        &["run", "--session", session, "--", "sh", "-c", script],
    );
}

fn read(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap()
}

/// where the blob store keeps the bytes named `hash`
fn blob_path(env: &Env, hash: &Value) -> PathBuf {
    let h = hash.as_str().unwrap();
    env.home.path().join("blobs").join(&h[..2]).join(&h[2..])
}

/// the session name an undo printed after "To reverse this undo: footprints undo --session"
fn batch_of(stdout: &str) -> String {
    stdout
        .rsplit("footprints undo --session ")
        .next()
        .unwrap()
        .trim()
        .to_string()
}

#[test]
fn undo_refuses_pending_and_already_undone_with_reasons() {
    let env = Env::new();
    let f = env.path("f.txt");
    fs::write(&f, "v0\n").unwrap();
    // a Write call whose post hook never came: denied or still running
    let body = json!({
        "session_id": "edges",
        "cwd": env.dir(),
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_input": { "file_path": f, "content": "v1\n" },
        "tool_use_id": "tu_pending",
    })
    .to_string();
    let mut child = cmd(&env)
        .args(["hook", "pre"])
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
    assert!(child.wait_with_output().unwrap().status.success());
    let pending = find(&env, "file_write", &f);
    assert_eq!(pending["status"], "pending");
    let err = refused(&env, &["undo", &id(&pending)]);
    assert!(
        err.contains(&format!(
            "#{} has no post-image yet: the tool call may have been denied or may still be running",
            id(&pending)
        )),
        "{err}"
    );
    assert_eq!(read(&f), b"v0\n");
    assert_eq!(by_id(&env, &pending)["status"], "pending");

    let g = env.path("g.txt");
    fs::write(&g, "g0\n").unwrap();
    agent(&env, "s", "echo g1 > g.txt");
    let edit = find(&env, "file_write", &g);
    ok(&env, &["undo", &id(&edit)]);
    assert_eq!(read(&g), b"g0\n");
    let undo_row = log(&env)
        .into_iter()
        .find(|a| a["undo_of"] == edit["id"])
        .unwrap();
    // the user writes again after the undo; a second undo must not touch it
    fs::write(&g, "g0 and more\n").unwrap();
    let err = refused(&env, &["undo", &id(&edit)]);
    assert!(
        err.contains(&format!(
            "#{} was already undone (see #{})",
            id(&edit),
            id(&undo_row)
        )),
        "{err}"
    );
    let err = refused(&env, &["undo", &id(&edit), "--force"]);
    assert!(err.contains("was already undone"), "{err}");
    assert_eq!(read(&g), b"g0 and more\n");
}

#[test]
fn undo_one_with_a_missing_or_corrupt_blob_changes_nothing() {
    let env = Env::new();
    fs::write(env.path("a"), "a1\n").unwrap();
    fs::write(env.path("b"), "b1\n").unwrap();
    agent(&env, "m", "echo a2 > a; echo b2 > b");
    let a = find(&env, "file_write", &env.path("a"));
    let b = find(&env, "file_write", &env.path("b"));

    fs::remove_file(blob_path(&env, &a["pre_hash"])).unwrap();
    let err = refused(&env, &["undo", &id(&a)]);
    assert!(err.contains("missing from the blob store"), "{err}");
    assert_eq!(read(&env.path("a")), b"a2\n");
    assert_eq!(by_id(&env, &a)["status"], "recorded");

    // other bytes under b's pre-image name: a real compressed blob, only not the right one
    fs::copy(
        blob_path(&env, &b["post_hash"]),
        blob_path(&env, &b["pre_hash"]),
    )
    .unwrap();
    let err = refused(&env, &["undo", &id(&b)]);
    assert!(err.contains("is damaged and cannot be used"), "{err}");
    assert_eq!(read(&env.path("b")), b"b2\n");
    assert_eq!(by_id(&env, &b)["status"], "recorded");
    assert!(
        !log(&env).iter().any(|r| r["agent"] == "footprints"),
        "no undo action is recorded"
    );
}

#[test]
fn undo_refuses_when_a_parent_became_a_file() {
    let env = Env::new();
    fs::create_dir(env.path("d")).unwrap();
    fs::write(env.path("d/x"), "inside\n").unwrap();
    agent(&env, "rm", "rm d/x");
    let del = find(&env, "file_delete", &env.path("d/x"));
    assert_eq!(del["reversible"], true);
    fs::remove_dir(env.path("d")).unwrap();
    fs::write(env.path("d"), "flat\n").unwrap();
    for args in [vec!["undo", &id(&del)], vec!["undo", &id(&del), "--force"]] {
        let err = refused(&env, &args);
        let want = format!(
            "#{}: cannot restore {} because {} is not a directory",
            id(&del),
            env.path("d/x").display(),
            env.path("d").display()
        );
        assert!(err.contains(&want), "{args:?}: {err}");
        assert_eq!(read(&env.path("d")), b"flat\n");
        assert_eq!(by_id(&env, &del)["status"], "recorded");
    }
}

#[test]
fn session_undo_of_an_unknown_session_is_refused() {
    let env = Env::new();
    fs::write(env.path("f"), "keep\n").unwrap();
    agent(&env, "real", "echo changed > f");
    let err = refused(&env, &["undo", "--session", "nope"]);
    assert!(
        err.contains("no actions recorded for session \"nope\""),
        "{err}"
    );
    assert_eq!(read(&env.path("f")), b"changed\n");
    assert!(!log(&env).iter().any(|r| r["agent"] == "footprints"));
}

#[test]
fn forced_session_undo_can_be_reversed() {
    let env = Env::new();
    fs::write(env.path("a"), "a1\n").unwrap();
    fs::write(env.path("b"), "b1\n").unwrap();
    agent(&env, "two", "echo a2 > a; echo b2 > b");
    // bytes a text editor might leave, with no newline at the end
    let outside: &[u8] = b"outside edit\r\n\x00\xff tail";
    fs::write(env.path("b"), outside).unwrap();

    let err = refused(&env, &["undo", "--session", "two"]);
    assert!(err.contains("nothing was undone"), "{err}");
    assert!(err.contains("--force"), "{err}");
    assert_eq!(read(&env.path("a")), b"a2\n");
    assert_eq!(read(&env.path("b")), outside);

    let out = ok(&env, &["undo", "--session", "two", "--force"]);
    assert!(out.contains("2 action(s) undone"), "{out}");
    assert!(out.contains(", forced"), "{out}");
    assert_eq!(read(&env.path("a")), b"a1\n");
    assert_eq!(read(&env.path("b")), b"b1\n");

    // the batch holds the outside edit as the pre-image of the forced step
    let batch = batch_of(&out);
    assert!(batch.starts_with("undo-"), "{out}");
    ok(&env, &["undo", "--session", &batch]);
    assert_eq!(read(&env.path("a")), b"a2\n");
    assert_eq!(read(&env.path("b")), outside);
}

#[test]
fn undo_of_a_create_when_the_file_is_gone_is_a_conflict() {
    let env = Env::new();
    agent(&env, "mk", "echo made > new.txt");
    let made = find(&env, "file_create", &env.path("new.txt"));
    fs::remove_file(env.path("new.txt")).unwrap();
    let err = refused(&env, &["undo", &id(&made)]);
    assert!(
        err.contains(&format!("changed after #{} was recorded", id(&made))),
        "{err}"
    );
    assert!(err.contains("current file:        file absent"), "{err}");
    assert!(!env.path("new.txt").exists());
    assert_eq!(by_id(&env, &made)["status"], "recorded");
}

#[test]
fn undo_of_a_delete_when_the_file_is_back_is_a_conflict() {
    let env = Env::new();
    fs::write(env.path("old.txt"), "old\n").unwrap();
    agent(&env, "rm", "rm old.txt");
    let del = find(&env, "file_delete", &env.path("old.txt"));
    fs::write(env.path("old.txt"), "new by hand\n").unwrap();

    let err = refused(&env, &["undo", &id(&del)]);
    assert!(
        err.contains("recorded post-image: file absent (the agent deleted it)"),
        "{err}"
    );
    assert!(err.contains(&format!("undo {} --force", id(&del))), "{err}");
    assert_eq!(read(&env.path("old.txt")), b"new by hand\n");

    let forced = ok(&env, &["undo", &id(&del), "--force"]);
    assert!(forced.contains("restored"), "{forced}");
    assert!(forced.contains(", forced"), "{forced}");
    assert_eq!(read(&env.path("old.txt")), b"old\n");

    // the forced undo stored the file it overwrote, so it can be reversed in turn
    let undo_row = log(&env)
        .into_iter()
        .find(|a| a["undo_of"] == del["id"])
        .unwrap();
    assert_eq!(undo_row["reversible"], true);
    ok(&env, &["undo", &id(&undo_row)]);
    assert_eq!(read(&env.path("old.txt")), b"new by hand\n");
}

#[cfg(unix)]
#[test]
fn undo_never_writes_through_a_symlink_at_the_target() {
    let env = Env::new();
    fs::write(env.path("f"), "v1\n").unwrap();
    agent(&env, "ln", "echo v2 > f");
    let edit = find(&env, "file_write", &env.path("f"));
    let outside = env.path("outside.txt");
    fs::write(&outside, "v2\n").unwrap();
    fs::remove_file(env.path("f")).unwrap();
    std::os::unix::fs::symlink(&outside, env.path("f")).unwrap();

    let err = refused(&env, &["undo", &id(&edit)]);
    assert!(
        err.contains("current file:        present but not stored: it is a symlink"),
        "{err}"
    );
    let err = refused(&env, &["undo", &id(&edit), "--force"]);
    assert!(
        err.contains("--force is not available because the current contents cannot be stored first (it is a symlink)"),
        "{err}"
    );
    assert_eq!(read(&outside), b"v2\n");
    let md = fs::symlink_metadata(env.path("f")).unwrap();
    assert!(md.file_type().is_symlink(), "the link is still a link");
    assert_eq!(fs::read_link(env.path("f")).unwrap(), outside);
    assert_eq!(by_id(&env, &edit)["status"], "recorded");
}
