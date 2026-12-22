//! text an agent chose reaches a terminal only through the escape in `output`. Each test
//! records hostile text through the real binary and reads it back the way a person would.

mod common;

use common::{Env, id};
use serde_json::{Value, json};
use std::fs;
use std::process::Output;
use std::sync::{Mutex, MutexGuard};

/// one test holds a `Store` in this process while others spawn children, which briefly hold
/// a copy of its lock between fork and exec. The tests here run one at a time.
static SERIAL: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

/// a session name, a command and file contents that would each drive a terminal if printed
/// as they are: clear the screen, set the window title, write the clipboard, ring the bell,
/// move the cursor up and reverse the text after them.
const SESSION: &str = "sess\x1b]0;owned\x07";
const COMMAND: &str = "echo hi\x1b[2J\x1b]52;c;aGk=\x07\r\x1b[1A\u{202e}fdp.exe\nrm -rf x";

fn payload(env: &Env, event: &str, tool: &str, input: Value, tu: &str) -> Value {
    json!({
        "session_id": SESSION,
        "cwd": env.dir(),
        "hook_event_name": event,
        "tool_name": tool,
        "tool_input": input,
        "tool_use_id": tu,
    })
}

fn hook(env: &Env, phase: &str, body: &Value) {
    let out = env.with_stdin(&["hook", phase], &body.to_string());
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn text(out: &Output) -> String {
    format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    )
}

/// any character that can drive a terminal or hide text, as `output` defines them, other
/// than the newline and tab the tool lays out itself.
fn raw_control(s: &str) -> Option<char> {
    s.chars().find(|&c| {
        c != '\n'
            && c != '\t'
            && (c.is_control() || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}'))
    })
}

fn assert_clean(what: &str, s: &str) {
    assert!(
        raw_control(s).is_none(),
        "{what} printed a raw control: {s:?}"
    );
}

/// the only escape sequences left once the tool's own colour codes are taken out.
fn strip_own_sgr(s: &str) -> String {
    let mut out = s.to_string();
    for code in ["0", "1", "31", "32", "33", "36"] {
        out = out.replace(&format!("\x1b[{code}m"), "");
    }
    out
}

/// records a hostile command through a Bash pre and post pair and, on Unix where a file name
/// may hold control characters, a Write to a file with a hostile name and hostile contents.
fn record_hostile(env: &Env) -> Vec<Value> {
    let cmd = json!({ "command": COMMAND, "description": "tidy\x1b[8m up" });
    hook(
        env,
        "pre",
        &payload(env, "PreToolUse", "Bash", cmd.clone(), "tu_c"),
    );
    hook(
        env,
        "post",
        &payload(env, "PostToolUse", "Bash", cmd, "tu_c"),
    );
    #[cfg(unix)]
    {
        let name = "bad\x1b[31m\x07\u{202e}txt.md";
        let path = env.path(name);
        fs::write(&path, "safe\n").unwrap();
        let input = json!({ "file_path": path, "content": "x" });
        hook(
            env,
            "pre",
            &payload(env, "PreToolUse", "Write", input.clone(), "tu_w"),
        );
        fs::write(
            &path,
            "safe\n\x1b]52;c;aGk=\x07\x1b[2Jgone\r\n\u{2028}end\n",
        )
        .unwrap();
        hook(
            env,
            "post",
            &payload(env, "PostToolUse", "Write", input, "tu_w"),
        );
    }
    env.log()
}

#[test]
fn log_show_and_diff_print_no_raw_control() {
    let _serial = serial();
    let env = Env::new();
    let log = record_hostile(&env);
    assert_clean("log", &env.ok(&["log", "--all"]));
    for a in &log {
        assert_clean("show", &env.ok(&["show", &id(a)]));
        assert_clean("diff", &env.ok(&["diff", &id(a)]));
    }
    let show = env.ok(&["show", &id(&log[0])]);
    assert!(show.contains("\\x1b[2J\\x1b]52;c;aGk=\\x07\\r"), "{show}");
    assert!(
        show.lines().any(|l| l.trim_start() == "rm -rf x"),
        "a command keeps its own line breaks: {show}"
    );
    #[cfg(unix)]
    {
        let w = log.iter().find(|a| a["kind"] == "file_write").unwrap();
        let diff = env.ok(&["diff", &id(w)]);
        assert!(diff.contains("bad\\x1b[31m\\x07\\u{202e}txt.md"), "{diff}");
        assert!(
            diff.contains("+\\x1b]52;c;aGk=\\x07\\x1b[2Jgone\n"),
            "{diff}"
        );
        assert!(diff.contains("+\\u{2028}end\n"), "{diff}");
    }
}

