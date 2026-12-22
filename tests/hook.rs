mod common;

use common::{Env, id};
use serde_json::json;
use std::fs;

fn payload(env: &Env, event: &str, tool: &str, input: serde_json::Value, tu: &str) -> String {
    json!({
        "session_id": "sess-hook",
        "transcript_path": "/tmp/transcript.jsonl",
        "cwd": env.dir(),
        "hook_event_name": event,
        "tool_name": tool,
        "tool_input": input,
        "tool_use_id": tu,
    })
    .to_string()
}

fn hook(env: &Env, phase: &str, body: &str) {
    hook_with(env, phase, body, &[]);
}

/// runs one hook with extra environment variables, checking it never fails the tool call.
fn hook_with(env: &Env, phase: &str, body: &str, vars: &[(&str, &str)]) {
    let mut c = env.cmd();
    c.args(["hook", phase])
        .envs(vars.iter().copied())
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    let mut child = c.spawn().unwrap();
    {
        use std::io::Write;
        child
            .stdin
            .take()
            .unwrap()
            .write_all(body.as_bytes())
            .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success(), "hooks must never fail the tool call");
    assert!(out.stdout.is_empty(), "hooks print nothing on stdout");
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

#[test]
fn write_tool_creating_a_file_is_recorded_and_undone() {
    let env = Env::new();
    let path = env.path("new.md");
    let input = json!({ "file_path": path, "content": "# hello\n" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Write", input.clone(), "tu_1"),
    );
    let pending = env.find("file_create", &path);
    assert_eq!(pending["status"], "pending");

    fs::write(&path, "# hello\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Write", input, "tu_1"),
    );

    let a = env.find("file_create", &path);
    assert_eq!(a["status"], "recorded");
    assert_eq!(a["agent"], "claude-code");
    assert_eq!(a["session"], "sess-hook");
    assert_eq!(a["reversible"], true);
    env.ok(&["undo", &id(&a)]);
    assert!(!path.exists());
}

#[test]
fn edit_tool_with_a_relative_path_restores_the_pre_image() {
    let env = Env::new();
    let path = env.path("src.rs");
    fs::write(&path, "fn main() {}\n").unwrap();
    let input = json!({ "file_path": "src.rs", "old_string": "{}", "new_string": "{ todo!() }" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Edit", input.clone(), "tu_2"),
    );
    fs::write(&path, "fn main() { todo!() }\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Edit", input, "tu_2"),
    );

    let a = env.find("file_write", &path);
    let diff = env.ok(&["diff", &id(&a)]);
    assert!(diff.contains("-fn main() {}"), "{diff}");
    assert!(diff.contains("+fn main() { todo!() }"), "{diff}");
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read_to_string(&path).unwrap(), "fn main() {}\n");
}

#[test]
fn a_tool_call_that_changes_nothing_leaves_no_entry() {
    let env = Env::new();
    let path = env.path("same.txt");
    fs::write(&path, "same\n").unwrap();
    let input = json!({ "file_path": path, "old_string": "x", "new_string": "y" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Edit", input.clone(), "tu_3"),
    );
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Edit", input, "tu_3"),
    );
    assert!(env.log().is_empty());
}

#[test]
fn bash_records_the_command_and_each_file_it_changed() {
    let env = Env::new();
    fs::write(env.path("config.toml"), "debug = false\n").unwrap();
    let input = json!({ "command": "sed -i '' s/false/true/ config.toml && touch made.txt", "description": "turn on debug" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Bash", input.clone(), "tu_4"),
    );
    // the test plays the part of the shell command
    fs::write(env.path("config.toml"), "debug = true\n").unwrap();
    fs::write(env.path("made.txt"), "").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Bash", input, "tu_4"),
    );

    let log = env.log();
    let cmd = &log[0];
    assert_eq!(cmd["kind"], "command");
    assert_eq!(cmd["intent"], "turn on debug");
    assert_eq!(cmd["reversible"], false);
    let edit = env.find("file_write", &env.path("config.toml"));
    let made = env.find("file_create", &env.path("made.txt"));
    assert_eq!(edit["parent_id"], cmd["id"]);
    assert_eq!(made["parent_id"], cmd["id"]);

    let out = env.ok(&["undo", "--session", "sess-hook"]);
    assert!(out.contains("2 action(s) undone"), "{out}");
    assert_eq!(
        fs::read_to_string(env.path("config.toml")).unwrap(),
        "debug = false\n"
    );
    assert!(!env.path("made.txt").exists());
}

