//! sample payloads for the Cursor, Codex CLI and Gemini CLI hook adapters, shaped after each
//! agent's own hook documentation.

mod common;

use common::{Env, id};
use serde_json::{Value, json};
use std::fs;

/// runs one hook and returns what it printed, checking it never fails the agent's call.
fn hook(env: &Env, from: &str, phase: &str, body: &Value) -> String {
    let out = env.with_stdin(&["hook", phase, "--from", from], &body.to_string());
    assert!(out.status.success(), "hooks must never fail the tool call");
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

// Cursor

fn cursor(env: &Env, event: &str, extra: Value) -> Value {
    let mut v = json!({
        "conversation_id": "conv-1",
        "generation_id": "gen-1",
        "hook_event_name": event,
        "workspace_roots": [env.dir()],
        "cursor_version": "2.0.0",
    });
    for (k, val) in extra.as_object().unwrap() {
        v[k] = val.clone();
    }
    v
}

#[test]
fn cursor_shell_hooks_record_the_command_and_its_file_changes() {
    let env = Env::new();
    fs::write(env.path("app.cfg"), "port = 80\n").unwrap();
    let before = cursor(
        &env,
        "beforeShellExecution",
        json!({ "command": "sed -i s/80/8080/ app.cfg", "cwd": env.dir(), "sandbox": false }),
    );
    let reply = hook(&env, "cursor", "pre", &before);
    let reply: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(
        reply["permission"], "allow",
        "Cursor needs an explicit allow"
    );

    fs::write(env.path("app.cfg"), "port = 8080\n").unwrap();
    // afterShellExecution has no cwd, so pairing relies on the conversation and command
    let after = cursor(
        &env,
        "afterShellExecution",
        json!({ "command": "sed -i s/80/8080/ app.cfg", "output": "", "duration": 12 }),
    );
    assert_eq!(hook(&env, "cursor", "post", &after), "");

    let log = env.log();
    assert_eq!(log[0]["kind"], "command");
    assert_eq!(log[0]["agent"], "cursor");
    assert_eq!(log[0]["session"], "conv-1");
    assert_eq!(log[0]["status"], "recorded");
    let edit = env.find("file_write", &env.path("app.cfg"));
    assert_eq!(edit["parent_id"], log[0]["id"]);
    env.ok(&["undo", &id(&edit)]);
    assert_eq!(
        fs::read_to_string(env.path("app.cfg")).unwrap(),
        "port = 80\n"
    );
}

#[test]
fn cursor_file_edit_rebuilds_the_pre_image_when_it_is_exact() {
    let env = Env::new();
    let f = env.path("main.rs");
    fs::write(&f, "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
    // Cursor reports the edit only after it is on disk
    fs::write(&f, "fn main() {\n    println!(\"hello\");\n}\n").unwrap();
    let ev = cursor(
        &env,
        "afterFileEdit",
        json!({
            "file_path": f,
            "edits": [{ "old_string": "println!(\"hi\");", "new_string": "println!(\"hello\");" }]
        }),
    );
    hook(&env, "cursor", "post", &ev);
    let a = env.find("file_write", &f);
    assert_eq!(a["reversible"], true, "{}", a["note"]);
    let diff = env.ok(&["diff", &id(&a)]);
    assert!(diff.contains("-    println!(\"hi\");"), "{diff}");
    env.ok(&["undo", &id(&a)]);
    assert_eq!(
        fs::read_to_string(&f).unwrap(),
        "fn main() {\n    println!(\"hi\");\n}\n"
    );
}

#[test]
fn cursor_file_edit_that_cannot_be_reversed_exactly_is_not_reversible() {
    let env = Env::new();
    let f = env.path("dup.txt");
    // the new text appears twice, so which copy was edited is unknown
    fs::write(&f, "b\nb\n").unwrap();
    let ev = cursor(
        &env,
        "afterFileEdit",
        json!({ "file_path": f, "edits": [{ "old_string": "a", "new_string": "b" }] }),
    );
    hook(&env, "cursor", "post", &ev);
    let a = env.find("file_write", &f);
    assert_eq!(a["reversible"], false);
    assert!(a["note"].as_str().unwrap().contains("no pre-image"));
}

#[test]
fn cursor_pre_hook_still_allows_after_bad_input() {
    let env = Env::new();
    let out = env.with_stdin(&["hook", "pre", "--from", "cursor"], "not json");
    assert!(out.status.success());
    let v: Value = serde_json::from_str(&String::from_utf8_lossy(&out.stdout)).unwrap();
    assert_eq!(v["permission"], "allow");
}

// Codex CLI

fn codex(env: &Env, event: &str, tool: &str, input: Value, tu: &str) -> Value {
    json!({
        "session_id": "thr_1",
        "turn_id": "turn_1",
        "transcript_path": null,
        "cwd": env.dir(),
        "hook_event_name": event,
        "model": "gpt-5-codex",
        "permission_mode": "default",
        "tool_name": tool,
        "tool_input": input,
        "tool_use_id": tu,
    })
}

#[test]
fn codex_apply_patch_records_every_file_in_the_patch() {
    let env = Env::new();
    fs::write(env.path("keep.txt"), "old line\n").unwrap();
    fs::write(env.path("gone.txt"), "bye\n").unwrap();
    fs::write(env.path("from.txt"), "moving\n").unwrap();
    let patch = "*** Begin Patch\n\
                 *** Update File: keep.txt\n@@\n-old line\n+new line\n\
                 *** Add File: src/added.txt\n+fresh\n\
                 *** Delete File: gone.txt\n\
                 *** Update File: from.txt\n*** Move to: to.txt\n@@\n moving\n\
                 *** End Patch\n";
    let input = json!({ "command": patch });
    assert_eq!(
        hook(
            &env,
            "codex",
            "pre",
            &codex(&env, "PreToolUse", "apply_patch", input.clone(), "call_1")
        ),
        ""
    );
    // the test plays the part of apply_patch
    fs::write(env.path("keep.txt"), "new line\n").unwrap();
    fs::create_dir_all(env.path("src")).unwrap();
    fs::write(env.path("src/added.txt"), "fresh\n").unwrap();
    fs::remove_file(env.path("gone.txt")).unwrap();
    fs::rename(env.path("from.txt"), env.path("to.txt")).unwrap();
    hook(
        &env,
        "codex",
        "post",
        &codex(&env, "PostToolUse", "apply_patch", input, "call_1"),
    );

    let log = env.log();
    assert!(log.iter().all(|a| a["agent"] == "codex"));
    assert!(log.iter().all(|a| a["status"] == "recorded"), "{log:?}");
    env.find("file_write", &env.path("keep.txt"));
    env.find("file_create", &env.path("src/added.txt"));
    env.find("file_delete", &env.path("gone.txt"));
    env.find("file_delete", &env.path("from.txt"));
    env.find("file_create", &env.path("to.txt"));

    let out = env.ok(&["undo", "--session", "thr_1"]);
    assert!(out.contains("5 action(s) undone"), "{out}");
    assert_eq!(
        fs::read_to_string(env.path("keep.txt")).unwrap(),
        "old line\n"
    );
    assert_eq!(fs::read_to_string(env.path("gone.txt")).unwrap(), "bye\n");
    assert_eq!(
        fs::read_to_string(env.path("from.txt")).unwrap(),
        "moving\n"
    );
    assert!(!env.path("to.txt").exists());
    assert!(!env.path("src/added.txt").exists());
}

#[test]
fn codex_bash_records_file_changes_like_claude_code() {
    let env = Env::new();
    let input = json!({ "command": "echo hi > out.txt" });
    hook(
        &env,
        "codex",
        "pre",
        &codex(&env, "PreToolUse", "Bash", input.clone(), "call_2"),
    );
    fs::write(env.path("out.txt"), "hi\n").unwrap();
    hook(
        &env,
        "codex",
        "post",
        &codex(&env, "PostToolUse", "Bash", input, "call_2"),
    );
    let made = env.find("file_create", &env.path("out.txt"));
    assert_eq!(made["agent"], "codex");
    assert_eq!(made["reversible"], true);
}

#[test]
fn codex_mcp_tools_are_ignored() {
    let env = Env::new();
    hook(
        &env,
        "codex",
        "pre",
        &codex(
            &env,
            "PreToolUse",
            "mcp__github__create_issue",
            json!({ "title": "x" }),
            "call_3",
        ),
    );
    assert!(env.log().is_empty());
}

// Gemini CLI

fn gemini(env: &Env, event: &str, tool: &str, input: Value, response: Option<Value>) -> Value {
    let mut v = json!({
        "session_id": "gem-1",
        "transcript_path": "/tmp/gem.json",
        "cwd": env.dir(),
        "hook_event_name": event,
        "timestamp": "2026-11-05T10:00:00Z",
        "tool_name": tool,
        "tool_input": input,
    });
    if let Some(r) = response {
        v["tool_response"] = r;
    }
    v
}

#[test]
fn gemini_write_file_and_replace_are_recorded_and_undone() {
    let env = Env::new();
    let f = env.path("notes.md");
    let input = json!({ "file_path": f, "content": "# notes\n" });
    let reply = hook(
        &env,
        "gemini",
        "pre",
        &gemini(&env, "BeforeTool", "write_file", input.clone(), None),
    );
    assert_eq!(reply.trim(), "{}", "Gemini CLI parses stdout as JSON");
    fs::write(&f, "# notes\n").unwrap();
    hook(
        &env,
        "gemini",
        "post",
        &gemini(
            &env,
            "AfterTool",
            "write_file",
            input,
            Some(json!({ "llmContent": "ok", "returnDisplay": "ok" })),
        ),
    );
    let created = env.find("file_create", &f);
    assert_eq!(created["agent"], "gemini-cli");
    assert_eq!(created["status"], "recorded");

    let input = json!({ "file_path": f, "old_string": "notes", "new_string": "plans", "instruction": "rename" });
    hook(
        &env,
        "gemini",
        "pre",
        &gemini(&env, "BeforeTool", "replace", input.clone(), None),
    );
    fs::write(&f, "# plans\n").unwrap();
    hook(
        &env,
        "gemini",
        "post",
        &gemini(&env, "AfterTool", "replace", input, Some(json!({}))),
    );
    let edit = env.find("file_write", &f);
    env.ok(&["undo", &id(&edit)]);
    assert_eq!(fs::read_to_string(&f).unwrap(), "# notes\n");
}

#[test]
fn gemini_shell_uses_dir_path_and_a_failure_is_noted() {
    let env = Env::new();
    fs::create_dir(env.path("pkg")).unwrap();
    let input = json!({ "command": "make", "description": "build it", "dir_path": "pkg" });
    hook(
        &env,
        "gemini",
        "pre",
        &gemini(&env, "BeforeTool", "run_shell_command", input.clone(), None),
    );
    fs::write(env.path("pkg/out.o"), "obj").unwrap();
    hook(
        &env,
        "gemini",
        "post",
        &gemini(
            &env,
            "AfterTool",
            "run_shell_command",
            input,
            Some(json!({ "error": { "message": "make: *** [all] Error 2" } })),
        ),
    );
    let cmd = &env.log()[0];
    assert_eq!(cmd["intent"], "build it");
    let note = cmd["note"].as_str().unwrap();
    assert!(note.contains("Error 2"), "{note}");
    env.find("file_create", &env.path("pkg/out.o"));
}

#[test]
fn gemini_web_tools_are_network_calls() {
    let env = Env::new();
    for (tool, input) in [
        (
            "web_fetch",
            json!({ "prompt": "summarise https://example.com/" }),
        ),
        ("google_web_search", json!({ "query": "rust fanotify" })),
    ] {
        hook(
            &env,
            "gemini",
            "pre",
            &gemini(&env, "BeforeTool", tool, input.clone(), None),
        );
        hook(
            &env,
            "gemini",
            "post",
            &gemini(&env, "AfterTool", tool, input, Some(json!({}))),
        );
    }
    let log = env.log();
    assert_eq!(log.len(), 2);
    assert!(log.iter().all(|a| a["kind"] == "network"));
    assert_eq!(log[0]["target"], "fetch: summarise https://example.com/");
    assert_eq!(log[1]["target"], "search: rust fanotify");
}

// install snippets

#[test]
fn every_install_snippet_is_valid_json_and_only_prints() {
    let env = Env::new();
    let home = tempfile::tempdir().unwrap();
    for (agent, check, snippet) in [
        (
            "cursor",
            "/hooks/beforeShellExecution/0/command",
            footprints::CURSOR_HOOKS,
        ),
        (
            "codex",
            "/hooks/PreToolUse/0/hooks/0/command",
            footprints::CODEX_HOOKS,
        ),
        (
            "gemini",
            "/hooks/BeforeTool/0/hooks/0/command",
            footprints::GEMINI_SETTINGS,
        ),
        (
            "claude-code",
            "/hooks/PreToolUse/0/hooks/0/command",
            footprints::CLAUDE_CODE_SETTINGS,
        ),
    ] {
        let run = |args: &[&str]| {
            env.cmd()
                .args(args)
                .env("HOME", home.path())
                .env("USERPROFILE", home.path())
                .env_remove("CLAUDE_CONFIG_DIR")
                .env_remove("CODEX_HOME")
                .env_remove("GEMINI_CLI_HOME")
                .output()
                .unwrap()
        };
        let out = run(&["install", agent, "--print"]);
        assert!(out.status.success());
        assert_eq!(out.stdout, snippet.as_bytes(), "{agent}");
        let v: Value = serde_json::from_slice(&out.stdout).unwrap();
        let cmd = v.pointer(check).and_then(Value::as_str).unwrap();
        assert!(cmd.starts_with("footprints hook pre"), "{agent}: {cmd}");
        // without a terminal and without --yes the bare command shows the change and refuses
        let refused = run(&["install", agent]);
        assert_eq!(refused.status.code(), Some(3), "{agent}");
    }
    assert_eq!(
        fs::read_dir(env.dir()).unwrap().count(),
        0,
        "nothing is written"
    );
    assert_eq!(
        fs::read_dir(home.path()).unwrap().count(),
        0,
        "nothing is written in the home folder"
    );
}

// regression tests for the second review

#[test]
fn cursor_write_and_delete_pair_by_call_id_with_a_real_pre_image() {
    let env = Env::new();
    let f = env.path("doc.md");
    fs::write(&f, "first\n").unwrap();
    let tool = |event: &str, name: &str, tu: &str| {
        cursor(
            &env,
            event,
            json!({
                "tool_name": name,
                "tool_input": { "file_path": f, "content": "second\n" },
                "tool_use_id": tu,
                "cwd": env.dir(),
            }),
        )
    };
    let reply = hook(&env, "cursor", "pre", &tool("preToolUse", "Write", "tu_w"));
    assert_eq!(
        serde_json::from_str::<Value>(&reply).unwrap()["permission"],
        "allow"
    );
    fs::write(&f, "second\n").unwrap();
    assert_eq!(
        hook(
            &env,
            "cursor",
            "post",
            &tool("postToolUse", "Write", "tu_w")
        ),
        ""
    );
    // Cursor also reports the same edit through afterFileEdit, which must not add a row
    let after = cursor(
        &env,
        "afterFileEdit",
        json!({ "file_path": f, "edits": [{ "old_string": "first", "new_string": "second" }] }),
    );
    hook(&env, "cursor", "post", &after);
    let writes: Vec<Value> = env
        .log()
        .into_iter()
        .filter(|a| a["target"] == *f.to_string_lossy())
        .collect();
    assert_eq!(writes.len(), 1, "{writes:?}");
    assert_eq!(writes[0]["tool_use_id"], "tu_w");
    assert_eq!(writes[0]["reversible"], true);

    hook(&env, "cursor", "pre", &tool("preToolUse", "Delete", "tu_d"));
    fs::remove_file(&f).unwrap();
    hook(
        &env,
        "cursor",
        "post",
        &tool("postToolUse", "Delete", "tu_d"),
    );
    let gone = env.find("file_delete", &f);
    env.ok(&["undo", &id(&gone)]);
    assert_eq!(fs::read_to_string(&f).unwrap(), "second\n");
}

#[test]
fn gemini_replace_never_adopts_a_pre_image_from_a_denied_call() {
    let env = Env::new();
    let f = env.path("cfg.txt");
    fs::write(&f, "mode = a\n").unwrap();
    let input = json!({ "file_path": f, "old_string": "mode = b", "new_string": "mode = c" });
    // a BeforeTool whose call was denied leaves a pending row holding "mode = a"
    hook(
        &env,
        "gemini",
        "pre",
        &gemini(&env, "BeforeTool", "replace", input.clone(), None),
    );
    // the person edits the file, then a later call's BeforeTool never runs
    fs::write(&f, "mode = b\n").unwrap();
    fs::write(&f, "mode = c\n").unwrap();
    hook(
        &env,
        "gemini",
        "post",
        &gemini(&env, "AfterTool", "replace", input, Some(json!({}))),
    );
    let a = env.find("file_write", &f);
    assert_eq!(a["reversible"], false, "{a}");
    let out = env.run(&["undo", &id(&a)]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read_to_string(&f).unwrap(), "mode = c\n");
}

#[test]
fn codex_patch_under_a_matcher_alias_is_still_read_as_a_patch() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "x\n").unwrap();
    let patch = "  *** Begin Patch\n  *** Update File: a.txt\n@@\n-x\n+y\n  *** End Patch\n";
    let input = json!({ "command": patch });
    hook(
        &env,
        "codex",
        "pre",
        &codex(&env, "PreToolUse", "Edit", input.clone(), "call_alias"),
    );
    fs::write(env.path("a.txt"), "y\n").unwrap();
    hook(
        &env,
        "codex",
        "post",
        &codex(&env, "PostToolUse", "Edit", input, "call_alias"),
    );
    let a = env.find("file_write", &env.path("a.txt"));
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read_to_string(env.path("a.txt")).unwrap(), "x\n");
}