#[test]
fn forced_colour_adds_only_the_tools_own_codes() {
    let _serial = serial();
    let env = Env::new();
    let log = record_hostile(&env);
    let coloured = |args: &[&str]| {
        let out = env
            .cmd()
            .env_remove("NO_COLOR")
            .env("CLICOLOR_FORCE", "1")
            .args(args)
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        String::from_utf8(out.stdout).unwrap()
    };
    let table = coloured(&["log", "--all"]);
    assert!(table.contains("\x1b[1m"), "colour is on: {table:?}");
    assert_clean("coloured log", &strip_own_sgr(&table));
    for a in &log {
        let d = coloured(&["diff", &id(a)]);
        assert_clean("coloured diff", &strip_own_sgr(&d));
        assert_clean(
            "coloured show",
            &strip_own_sgr(&coloured(&["show", &id(a)])),
        );
    }
}

#[test]
fn json_output_keeps_the_original_text() {
    let _serial = serial();
    let env = Env::new();
    let log = record_hostile(&env);
    assert_eq!(log[0]["target"], COMMAND);
    assert_eq!(log[0]["session"], SESSION);
    let one: Value = serde_json::from_str(&env.ok(&["show", &id(&log[0]), "--json"])).unwrap();
    assert_eq!(one["target"], COMMAND);
}

#[test]
fn a_hook_failure_note_is_escaped_in_the_skipped_line() {
    let _serial = serial();
    let env = Env::new();
    let input = json!({ "file_path": env.path("f.txt"), "content": "x" });
    fs::write(env.path("f.txt"), "x").unwrap();
    let mut body = payload(&env, "PostToolUseFailure", "Write", input, "tu_f");
    body["error"] = json!("boom\x1b[31m\x07 here\nsecond line");
    hook(&env, "post", &body);
    let a = env.find("file_write", &env.path("f.txt"));
    let note = a["note"].as_str().unwrap();
    assert!(
        note.contains("the tool call failed: boom\x1b[31m\x07 here"),
        "{note}"
    );

    let out = env.run(&["undo", "--session", SESSION]);
    let all = text(&out);
    assert_clean("session undo", &all);
    assert!(
        all.contains("skipped: #1 is marked not reversible:")
            && all.contains("boom\\x1b[31m\\x07 here"),
        "{all}"
    );
}

#[test]
fn an_unknown_session_is_escaped_in_the_refusal() {
    let _serial = serial();
    let env = Env::new();
    let out = env.run(&["undo", "--session", "nope\x1b[2J"]);
    assert_eq!(out.status.code(), Some(3));
    let all = text(&out);
    assert_clean("refusal", &all);
    assert!(all.contains("nope"), "{all}");
}

/// a refusal to undo one action quotes its note, which here holds the agent's error text.
#[test]
fn a_refusal_quoting_a_note_is_escaped() {
    let _serial = serial();
    let env = Env::new();
    let input = json!({ "file_path": env.path("f.txt"), "content": "x" });
    fs::write(env.path("f.txt"), "x").unwrap();
    let mut body = payload(&env, "PostToolUseFailure", "Write", input, "tu_r");
    body["error"] = json!("bad\x1b]52;c;aGk=\x07");
    hook(&env, "post", &body);
    let a = env.find("file_write", &env.path("f.txt"));
    let out = env.run(&["undo", &id(&a)]);
    assert_eq!(out.status.code(), Some(3));
    let all = text(&out);
    assert_clean("refusal", &all);
    assert!(all.contains("footprints: refused:"), "{all}");
    assert!(all.contains("bad\\x1b]52;c;aGk=\\x07"), "{all}");
}