#[test]
fn web_fetch_is_recorded_as_a_network_call_that_cannot_be_undone() {
    let env = Env::new();
    let input = json!({ "url": "https://example.com/", "prompt": "summarise" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "WebFetch", input.clone(), "tu_5"),
    );
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "WebFetch", input, "tu_5"),
    );
    let log = env.log();
    assert_eq!(log.len(), 1);
    assert_eq!(log[0]["kind"], "network");
    assert_eq!(log[0]["reversible"], false);
    assert_eq!(log[0]["target"], "https://example.com/");
    let out = env.run(&["undo", &id(&log[0])]);
    assert_eq!(out.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&out.stderr).contains("network call"));
}

#[test]
fn read_only_tools_are_ignored() {
    let env = Env::new();
    let input = json!({ "file_path": env.path("x") });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Read", input, "tu_6"),
    );
    assert!(env.log().is_empty());
}

#[test]
fn bad_input_never_blocks_the_agent() {
    let env = Env::new();
    let out = env.with_stdin(&["hook", "pre"], "this is not json");
    assert_eq!(out.status.code(), Some(0));
    assert!(String::from_utf8_lossy(&out.stderr).contains("hook error"));
}

#[test]
fn install_prints_valid_settings_and_writes_nothing() {
    let env = Env::new();
    let home = tempfile::tempdir().unwrap();
    let run = |args: &[&str]| {
        env.cmd()
            .args(args)
            .env("HOME", home.path())
            .env("USERPROFILE", home.path())
            .env_remove("CLAUDE_CONFIG_DIR")
            .output()
            .unwrap()
    };
    let out = run(&["install", "claude-code", "--print"]);
    assert!(out.status.success());
    assert_eq!(out.stdout, footprints::CLAUDE_CODE_SETTINGS.as_bytes());
    let v: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(
        v["hooks"]["PreToolUse"][0]["hooks"][0]["command"],
        "footprints hook pre"
    );
    let refused = run(&["install", "claude-code"]);
    assert_eq!(refused.status.code(), Some(3));
    assert_eq!(fs::read_dir(home.path()).unwrap().count(), 0);
    assert_eq!(fs::read_dir(env.dir()).unwrap().count(), 0);
}

#[test]
fn powershell_is_recorded_like_bash() {
    // Claude Code's native Windows shell tool carries the same `command` field as Bash
    let env = Env::new();
    fs::write(env.path("notes.txt"), "old\n").unwrap();
    let input =
        json!({ "command": "Set-Content notes.txt new", "description": "rewrite the notes" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "PowerShell", input.clone(), "tu_ps"),
    );
    fs::write(env.path("notes.txt"), "new\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "PowerShell", input, "tu_ps"),
    );

    let log = env.log();
    let cmd = &log[0];
    assert_eq!(cmd["kind"], "command");
    assert_eq!(cmd["intent"], "rewrite the notes");
    let edit = env.find("file_write", &env.path("notes.txt"));
    assert_eq!(edit["parent_id"], cmd["id"]);
}

#[test]
fn bash_snapshot_over_budget_is_reported_not_guessed() {
    let env = Env::new();
    fs::write(env.path("big.txt"), "x".repeat(4096)).unwrap();
    let input = json!({ "command": "echo y > big.txt" });
    let body = payload(&env, "PreToolUse", "Bash", input.clone(), "tu_7");
    let out = env
        .cmd()
        .args(["hook", "pre"])
        .env("FOOTPRINTS_SNAPSHOT_BUDGET_BYTES", "100")
        .stdin(std::process::Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            c.stdin.take().unwrap().write_all(body.as_bytes())?;
            c.wait()
        })
        .unwrap();
    assert!(out.success());
    fs::write(env.path("big.txt"), "y\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Bash", input, "tu_7"),
    );
    let log = env.log();
    assert_eq!(log.len(), 1, "no file actions are guessed");
    assert!(
        log[0]["note"]
            .as_str()
            .unwrap()
            .contains("too large to snapshot")
    );
}