#[cfg(windows)]
#[test]
fn windows_spellings_of_one_file_pair_into_one_entry() {
    let env = Env::new();
    let f = env.path("Notes.txt");
    fs::write(&f, "v1\n").unwrap();
    let upper = f.to_string_lossy().to_uppercase();
    let slashed = f.to_string_lossy().replace('\\', "/") + ".";
    hook(
        &env,
        "gemini",
        "pre",
        &gemini(
            &env,
            "BeforeTool",
            "write_file",
            json!({ "file_path": upper }),
            None,
        ),
    );
    fs::write(&f, "v2\n").unwrap();
    hook(
        &env,
        "gemini",
        "post",
        &gemini(
            &env,
            "AfterTool",
            "write_file",
            json!({ "file_path": slashed }),
            Some(json!({})),
        ),
    );
    let rows = env.log();
    assert_eq!(rows.len(), 1, "{rows:?}");
    assert_eq!(rows[0]["status"], "recorded");
    assert_eq!(rows[0]["reversible"], true);
}

// failures, argument lists and pairing without a call id

#[test]
fn cursor_failure_hook_records_the_error_message() {
    let env = Env::new();
    let f = env.path("plan.md");
    fs::write(&f, "one\n").unwrap();
    let tool = |event: &str, extra: Value| {
        let mut v = cursor(
            &env,
            event,
            json!({
                "tool_name": "Write",
                "tool_input": { "file_path": f, "content": "one two\n" },
                "tool_use_id": "tu_cf",
                "cwd": env.dir(),
            }),
        );
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        v
    };
    hook(&env, "cursor", "pre", &tool("preToolUse", json!({})));
    fs::write(&f, "on").unwrap();
    let reply = hook(
        &env,
        "cursor",
        "post",
        &tool(
            "postToolUseFailure",
            json!({ "error_message": "disk quota exceeded", "failure_type": "error" }),
        ),
    );
    assert_eq!(reply, "");
    let a = env.find("file_write", &f);
    assert_eq!(a["agent"], "cursor");
    assert_eq!(a["status"], "recorded");
    assert!(
        a["note"]
            .as_str()
            .unwrap()
            .contains("the tool call failed: disk quota exceeded"),
        "{a}"
    );
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read(&f).unwrap(), b"one\n");
}

