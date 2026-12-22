//! an undo that cannot be carried out as recorded. A damaged or unreadable copy of a pre-image
//! is refused before any file is touched, in a session as much as for one action. A forced
//! undo of a created file that is already gone changes nothing and says so.

mod common;

use common::{Env, id};
use serde_json::Value;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// footprints with HOME, USERPROFILE, LOCALAPPDATA and the Trash inside the test's own folder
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

fn ok(env: &Env, args: &[&str]) -> String {
    let out = fp(env, &[], args);
    assert!(
        out.status.success(),
        "footprints {args:?} failed: {}\n{}",
        text(&out.stdout),
        text(&out.stderr)
    );
    text(&out.stdout)
}

/// runs a command that must be refused and returns what it printed on stdout and stderr
fn refused(env: &Env, vars: &[(&str, &str)], args: &[&str]) -> String {
    let out = fp(env, vars, args);
    let all = format!("{}{}", text(&out.stdout), text(&out.stderr));
    assert_eq!(out.status.code(), Some(3), "footprints {args:?}: {all}");
    all
}

fn log(env: &Env) -> Vec<Value> {
    serde_json::from_str::<Value>(&ok(env, &["log", "--all", "--json"]))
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

fn by_id(env: &Env, a: &Value) -> Value {
    log(env).into_iter().find(|b| b["id"] == a["id"]).unwrap()
}

fn blob_path(env: &Env, hash: &Value) -> PathBuf {
    let h = hash.as_str().unwrap();
    env.home.path().join("blobs").join(&h[..2]).join(&h[2..])
}

fn read(p: &Path) -> Vec<u8> {
    fs::read(p).unwrap()
}

/// no undo of any kind was recorded
fn no_undo_rows(env: &Env) {
    let rows = log(env);
    assert!(!rows.iter().any(|r| r["agent"] == "footprints"), "{rows:?}");
}

/// a session `s` in which an agent changed a (older step) and b (newer step)
fn two_steps(env: &Env, a_before: &str) -> (Value, Value) {
    fs::write(env.path("a"), a_before).unwrap();
    fs::write(env.path("b"), "b1\n").unwrap();
    ok(
        env,
        &["run", "--session", "s", "--", "sh", "-c", "echo a2 > a"],
    );
    ok(
        env,
        &["run", "--session", "s", "--", "sh", "-c", "echo b2 > b"],
    );
    (
        find(env, "file_write", &env.path("a")),
        find(env, "file_write", &env.path("b")),
    )
}

/// the start of every refusal about the stored pre-image of `a`
fn copy_of(env: &Env, a: &Value) -> String {
    format!(
        "#{}: the stored pre-image of {} (blake3 {})",
        id(a),
        env.path("a").display(),
        &a["pre_hash"].as_str().unwrap()[..12]
    )
}

#[test]
fn a_session_undo_with_a_damaged_pre_image_changes_nothing() {
    let env = Env::new();
    let (a, b) = two_steps(&env, "a1\n");
    // another real blob under a's pre-image name: it decodes, only to the wrong bytes
    fs::copy(
        blob_path(&env, &b["post_hash"]),
        blob_path(&env, &a["pre_hash"]),
    )
    .unwrap();

    // --force overrides a conflict, never a damaged copy
    for args in [
        vec!["undo", "--session", "s"],
        vec!["undo", "--session", "s", "--force"],
    ] {
        let out = refused(&env, &[], &args);
        assert!(out.contains("so nothing was undone"), "{args:?}: {out}");
        assert!(
            out.contains(&format!(
                "{} is damaged and cannot be used: its contents do not match its name",
                copy_of(&env, &a)
            )),
            "{args:?}: {out}"
        );
        assert!(!out.contains("undo stopped at step"), "{args:?}: {out}");
        // b is undone first in a real run, so it proves the refusal came before any step
        assert_eq!(read(&env.path("b")), b"b2\n");
        assert_eq!(read(&env.path("a")), b"a2\n");
        assert_eq!(by_id(&env, &a)["status"], "recorded");
        assert_eq!(by_id(&env, &b)["status"], "recorded");
        no_undo_rows(&env);
    }
}

#[test]
fn a_single_undo_of_a_damaged_pre_image_is_a_refusal() {
    let env = Env::new();
    let (a, b) = two_steps(&env, "a1\n");
    fs::copy(
        blob_path(&env, &b["post_hash"]),
        blob_path(&env, &a["pre_hash"]),
    )
    .unwrap();
    for args in [vec!["undo", &id(&a)], vec!["undo", &id(&a), "--force"]] {
        let out = refused(&env, &[], &args);
        assert!(
            out.contains(&format!(
                "{} is damaged and cannot be used",
                copy_of(&env, &a)
            )),
            "{args:?}: {out}"
        );
        assert_eq!(read(&env.path("a")), b"a2\n");
        assert_eq!(by_id(&env, &a)["status"], "recorded");
    }
    // a copy that is not compressed data at all is refused the same way
    fs::write(blob_path(&env, &a["pre_hash"]), "not zstd").unwrap();
    let out = refused(&env, &[], &["undo", &id(&a)]);
    assert!(
        out.contains(&format!(
            "{} is damaged and cannot be used",
            copy_of(&env, &a)
        )),
        "{out}"
    );
    assert_eq!(read(&env.path("a")), b"a2\n");
    no_undo_rows(&env);
}

#[test]
fn a_pre_image_over_the_blob_cap_is_refused_before_anything_changes() {
    let env = Env::new();
    let big = "x".repeat(200);
    let (a, b) = two_steps(&env, &big);
    let cap = [("FOOTPRINTS_MAX_BLOB_BYTES", "100")];
    let out = refused(&env, &cap, &["undo", "--session", "s"]);
    assert!(
        out.contains(&format!(
            "{} cannot be read because it expands past the 100-byte limit \
             (FOOTPRINTS_MAX_BLOB_BYTES). Raise or unset FOOTPRINTS_MAX_BLOB_BYTES and try again",
            copy_of(&env, &a)
        )),
        "{out}"
    );
    assert_eq!(read(&env.path("a")), b"a2\n");
    assert_eq!(read(&env.path("b")), b"b2\n");
    let out = refused(&env, &cap, &["undo", &id(&a)]);
    assert!(out.contains("cannot be read because"), "{out}");
    no_undo_rows(&env);

    // the copy itself is sound: without the cap the same session undo goes through
    ok(&env, &["undo", "--session", "s"]);
    assert_eq!(read(&env.path("a")), big.as_bytes());
    assert_eq!(read(&env.path("b")), b"b1\n");
    assert_eq!(by_id(&env, &b)["status"], "undone");
}

#[test]
fn a_forced_undo_of_a_create_that_is_already_gone_changes_nothing_and_says_so() {
    let env = Env::new();
    ok(
        &env,
        &["run", "--session", "mk", "--", "sh", "-c", "echo made > n"],
    );
    let made = find(&env, "file_create", &env.path("n"));
    fs::rename(env.path("n"), env.path("n.moved")).unwrap();

    let out = ok(&env, &["undo", &id(&made), "--force"]);
    assert!(
        out.starts_with(&format!(
            "undid #{}: nothing to remove, {} was already gone, forced (recorded as #",
            id(&made),
            env.path("n").display()
        )),
        "{out}"
    );
    assert!(!out.contains("deleted"), "{out}");
    assert!(!env.path("n").exists());
    assert_eq!(read(&env.path("n.moved")), b"made\n");

    let row = log(&env)
        .into_iter()
        .find(|r| r["undo_of"] == made["id"])
        .unwrap();
    assert_eq!(row["reversible"], false, "{row}");
    assert!(
        row["pre_hash"].is_null() && row["post_hash"].is_null(),
        "{row}"
    );
    assert_eq!(
        row["note"],
        "the file was already gone when this undo ran, so nothing was changed and there is \
         nothing to reverse"
    );
    assert_eq!(by_id(&env, &made)["status"], "undone");

    let out = refused(&env, &[], &["undo", &id(&row)]);
    assert!(out.contains("is marked not reversible"), "{out}");
    assert!(!out.contains("deleted"), "{out}");
    assert!(!env.path("n").exists());
    assert_eq!(read(&env.path("n.moved")), b"made\n");
    // the plain form is still a conflict, as before
    ok(
        &env,
        &["run", "--session", "mk2", "--", "sh", "-c", "echo made > m"],
    );
    let m = find(&env, "file_create", &env.path("m"));
    fs::remove_file(env.path("m")).unwrap();
    let out = refused(&env, &[], &["undo", &id(&m)]);
    assert!(out.contains("current file:        file absent"), "{out}");
    // the advice matches what a forced undo of a gone file really does
    assert!(
        out.contains(&format!(
            "The file is already gone. Run `footprints undo {} --force` to mark #{} undone; it \
             changes nothing on disk and cannot itself be undone",
            id(&m),
            id(&m)
        )),
        "{out}"
    );
    assert!(!out.contains("so that undo can itself be undone"), "{out}");
}