#[test]
fn the_hook_error_line_is_escaped() {
    let _serial = serial();
    let env = Env::new();
    let out = env.with_stdin(
        &["hook", "pre", "--from", "x\u{202e}y\nfootprints: FORGED"],
        "{}",
    );
    assert_eq!(out.status.code(), Some(0));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.starts_with("footprints: hook error: "), "{err}");
    assert_clean("hook argument error", &err);
    // clap drops other C0 controls and escape sequences itself but keeps a bidi control and a
    // newline, so the value could otherwise start a line that only looks like the tool's own
    assert!(err.contains("x\\u{202e}y\\nfootprints: FORGED"), "{err}");
    assert_eq!(err.lines().count(), 1, "one log line: {err}");
    // clap's trailing newlines are dropped, not shown as escapes at the end of the line
    assert!(err.ends_with(" try '--help'.\n"), "{err:?}");
}

#[cfg(unix)]
#[test]
fn a_hook_error_quoting_a_path_is_escaped() {
    let _serial = serial();
    let env = Env::new();
    // a ledger folder that is a plain file makes every open fail with its path in the error
    let home = env.home.path().join("home\x1b[2J\x07");
    fs::write(&home, "not a folder").unwrap();
    let body = payload(
        &env,
        "PreToolUse",
        "Write",
        json!({ "file_path": env.path("a") }),
        "t",
    );
    let mut c = env.cmd();
    c.env("FOOTPRINTS_HOME", &home);
    let out = {
        use std::io::Write;
        use std::process::Stdio;
        let mut child = c
            .args(["hook", "pre"])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child
            .stdin
            .take()
            .unwrap()
            .write_all(body.to_string().as_bytes());
        child.wait_with_output().unwrap()
    };
    assert_eq!(out.status.code(), Some(0));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("footprints: hook error:"), "{err}");
    assert_clean("hook error", &err);
    assert!(err.contains("home\\x1b[2J\\x07"), "{err}");
}

#[test]
fn a_not_stored_note_and_target_are_escaped() {
    let _serial = serial();
    let env = Env::new();
    let store = footprints::store::Store::open(env.home.path()).unwrap();
    let mut a = footprints::store::Action::new(
        "agent",
        "s",
        footprints::store::Kind::FileWrite,
        "/x/\x1b[2Jbig.bin",
    );
    a.pre_size = Some(1 << 30);
    a.post_hash = Some(store.blobs.put(b"new\n").unwrap());
    a.post_size = Some(4);
    a.note = Some("too large \x1b]52;c;aGk=\x07".into());
    a.status = footprints::store::Status::Recorded;
    let n = store.insert(&a).unwrap();
    drop(store);
    let d = env.ok(&["diff", &n.to_string()]);
    assert_clean("not stored", &d);
    assert!(
        d.contains("/x/\\x1b[2Jbig.bin changed, but one side was not stored"),
        "{d}"
    );
    assert!(d.contains("too large \\x1b]52;c;aGk=\\x07"), "{d}");
}

#[test]
fn crlf_and_a_lone_carriage_return_in_a_diff() {
    let _serial = serial();
    let env = Env::new();
    fs::write(env.path("w.txt"), "one\r\ntwo\r\nend").unwrap();
    env.ok(&[
        "run",
        "--",
        "sh",
        "-c",
        "printf 'one\\r\\nTWO\\r\\nEND' > w.txt && printf 'a\\rhidden\\n' > c.txt",
    ]);
    let w = env.find("file_write", &env.path("w.txt"));
    let d = env.ok(&["diff", &id(&w)]);
    assert!(!d.contains('\r'), "{d:?}");
    assert!(
        d.ends_with(
            " one\n-two\n-end\n\\ No newline at end of file\n+TWO\n+END\n\\ No newline at end of file\n"
        ),
        "{d:?}"
    );
    let c = env.find("file_create", &env.path("c.txt"));
    let d = env.ok(&["diff", &id(&c)]);
    assert!(!d.contains('\r'), "{d:?}");
    assert!(d.contains("+a\\r\n+hidden\n"), "{d:?}");
}