#[test]
fn gemini_string_error_is_noted() {
    let env = Env::new();
    let input = json!({ "query": "footprints undo" });
    hook(
        &env,
        "gemini",
        "pre",
        &gemini(&env, "BeforeTool", "google_web_search", input.clone(), None),
    );
    hook(
        &env,
        "gemini",
        "post",
        &gemini(
            &env,
            "AfterTool",
            "google_web_search",
            input,
            Some(json!({ "error": "search quota exceeded" })),
        ),
    );
    let log = env.log();
    assert_eq!(log.len(), 1, "{log:?}");
    let note = log[0]["note"].as_str().unwrap();
    assert!(
        note.contains("the tool call failed: search quota exceeded"),
        "{note}"
    );
}

#[test]
fn codex_command_as_an_argument_list_is_joined() {
    let env = Env::new();
    let input = json!({ "command": ["bash", "-lc", "echo hi > out.txt"] });
    hook(
        &env,
        "codex",
        "pre",
        &codex(&env, "PreToolUse", "Bash", input.clone(), "call_argv"),
    );
    fs::write(env.path("out.txt"), "hi\n").unwrap();
    hook(
        &env,
        "codex",
        "post",
        &codex(&env, "PostToolUse", "Bash", input, "call_argv"),
    );
    let log = env.log();
    let cmds: Vec<&Value> = log.iter().filter(|a| a["kind"] == "command").collect();
    assert_eq!(cmds.len(), 1, "the pre and post hooks pair: {log:?}");
    assert_eq!(cmds[0]["target"], "bash -lc 'echo hi > out.txt'");
    assert_eq!(cmds[0]["status"], "recorded");
    let made = env.find("file_create", &env.path("out.txt"));
    assert_eq!(made["parent_id"], cmds[0]["id"]);
    env.ok(&["undo", &id(&made)]);
    assert!(!env.path("out.txt").exists());
}