#[test]
fn a_post_hook_never_adopts_another_calls_pre_image() {
    let env = Env::new();
    let path = env.path("f.txt");
    fs::write(&path, "v0\n").unwrap();
    let input = json!({ "file_path": path, "content": "x" });
    // a call that was denied: pre only
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Write", input.clone(), "tu_denied"),
    );
    fs::write(&path, "v1 by the user\n").unwrap();
    // a later call whose pre hook never ran
    fs::write(&path, "v2 by the agent\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Write", input, "tu_later"),
    );

    let log = env.log();
    let later = log.iter().find(|a| a["tool_use_id"] == "tu_later").unwrap();
    assert_eq!(later["reversible"], false);
    let out = env.run(&["undo", &id(later)]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read_to_string(&path).unwrap(), "v2 by the agent\n");
}

// regression tests for the second review round

#[test]
fn a_failed_bash_call_still_records_its_file_changes() {
    let env = Env::new();
    fs::write(env.path("out.txt"), "old\n").unwrap();
    let input = json!({ "command": "echo new > out.txt && false" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Bash", input.clone(), "tu_f"),
    );
    fs::write(env.path("out.txt"), "new\n").unwrap();
    let mut body: serde_json::Value =
        serde_json::from_str(&payload(&env, "PostToolUseFailure", "Bash", input, "tu_f")).unwrap();
    body["error"] = json!("Exit code 1\nsomething broke");
    body["is_interrupt"] = json!(false);
    hook(&env, "post", &body.to_string());

    let cmd = &env.log()[0];
    assert_eq!(cmd["status"], "recorded");
    assert!(
        cmd["note"]
            .as_str()
            .unwrap()
            .contains("the tool call failed: Exit code 1")
    );
    let w = env.find("file_write", &env.path("out.txt"));
    env.ok(&["undo", &id(&w)]);
    assert_eq!(fs::read_to_string(env.path("out.txt")).unwrap(), "old\n");
}

#[test]
fn the_settings_snippet_registers_the_failure_hook() {
    let env = Env::new();
    let out = env.ok(&["install", "claude-code", "--print"]);
    let v: serde_json::Value = serde_json::from_str(&out).unwrap();
    assert_eq!(
        v["hooks"]["PostToolUseFailure"][0]["hooks"][0]["command"],
        "footprints hook post"
    );
}

#[test]
fn bash_pre_image_is_not_fooled_by_a_same_size_edit_that_keeps_the_mtime() {
    let env = Env::new();
    let f = env.path("f");
    fs::write(&f, "version A\n").unwrap();
    // an old mtime, so the cache is allowed to hold this file
    let sh = |script: &str| {
        assert!(
            std::process::Command::new("sh")
                .current_dir(env.dir())
                .args(["-c", script])
                .status()
                .unwrap()
                .success()
        )
    };
    sh("touch -t 202001010000 f");
    let ls = json!({ "command": "ls" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Bash", ls.clone(), "tu_a"),
    );
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Bash", ls, "tu_a"),
    );
    // the user rewrites f with the same size and puts the mtime back
    sh("cp -p f ref && printf 'version B\\n' > f && touch -r ref f && rm ref");
    let cmd = json!({ "command": "echo version C > f" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Bash", cmd.clone(), "tu_b"),
    );
    fs::write(&f, "version C\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Bash", cmd, "tu_b"),
    );

    let w = env.find("file_write", &f);
    env.ok(&["undo", &id(&w)]);
    assert_eq!(
        fs::read_to_string(&f).unwrap(),
        "version B\n",
        "the user's edit is kept"
    );
}

#[test]
fn relative_paths_without_a_cwd_are_stored_absolute_and_normalised() {
    let env = Env::new();
    fs::create_dir(env.path("sub")).unwrap();
    let body = json!({
        "session_id": "s",
        "tool_name": "Write",
        "tool_input": { "file_path": "sub/../rel.txt" },
        "tool_use_id": "tu_r"
    })
    .to_string();
    hook(&env, "pre", &body);
    fs::write(env.path("rel.txt"), "x\n").unwrap();
    hook(&env, "post", &body);
    let a = env.find("file_create", &env.path("rel.txt"));
    assert_eq!(a["status"], "recorded");
    // undo from another directory still finds the file
    let out = env
        .cmd()
        .args(["undo", &id(&a)])
        .current_dir(env.home.path())
        .output()
        .unwrap();
    assert!(out.status.success());
    assert!(!env.path("rel.txt").exists());
}

#[test]
fn a_post_hook_with_a_matching_id_but_another_file_is_not_paired() {
    let env = Env::new();
    fs::write(env.path("p1"), "one\n").unwrap();
    fs::write(env.path("p2"), "two\n").unwrap();
    let i1 = json!({ "file_path": env.path("p1") });
    let i2 = json!({ "file_path": env.path("p2") });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Edit", i1, "tu_same"),
    );
    fs::write(env.path("p2"), "two edited\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Edit", i2, "tu_same"),
    );
    let p2 = env.find("file_write", &env.path("p2"));
    assert_eq!(p2["reversible"], false, "no pre-image was taken for p2");
    let p1 = env.find("file_write", &env.path("p1"));
    assert_eq!(p1["status"], "pending");
}