/// the daemon cannot read a file with no permissions, so it reports and skips it. The name
/// and the error chain are both escaped.
#[cfg(unix)]
#[test]
fn the_daemon_skipped_line_is_escaped() {
    let _serial = serial();
    use std::io::{BufRead, BufReader, Read};
    use std::os::unix::fs::PermissionsExt;
    use std::process::Stdio;

    let env = Env::new();
    fs::create_dir(env.path("root")).unwrap();
    let mut child = env
        .cmd()
        .args(["daemon", "--root", "root", "--seconds", "3"])
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut err = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("daemon recording changes") {
        line.clear();
        assert!(
            err.read_line(&mut line).unwrap() > 0,
            "the daemon exited early"
        );
    }
    let reader = std::thread::spawn(move || {
        let mut s = Vec::new();
        err.read_to_end(&mut s).unwrap();
        s
    });
    // FSEvents can deliver events from just before the stream started
    std::thread::sleep(std::time::Duration::from_millis(500));
    let path = env.path("root/n\x1b[2J\x07.txt");
    fs::write(&path, "secret\n").unwrap();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o000)).unwrap();
    let readable = fs::File::open(&path).is_ok();
    assert!(child.wait().unwrap().success());
    let err = String::from_utf8_lossy(&reader.join().unwrap()).into_owned();
    fs::set_permissions(&path, fs::Permissions::from_mode(0o600)).unwrap();
    if readable {
        // running as root reads the file anyway, so there is no skipped line to check
        return;
    }
    assert!(err.contains("daemon skipped"), "{err}");
    assert_clean("daemon", &err);
    assert!(err.contains("n\\x1b[2J\\x07.txt"), "{err}");
}

#[test]
fn the_run_summary_is_escaped() {
    let _serial = serial();
    let env = Env::new();
    let out = env.run(&[
        "run",
        "--session",
        "s\x1b[2J\u{202e}",
        "--",
        "sh",
        "-c",
        "true",
    ]);
    assert!(out.status.success(), "{}", text(&out));
    let err = String::from_utf8_lossy(&out.stderr);
    assert_clean("run summary", &err);
    assert!(err.contains("session s\\x1b[2J\\u{202e} with"), "{err}");
}

/// the budget's warning for a file it cannot read names the data folder, whose name the user
/// chose. It is printed after every command, so it is escaped like any other text.
#[cfg(unix)]
#[test]
fn the_budget_warning_escapes_the_data_folder_path() {
    let _serial = serial();
    let env = Env::new();
    let home = env.home.path().join("h\x1b[31mX\rY\nZ\u{202e}R\u{34f}C");
    fs::create_dir(&home).unwrap();
    let budget = home.join("budget.json");
    let log = || {
        let out = env
            .cmd()
            .env("FOOTPRINTS_HOME", &home)
            .env("FOOTPRINTS_TRASH_DIR", env.work.path().join("trash"))
            .env("HOME", env.work.path())
            .env("USERPROFILE", env.work.path())
            .arg("log")
            .output()
            .unwrap();
        assert!(out.status.success(), "{}", text(&out));
        String::from_utf8(out.stderr).unwrap()
    };
    let escaped = "h\\x1b[31mX\\rY\\nZ\\u{202e}R\\u{34f}C";
    let clean = |what: &str, err: &str| {
        assert_clean(what, err);
        for raw in ['\u{1b}', '\r', '\u{202e}', '\u{34f}'] {
            assert!(!err.contains(raw), "{what} printed a raw {raw:?}: {err:?}");
        }
        // the newline in the name starts no second line
        assert_eq!(err.lines().count(), 1, "{what}: {err:?}");
        assert!(err.starts_with("footprints: warning: "), "{what}: {err:?}");
        assert!(err.contains(escaped), "{what}: {err:?}");
    };
    fs::write(&budget, "{ not json").unwrap();
    let err = log();
    assert!(err.contains("cannot be read"), "{err:?}");
    clean("a budget file that cannot be read", &err);
    // a folder in the file's place is named the same way
    fs::remove_file(&budget).unwrap();
    fs::create_dir(&budget).unwrap();
    let err = log();
    assert!(err.contains("is a folder"), "{err:?}");
    clean("a budget file that is a folder", &err);
}