#[test]
fn gemini_replace_with_allow_multiple_restores_bytes() {
    let env = Env::new();
    let f = env.path("names.txt");
    fs::write(&f, "old, old and old\n").unwrap();
    let input = json!({
        "file_path": f,
        "old_string": "old",
        "new_string": "new",
        "allow_multiple": true
    });
    hook(
        &env,
        "gemini",
        "pre",
        &gemini(&env, "BeforeTool", "replace", input.clone(), None),
    );
    fs::write(&f, "new, new and new\n").unwrap();
    hook(
        &env,
        "gemini",
        "post",
        &gemini(&env, "AfterTool", "replace", input, Some(json!({}))),
    );
    let a = env.find("file_write", &f);
    assert_eq!(a["reversible"], true, "{a}");
    env.ok(&["undo", &id(&a)]);
    assert_eq!(fs::read(&f).unwrap(), b"old, old and old\n");
}

#[test]
fn gemini_replace_with_an_ambiguous_old_string_is_not_paired() {
    let env = Env::new();
    let f = env.path("twice.txt");
    fs::write(&f, "x = 1\nx = 1\n").unwrap();
    // without allow_multiple the old text must occur once, so this pre-image proves nothing
    let input = json!({ "file_path": f, "old_string": "x = 1", "new_string": "x = 2" });
    hook(
        &env,
        "gemini",
        "pre",
        &gemini(&env, "BeforeTool", "replace", input.clone(), None),
    );
    fs::write(&f, "x = 2\nx = 1\n").unwrap();
    hook(
        &env,
        "gemini",
        "post",
        &gemini(&env, "AfterTool", "replace", input, Some(json!({}))),
    );
    let a = env.find("file_write", &f);
    assert_eq!(a["status"], "recorded");
    assert_eq!(a["reversible"], false, "{a}");
    let out = env.run(&["undo", &id(&a)]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read(&f).unwrap(), b"x = 2\nx = 1\n");
}