/// runs an undo that must be refused and returns its message.
fn refused_undo(env: &Env, a: &serde_json::Value) -> String {
    let out = env.run(&["undo", &id(a)]);
    assert_eq!(
        out.status.code(),
        Some(3),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8_lossy(&out.stderr).into_owned()
}

fn note(a: &serde_json::Value) -> &str {
    a["note"].as_str().unwrap_or("")
}

// the tools in the Claude Code matcher that had no test of their own

#[test]
fn multiedit_restores_the_pre_image() {
    let env = Env::new();
    let path = env.path("lib.rs");
    fs::write(&path, "let a = 1;\nlet b = 2;\n").unwrap();
    let input = json!({
        "file_path": path,
        "edits": [
            { "old_string": "a = 1", "new_string": "a = 10" },
            { "old_string": "b = 2", "new_string": "b = 20" }
        ]
    });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "MultiEdit", input.clone(), "tu_me"),
    );
    fs::write(&path, "let a = 10;\nlet b = 20;\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "MultiEdit", input, "tu_me"),
    );
    let a = env.find("file_write", &path);
    assert_eq!(a["tool"], "MultiEdit");
    assert_eq!(a["reversible"], true, "{a}");
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read(&path).unwrap(), b"let a = 1;\nlet b = 2;\n");
}

#[test]
fn notebook_edit_uses_notebook_path_and_restores_bytes() {
    let env = Env::new();
    let path = env.path("study.ipynb");
    let before = b"{\"cells\":[{\"source\":[\"print(1)\"]}]}\n";
    fs::write(&path, before).unwrap();
    // NotebookEdit names its file in notebook_path, never file_path
    let input = json!({ "notebook_path": path, "cell_id": "c1", "new_source": "print(2)" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "NotebookEdit", input.clone(), "tu_nb"),
    );
    fs::write(&path, b"{\"cells\":[{\"source\":[\"print(2)\"]}]}\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "NotebookEdit", input, "tu_nb"),
    );
    let a = env.find("file_write", &path);
    assert_eq!(a["status"], "recorded");
    assert_eq!(a["reversible"], true, "{a}");
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read(&path).unwrap(), before);
}

#[test]
fn web_search_is_a_network_call() {
    let env = Env::new();
    let input = json!({ "query": "rust clonefile" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "WebSearch", input.clone(), "tu_ws"),
    );
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "WebSearch", input, "tu_ws"),
    );
    let log = env.log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["kind"], "network");
    assert_eq!(log[0]["status"], "recorded");
    assert_eq!(log[0]["target"], "search: rust clonefile");
    assert_eq!(log[0]["reversible"], false);
    let msg = refused_undo(&env, &log[0]);
    assert!(msg.contains("is a network call"), "{msg}");
}

// paths that are not regular files

#[cfg(unix)]
#[test]
fn a_write_through_a_symlink_is_never_reversible() {
    let env = Env::new();
    let real = env.path("real.txt");
    let link = env.path("link.txt");
    fs::write(&real, "real\n").unwrap();
    std::os::unix::fs::symlink("real.txt", &link).unwrap();
    let input = json!({ "file_path": link, "content": "new\n" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Write", input.clone(), "tu_ln"),
    );
    // the tool writes through the link, so the link itself stays a link
    fs::write(&link, "new\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Write", input, "tu_ln"),
    );
    let a = env.find("file_write", &link);
    assert_eq!(a["status"], "recorded");
    assert_eq!(a["reversible"], false, "{a}");
    assert!(note(&a).contains("it is a symlink"), "{a}");
    let msg = refused_undo(&env, &a);
    assert!(msg.contains("not reversible"), "{msg}");
    assert!(msg.contains("it is a symlink"), "{msg}");
    // nothing on disk moved
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(
        fs::read_link(&link).unwrap(),
        std::path::Path::new("real.txt")
    );
    assert_eq!(fs::read(&real).unwrap(), b"new\n");
}