/// an error chain is one line, so a newline in a quoted path must not start a second
/// `footprints:` line that only looks like the tool's own.
#[cfg(unix)]
#[test]
fn the_error_line_escapes_a_newline_in_a_path() {
    use std::os::unix::fs::PermissionsExt;
    let _serial = serial();
    let env = Env::new();
    fs::create_dir(env.path("d")).unwrap();
    env.ok(&[
        "run",
        "--",
        "sh",
        "-c",
        "touch 'd/c\nfootprints: error: FORGED'",
    ]);
    let made = env.find("file_create", &env.path("d/c\nfootprints: error: FORGED"));
    fs::set_permissions(env.path("d"), fs::Permissions::from_mode(0o555)).unwrap();
    let out = env.run(&["undo", &id(&made)]);
    fs::set_permissions(env.path("d"), fs::Permissions::from_mode(0o755)).unwrap();
    if out.status.success() {
        // running as root removes the file anyway, so there is no error line to check
        return;
    }
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with("footprints: error: "), "{err}");
    assert!(err.contains("c\\nfootprints: error: FORGED"), "{err}");
}

/// an edit the agent made through the wrapper, then changed again by someone else, so an
/// undo of it is a conflict.
fn conflicted(env: &Env) -> Value {
    fs::write(env.path("c.txt"), "v1\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "printf 'v2\\n' > c.txt"]);
    fs::write(env.path("c.txt"), "mine\n").unwrap();
    env.find("file_write", &env.path("c.txt"))
}

/// the lines a conflict refusal is laid out in, after any prefix on the first.
fn assert_conflict_layout(what: &str, msg: &str, a: &Value) {
    let lines: Vec<&str> = msg.lines().collect();
    assert_eq!(lines.len(), 4, "{what}: {msg}");
    assert!(
        lines[0].ends_with(&format!(
            "conflict: {} changed after #{} was recorded",
            a["target"].as_str().unwrap(),
            id(a)
        )),
        "{what}: {msg}"
    );
    assert!(
        lines[1].starts_with("  recorded post-image: "),
        "{what}: {msg}"
    );
    assert!(
        lines[2].starts_with("  current file:        "),
        "{what}: {msg}"
    );
    assert!(
        lines[3].starts_with("Nothing was changed."),
        "{what}: {msg}"
    );
}

#[test]
fn a_conflict_refusal_keeps_its_own_line_breaks_on_the_cli() {
    let _serial = serial();
    let env = Env::new();
    let a = conflicted(&env);
    let out = env.run(&["undo", &id(&a)]);
    assert_eq!(out.status.code(), Some(3));
    assert!(out.stdout.is_empty());
    let err = String::from_utf8(out.stderr).unwrap();
    assert!(err.starts_with("footprints: refused: conflict: "), "{err}");
    assert!(err.contains("\n  recorded post-image: "), "{err}");
    assert_conflict_layout("cli", &err, &a);
    assert_eq!(fs::read(env.path("c.txt")).unwrap(), b"mine\n");
}

#[test]
fn a_conflict_refusal_keeps_its_own_line_breaks_over_mcp() {
    let _serial = serial();
    let env = Env::new();
    let a = conflicted(&env);
    let call = json!({
        "jsonrpc": "2.0", "id": 2, "method": "tools/call",
        "params": { "name": "footprints_undo", "arguments": { "id": a["id"] } }
    });
    let out = env.with_stdin(&["mcp"], &format!("{call}\n"));
    assert!(out.status.success(), "{}", text(&out));
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["result"]["isError"], true, "{reply}");
    let msg = reply["result"]["content"][0]["text"].as_str().unwrap();
    assert!(msg.starts_with("conflict: "), "{msg}");
    assert!(msg.contains("\n  recorded post-image: "), "{msg}");
    assert_conflict_layout("mcp", msg, &a);
    assert_eq!(fs::read(env.path("c.txt")).unwrap(), b"mine\n");
}