#[test]
fn gemini_pending_row_overtaken_by_a_newer_record_is_not_adopted() {
    let env = Env::new();
    let f = env.path("shared.txt");
    fs::write(&f, "v0\n").unwrap();
    let input = json!({ "file_path": f, "content": "v2\n" });
    // a BeforeTool whose call never finished leaves a pending row holding v0
    hook(
        &env,
        "gemini",
        "pre",
        &gemini(&env, "BeforeTool", "write_file", input.clone(), None),
    );
    // another agent then records its own write of the same file
    let other = json!({
        "session_id": "other",
        "cwd": env.dir(),
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_input": { "file_path": f, "content": "v1\n" },
        "tool_use_id": "tu_other",
    });
    hook(&env, "claude-code", "pre", &other);
    fs::write(&f, "v1\n").unwrap();
    hook(&env, "claude-code", "post", &other);
    // Gemini's next write reaches only its AfterTool
    fs::write(&f, "v2\n").unwrap();
    hook(
        &env,
        "gemini",
        "post",
        &gemini(&env, "AfterTool", "write_file", input, Some(json!({}))),
    );
    let gem = env
        .log()
        .into_iter()
        .rev()
        .find(|a| a["agent"] == "gemini-cli" && a["status"] == "recorded")
        .unwrap();
    assert_eq!(gem["reversible"], false, "v0 would erase v1: {gem}");
    let out = env.run(&["undo", &id(&gem)]);
    assert_eq!(out.status.code(), Some(3));
    assert_eq!(fs::read(&f).unwrap(), b"v2\n");
}