#[test]
fn a_write_whose_path_is_a_directory_is_never_reversible() {
    let env = Env::new();
    // a file replaced by a folder: the old bytes are stored but the folder is not
    let swapped = env.path("swapped");
    fs::write(&swapped, "file\n").unwrap();
    let input = json!({ "file_path": swapped, "content": "x" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Write", input.clone(), "tu_d1"),
    );
    fs::remove_file(&swapped).unwrap();
    fs::create_dir(&swapped).unwrap();
    fs::write(swapped.join("inner.txt"), "inner\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Write", input, "tu_d1"),
    );
    // a folder at the path before and after, as a failed Write to a folder leaves it
    let folder = env.path("folder");
    fs::create_dir(&folder).unwrap();
    let input = json!({ "file_path": folder, "content": "x" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Write", input.clone(), "tu_d2"),
    );
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUseFailure", "Write", input, "tu_d2"),
    );

    for path in [&swapped, &folder] {
        let a = env.find("file_write", path);
        assert_eq!(a["status"], "recorded", "{a}");
        assert_eq!(a["reversible"], false, "{a}");
        assert!(note(&a).contains("it is a directory"), "{a}");
        let msg = refused_undo(&env, &a);
        assert!(msg.contains("not reversible"), "{msg}");
        assert!(msg.contains("it is a directory"), "{msg}");
        assert!(path.is_dir());
    }
    assert_eq!(fs::read(swapped.join("inner.txt")).unwrap(), b"inner\n");
    assert_eq!(fs::read_dir(&folder).unwrap().count(), 0);
}

// failed and interrupted calls

#[test]
fn a_failed_write_that_changed_nothing_leaves_no_entry() {
    let env = Env::new();
    let path = env.path("kept.txt");
    fs::write(&path, "kept\n").unwrap();
    let input = json!({ "file_path": path, "content": "never written\n" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Write", input.clone(), "tu_fn"),
    );
    let mut body: serde_json::Value = serde_json::from_str(&payload(
        &env,
        "PostToolUseFailure",
        "Write",
        input,
        "tu_fn",
    ))
    .unwrap();
    body["error"] = json!("EACCES: permission denied");
    hook(&env, "post", &body.to_string());
    assert!(env.log().is_empty(), "{:?}", env.log());
    assert_eq!(fs::read(&path).unwrap(), b"kept\n");
}

#[test]
fn a_failed_write_that_changed_the_file_is_still_undoable() {
    let env = Env::new();
    let path = env.path("half.txt");
    fs::write(&path, "whole\n").unwrap();
    let input = json!({ "file_path": path, "content": "whole and more\n" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Write", input.clone(), "tu_fc"),
    );
    // the write stopped part of the way through
    fs::write(&path, "wh").unwrap();
    let mut body: serde_json::Value = serde_json::from_str(&payload(
        &env,
        "PostToolUseFailure",
        "Write",
        input,
        "tu_fc",
    ))
    .unwrap();
    body["error"] = json!("ENOSPC: no space left on device\nat write");
    hook(&env, "post", &body.to_string());
    let a = env.find("file_write", &path);
    assert_eq!(a["status"], "recorded");
    assert_eq!(a["reversible"], true, "{a}");
    assert!(
        note(&a).contains("the tool call failed: ENOSPC: no space left on device"),
        "{a}"
    );
    assert!(
        !note(&a).contains("at write"),
        "only the first line is kept: {a}"
    );
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read(&path).unwrap(), b"whole\n");
}

#[test]
fn an_interrupted_call_is_noted() {
    let env = Env::new();
    let input = json!({ "command": "sleep 100" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Bash", input.clone(), "tu_int"),
    );
    let mut body: serde_json::Value = serde_json::from_str(&payload(
        &env,
        "PostToolUseFailure",
        "Bash",
        input,
        "tu_int",
    ))
    .unwrap();
    body["error"] = json!("Interrupted by user");
    body["is_interrupt"] = json!(true);
    hook(&env, "post", &body.to_string());
    let log = env.log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["status"], "recorded");
    let n = note(&log[0]);
    assert!(n.contains("the tool call was interrupted"), "{n}");
    assert!(!n.contains("the tool call failed"), "{n}");
}

// post hooks with no pre hook

#[test]
fn a_post_only_bash_call_says_changes_were_not_recorded() {
    let env = Env::new();
    fs::write(env.path("out.txt"), "old\n").unwrap();
    let input = json!({ "command": "echo new > out.txt", "description": "overwrite" });
    // the pre hook never ran, so the change cannot be told apart from anything else
    fs::write(env.path("out.txt"), "new\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Bash", input, "tu_po"),
    );
    let log = env.log();
    assert_eq!(log.len(), 1, "no file change is guessed: {log:?}");
    assert_eq!(log[0]["kind"], "command");
    assert_eq!(log[0]["status"], "recorded");
    assert_eq!(log[0]["target"], "echo new > out.txt");
    assert_eq!(log[0]["intent"], "overwrite");
    assert_eq!(log[0]["reversible"], false);
    assert!(
        note(&log[0])
            .contains("no pre-image: the pre hook did not run, so file changes were not recorded"),
        "{}",
        log[0]
    );
    assert_eq!(fs::read(env.path("out.txt")).unwrap(), b"new\n");
}

#[test]
fn a_post_only_web_fetch_is_recorded() {
    let env = Env::new();
    let input = json!({ "url": "https://example.org/a", "prompt": "read" });
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "WebFetch", input, "tu_wf"),
    );
    let log = env.log();
    assert_eq!(log.len(), 1, "{log:?}");
    assert_eq!(log[0]["kind"], "network");
    assert_eq!(log[0]["status"], "recorded");
    assert_eq!(log[0]["target"], "https://example.org/a");
    assert_eq!(log[0]["tool"], "WebFetch");
    assert_eq!(log[0]["reversible"], false);
    assert_eq!(note(&log[0]), "network call; it cannot be undone");
    let msg = refused_undo(&env, &log[0]);
    assert!(msg.contains("is a network call"), "{msg}");
}

#[test]
fn a_background_command_is_noted() {
    let env = Env::new();
    let input = json!({ "command": "npm run dev > dev.log", "run_in_background": true });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Bash", input.clone(), "tu_bg"),
    );
    fs::write(env.path("dev.log"), "started\n").unwrap();
    hook(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Bash", input, "tu_bg"),
    );
    let cmd = env
        .log()
        .into_iter()
        .find(|a| a["kind"] == "command")
        .unwrap();
    let n = note(&cmd);
    assert!(
        n.contains("the command was started in the background, so only changes made before this hook ran were recorded"),
        "{n}"
    );
    assert!(n.contains("1 file change(s) recorded"), "{n}");
    let made = env.find("file_create", &env.path("dev.log"));
    assert_eq!(made["parent_id"], cmd["id"]);
}

// a command whose working directory outgrows the limits between the pre and post hooks

#[test]
fn a_command_that_outgrows_the_file_cap_says_so() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "a\n").unwrap();
    let input = json!({ "command": "make many" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Bash", input.clone(), "tu_cap"),
    );
    for i in 0..6 {
        fs::write(env.path(&format!("gen{i}.txt")), "g\n").unwrap();
    }
    hook_with(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Bash", input, "tu_cap"),
        &[("FOOTPRINTS_MAX_FILES", "3")],
    );
    let cmd = env
        .log()
        .into_iter()
        .find(|a| a["kind"] == "command")
        .unwrap();
    let n = note(&cmd);
    assert!(
        n.contains("the directory grew past 3 files, so files beyond that were not checked"),
        "{n}"
    );
}

#[test]
fn a_command_that_runs_out_of_time_says_so() {
    let env = Env::new();
    let input = json!({ "command": "make many" });
    hook(
        &env,
        "pre",
        &payload(&env, "PreToolUse", "Bash", input.clone(), "tu_time"),
    );
    for i in 0..3 {
        fs::write(env.path(&format!("gen{i}.txt")), "g\n").unwrap();
    }
    // no time at all for the post hook, so not one changed path is checked
    hook_with(
        &env,
        "post",
        &payload(&env, "PostToolUse", "Bash", input, "tu_time"),
        &[("FOOTPRINTS_SNAPSHOT_SECONDS", "0")],
    );
    let log = env.log();
    let cmd = log.iter().find(|a| a["kind"] == "command").unwrap();
    let n = note(cmd);
    assert!(
        n.contains("3 changed path(s) were not recorded because the hook ran out of time"),
        "{n}"
    );
    assert!(n.contains("0 file change(s) recorded"), "{n}");
    assert_eq!(log.len(), 1, "{log:?}");
}