// replies when the hook cannot run

/// runs a hook with its own FOOTPRINTS_HOME and returns what it printed.
fn hook_in(env: &Env, home: &std::path::Path, args: &[&str], input: &str) -> std::process::Output {
    use std::io::Write;
    let mut child = env
        .cmd()
        .env("FOOTPRINTS_HOME", home)
        .args(args)
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    child.wait_with_output().unwrap()
}

#[test]
fn every_dialect_replies_safely_when_the_hook_cannot_run() {
    let env = Env::new();
    let target = env.path("w.txt");
    let not_a_folder = env.home.path().join("home-file");
    fs::write(&not_a_folder, "keep\n").unwrap();
    let body = json!({
        "session_id": "s",
        "cwd": env.dir(),
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_input": { "file_path": target, "content": "x" },
        "tool_use_id": "tu_safe",
    })
    .to_string();
    let allow = "{\"permission\":\"allow\"}\n";
    for (from, phase, want) in [
        ("claude-code", "pre", ""),
        ("claude-code", "post", ""),
        ("cursor", "pre", allow),
        ("cursor", "post", ""),
        ("codex", "pre", ""),
        ("codex", "post", ""),
        ("gemini", "pre", "{}\n"),
        ("gemini", "post", "{}\n"),
        // an agent name clap does not know gets the reply that blocks nothing
        ("bogus", "pre", ""),
        ("bogus", "post", ""),
    ] {
        let cases: [(&str, std::process::Output); 3] = [
            (
                "a bad flag",
                env.with_stdin(&["hook", phase, "--from", from, "--no-such-flag"], &body),
            ),
            (
                "empty stdin",
                env.with_stdin(&["hook", phase, "--from", from], ""),
            ),
            (
                "a FOOTPRINTS_HOME that is a file",
                hook_in(&env, &not_a_folder, &["hook", phase, "--from", from], &body),
            ),
        ];
        for (case, out) in cases {
            let what = format!("{from} {phase} with {case}");
            assert_eq!(out.status.code(), Some(0), "{what}");
            assert_eq!(String::from_utf8_lossy(&out.stdout), want, "{what}");
            assert!(
                String::from_utf8_lossy(&out.stderr).contains("footprints: hook error"),
                "{what}: {}",
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }
    assert!(!target.exists());
    assert_eq!(fs::read(&not_a_folder).unwrap(), b"keep\n");
    assert!(env.log().is_empty(), "nothing was recorded");
}

#[test]
fn hook_agent_flag_overrides_the_stored_name() {
    let env = Env::new();
    let input = json!({ "query": "who am i" });
    for (phase, event) in [("pre", "BeforeTool"), ("post", "AfterTool")] {
        let body = gemini(
            &env,
            event,
            "google_web_search",
            input.clone(),
            Some(json!({})),
        );
        let out = env.with_stdin(
            &["hook", phase, "--from", "gemini", "--agent", "night-shift"],
            &body.to_string(),
        );
        assert!(out.status.success());
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        assert_eq!(String::from_utf8_lossy(&out.stdout), "{}\n");
    }
    let log = env.log();
    assert_eq!(log.len(), 1, "the pre and post hooks pair: {log:?}");
    assert_eq!(log[0]["agent"], "night-shift");
    assert_eq!(log[0]["status"], "recorded");
}

// every tool every example hook block selects

/// the tool names in a matcher such as `Write|Edit` or `^(Bash|apply_patch)$`.
fn matcher_names(m: &str) -> Vec<&str> {
    let inner = m
        .trim_start_matches('^')
        .trim_end_matches('$')
        .trim_start_matches('(')
        .trim_end_matches(')');
    let names: Vec<&str> = inner.split('|').collect();
    for n in &names {
        assert!(
            !n.is_empty() && n.chars().all(|c| c.is_ascii_alphanumeric() || c == '_'),
            "matcher {m:?} is more than a list of names, so this test cannot read it"
        );
    }
    names
}

/// every hook command in one matcher entry: Cursor puts it on the entry, the others nest it.
fn entry_commands(entry: &Value) -> Vec<String> {
    if let Some(c) = entry["command"].as_str() {
        return vec![c.to_string()];
    }
    entry["hooks"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["command"].as_str().unwrap().to_string())
        .collect()
}

/// runs one example hook command on `body` in a fresh ledger and returns the rows it left.
fn run_example(command: &str, body: &Value, setup: impl Fn(&Env)) -> Vec<Value> {
    let env = Env::new();
    setup(&env);
    let mut words = command.split_whitespace();
    assert_eq!(words.next(), Some("footprints"), "{command}");
    let args: Vec<&str> = words.collect();
    let body = body.to_string().replace("@DIR@", &json_path(&env.dir()));
    let out = env.with_stdin(&args, &body);
    assert!(out.status.success(), "{command}");
    assert!(
        out.stderr.is_empty(),
        "{command}: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    env.log()
}

/// a path as it sits inside a JSON string, backslashes escaped.
fn json_path(p: &std::path::Path) -> String {
    let quoted = serde_json::to_string(&p.to_string_lossy()).unwrap();
    quoted[1..quoted.len() - 1].to_string()
}

#[test]
fn every_tool_in_every_matcher_is_recorded() {
    let sep = std::path::MAIN_SEPARATOR;
    let file = format!("@DIR@{sep}t.txt");
    let patch = "*** Begin Patch\n*** Add File: p.txt\n+x\n*** End Patch\n";
    // one input that every supported tool can read its target from
    let tool_input = json!({
        "file_path": file,
        "notebook_path": file,
        "content": "x\n",
        "command": patch,
        "url": "https://example.com/",
        "prompt": "summarise https://example.com/",
        "query": "footprints",
    });
    let mut checked = 0;
    for (snippet_name, snippet) in [
        ("claude-code", footprints::CLAUDE_CODE_SETTINGS),
        ("cursor", footprints::CURSOR_HOOKS),
        ("codex", footprints::CODEX_HOOKS),
        ("gemini", footprints::GEMINI_SETTINGS),
    ] {
        let v: Value = serde_json::from_str(snippet).unwrap();
        for (event, entries) in v["hooks"].as_object().unwrap() {
            for entry in entries.as_array().unwrap() {
                for command in entry_commands(entry) {
                    let pre = command.split_whitespace().nth(2) == Some("pre");
                    let want = if pre { "pending" } else { "recorded" };
                    // the post hook finds the files the tool wrote
                    let setup = |env: &Env| {
                        if !pre {
                            fs::write(env.path("t.txt"), "b\n").unwrap();
                            fs::write(env.path("p.txt"), "x\n").unwrap();
                        }
                    };
                    let Some(matcher) = entry["matcher"].as_str() else {
                        // Cursor's shell and file edit hooks name no tool, only the event
                        let body = json!({
                            "conversation_id": "s",
                            "hook_event_name": event,
                            "workspace_roots": ["@DIR@"],
                            "command": "echo hi",
                            "file_path": file,
                            "edits": [{ "old_string": "a", "new_string": "b" }],
                        });
                        let rows = run_example(&command, &body, setup);
                        assert!(
                            rows.iter().any(|a| a["status"] == want),
                            "{snippet_name} {event}: {rows:?}"
                        );
                        checked += 1;
                        continue;
                    };
                    for name in matcher_names(matcher) {
                        let body = json!({
                            "session_id": "s",
                            "cwd": "@DIR@",
                            "hook_event_name": event,
                            "tool_name": name,
                            "tool_input": tool_input,
                            "tool_use_id": "tu_all",
                        });
                        let rows = run_example(&command, &body, setup);
                        assert!(
                            rows.iter()
                                .any(|a| a["tool"] == name && a["status"] == want),
                            "{snippet_name} {event} {name} left no {want} row: {rows:?}"
                        );
                        checked += 1;
                    }
                }
            }
        }
    }
    // at least 8 Claude Code tools on 3 events, 2 Cursor tools on 3 plus 3 bare events, 2
    // Codex tools on 2 and 5 Gemini CLI tools on 2, so an empty parse cannot pass
    assert!(checked >= 24 + 6 + 3 + 4 + 10, "{checked}");
}
