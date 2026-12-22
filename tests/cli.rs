//! the command line surface as a person or a script meets it: every field `show` prints, the
//! `log` and `export` flags, the JSON forms of `undo`, the exit statuses, colour, the docs
//! against real `--help` and the default data folder.

mod common;

use common::{Env, id};
use serde_json::Value;
use std::fs;
use std::path::Path;
use std::process::Output;

fn stdout(out: &Output) -> String {
    String::from_utf8(out.stdout.clone()).unwrap()
}

fn stderr(out: &Output) -> String {
    String::from_utf8(out.stderr.clone()).unwrap()
}

fn json(s: &str) -> Value {
    serde_json::from_str(s).unwrap_or_else(|e| panic!("{e}: {s}"))
}

/// the value printed after `label:` in the output of `show`, with continuation lines kept.
fn field(show: &str, label: &str) -> String {
    let prefix = format!("{label}:");
    let mut lines = show.lines();
    let first = lines
        .by_ref()
        .find(|l| l.starts_with(&prefix))
        .unwrap_or_else(|| panic!("no {label} line in\n{show}"));
    let width = first.len() - first[prefix.len()..].trim_start().len();
    let mut value = first[width..].to_string();
    for l in lines {
        if l.len() > width && l[..width].trim().is_empty() {
            value.push('\n');
            value.push_str(&l[width..]);
        } else {
            break;
        }
    }
    value
}

/// the labels `show` printed, in order.
fn labels(show: &str) -> Vec<&str> {
    show.lines()
        .filter(|l| !l.starts_with(' '))
        .map(|l| l.split(':').next().unwrap())
        .collect()
}

/// a Claude Code hook payload for one tool call.
fn payload(env: &Env, event: &str, tool: &str, input: Value, tu: &str) -> String {
    serde_json::json!({
        "session_id": "web",
        "cwd": env.dir(),
        "hook_event_name": event,
        "tool_name": tool,
        "tool_input": input,
        "tool_use_id": tu,
    })
    .to_string()
}

/// records a WebFetch call through the pre and post hooks.
fn record_fetch(env: &Env, url: &str) {
    let input = serde_json::json!({ "url": url, "prompt": "summarise" });
    for (phase, event) in [("pre", "PreToolUse"), ("post", "PostToolUse")] {
        let out = env.with_stdin(
            &["hook", phase],
            &payload(env, event, "WebFetch", input.clone(), "tu_net"),
        );
        assert!(out.status.success() && out.stderr.is_empty(), "{out:?}");
    }
}

/// a run in session `s1` that edits edit.txt from v1 to v2 and creates made.txt.
fn edit_and_create(env: &Env) -> (Value, Value, Value) {
    fs::write(env.path("edit.txt"), "v1\n").unwrap();
    env.ok(&[
        "run",
        "--agent",
        "demo",
        "--session",
        "s1",
        "--intent",
        "tidy up",
        "--",
        "sh",
        "-c",
        "printf 'new\\n' > made.txt && printf 'v2\\n' > edit.txt",
    ]);
    let cmd = env
        .log()
        .into_iter()
        .find(|a| a["kind"] == "command")
        .unwrap();
    (
        cmd,
        env.find("file_write", &env.path("edit.txt")),
        env.find("file_create", &env.path("made.txt")),
    )
}

fn row(env: &Env, n: &str) -> Value {
    env.log()
        .into_iter()
        .find(|a| id(a) == n)
        .unwrap_or_else(|| panic!("no row {n}"))
}

#[test]
fn show_prints_every_field_and_lists_file_changes() {
    let env = Env::new();
    let (cmd, edit, made) = edit_and_create(&env);
    record_fetch(&env, "https://example.com/page");
    let net = env
        .log()
        .into_iter()
        .find(|a| a["kind"] == "network")
        .unwrap();

    let s = env.ok(&["show", &id(&cmd)]);
    assert_eq!(
        labels(&s),
        [
            "id",
            "time",
            "finished",
            "agent",
            "session",
            "kind",
            "state",
            "command",
            "intent",
            "tool",
            "directory",
            "note",
            "file changes"
        ],
        "{s}"
    );
    assert_eq!(field(&s, "id"), id(&cmd));
    assert_eq!(field(&s, "agent"), "demo");
    assert_eq!(field(&s, "session"), "s1");
    assert_eq!(field(&s, "kind"), "command");
    assert_eq!(field(&s, "state"), "not reversible");
    assert_eq!(field(&s, "intent"), "tidy up");
    assert_eq!(field(&s, "tool"), "run");
    assert_eq!(field(&s, "directory"), env.dir().to_string_lossy());
    assert!(field(&s, "command").starts_with("sh -c "), "{s}");
    // the children are listed by id under one label, each named relative to the folder
    let mut changes = [
        format!("#{} file_write edit.txt", id(&edit)),
        format!("#{} file_create made.txt", id(&made)),
    ];
    changes.sort_by_key(|c| c[1..].split(' ').next().unwrap().parse::<i64>().unwrap());
    assert_eq!(field(&s, "file changes"), changes.join("\n"), "{s}");

    let s = env.ok(&["show", &id(&edit)]);
    assert_eq!(
        labels(&s),
        [
            "id",
            "time",
            "finished",
            "agent",
            "session",
            "kind",
            "state",
            "path",
            "intent",
            "tool",
            "pre-image",
            "post-image",
            "directory",
            "part of"
        ],
        "{s}"
    );
    assert_eq!(field(&s, "kind"), "file_write");
    assert_eq!(field(&s, "state"), "reversible");
    assert_eq!(field(&s, "path"), env.path("edit.txt").to_string_lossy());
    assert_eq!(
        field(&s, "pre-image"),
        format!("blake3 {} (3 bytes)", edit["pre_hash"].as_str().unwrap())
    );
    assert_eq!(
        field(&s, "post-image"),
        format!("blake3 {} (3 bytes)", edit["post_hash"].as_str().unwrap())
    );
    assert_eq!(field(&s, "part of"), format!("#{}", id(&cmd)));

    let s = env.ok(&["show", &id(&made)]);
    assert_eq!(field(&s, "pre-image"), "none (file did not exist)");
    assert_eq!(
        field(&s, "post-image"),
        format!("blake3 {} (4 bytes)", made["post_hash"].as_str().unwrap())
    );

    let s = env.ok(&["show", &id(&net)]);
    assert_eq!(
        labels(&s),
        [
            "id",
            "time",
            "finished",
            "agent",
            "session",
            "kind",
            "state",
            "request",
            "tool",
            "directory",
            "note"
        ],
        "{s}"
    );
    assert_eq!(field(&s, "kind"), "network");
    assert_eq!(field(&s, "state"), "not reversible");
    assert_eq!(field(&s, "request"), "https://example.com/page");
    assert_eq!(field(&s, "tool"), "WebFetch");
    assert_eq!(field(&s, "agent"), "claude-code");
    assert_eq!(field(&s, "session"), "web");
    assert_eq!(
        field(&s, "note"),
        "network call sent by WebFetch; it cannot be undone"
    );

    // the JSON form is the same row `log --json` gives
    for a in [&cmd, &edit, &made, &net] {
        let one = json(&env.ok(&["show", &id(a), "--json"]));
        assert_eq!(one, row(&env, &id(a)));
    }

    let out = env.run(&["show", "999"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        stderr(&out),
        "footprints: error: no action with id 999; run `footprints log` to list them\n"
    );
}

/// three runs by two agents, each a command row with no file change.
fn three_runs(env: &Env) -> Vec<String> {
    for agent in ["alpha", "beta", "alpha"] {
        env.ok(&["run", "--agent", agent, "--", "sh", "-c", "true"]);
    }
    env.log().iter().map(id).collect()
}

fn ids(env: &Env, args: &[&str]) -> Vec<String> {
    let mut all = vec!["log", "--json"];
    all.extend_from_slice(args);
    json(&env.ok(&all))
        .as_array()
        .unwrap()
        .iter()
        .map(id)
        .collect()
}

#[test]
fn log_flags_filter_and_limit() {
    let env = Env::new();
    assert_eq!(env.ok(&["log"]), "No actions recorded yet.\n");
    assert_eq!(json(&env.ok(&["log", "--json"])), serde_json::json!([]));

    let all = three_runs(&env);
    assert_eq!(all.len(), 3);
    assert_eq!(ids(&env, &["-n", "1"]), [all[2].clone()]);
    assert_eq!(ids(&env, &["--limit", "2"]), all[1..]);
    assert_eq!(
        ids(&env, &["--agent", "alpha"]),
        [all[0].clone(), all[2].clone()]
    );
    assert_eq!(ids(&env, &["--agent", "beta"]), [all[1].clone()]);
    assert_eq!(ids(&env, &["--agent", "nobody"]), Vec::<String>::new());
    assert_eq!(ids(&env, &["--all", "-n", "1"]), all);
    assert_eq!(ids(&env, &["--kind", "command", "-n", "2"]), all[1..]);

    // the table has a header and one line per row
    let t = env.ok(&["log", "-n", "1"]);
    assert_eq!(t.lines().count(), 2, "{t}");
    assert!(
        t.lines().nth(1).unwrap().trim_start().starts_with(&all[2]),
        "{t}"
    );

    let out = env.run(&["log", "--kind", "nope"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        stderr(&out),
        "footprints: error: unknown kind \"nope\": expected file_write, file_delete, \
         file_create, command or network\n"
    );
}

#[test]
fn export_needs_a_format_and_writes_a_file() {
    let env = Env::new();
    let out = env.run(&["export"]);
    assert_eq!(out.status.code(), Some(1));
    assert!(out.stdout.is_empty());
    assert_eq!(
        stderr(&out),
        "footprints: error: choose an export format; --otel is the only one in this version\n"
    );

    env.ok(&[
        "run",
        "--agent",
        "alpha",
        "--session",
        "s1",
        "--",
        "sh",
        "-c",
        "echo a > a.txt",
    ]);
    env.ok(&[
        "run",
        "--agent",
        "beta",
        "--session",
        "s2",
        "--",
        "sh",
        "-c",
        "echo b > b.txt",
    ]);
    let spans = |doc: &Value| {
        doc["resourceSpans"][0]["scopeSpans"][0]["spans"]
            .as_array()
            .unwrap()
            .clone()
    };
    let attr = |span: &Value, key: &str| {
        span["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|a| a["key"] == key)
            .map(|a| a["value"]["stringValue"].clone())
            .unwrap_or_else(|| panic!("no {key} in {span}"))
    };

    let out_file = env.path("out.json");
    let out = env.run(&["export", "--otel", "-o", out_file.to_str().unwrap()]);
    assert_eq!(out.status.code(), Some(0), "{}", stderr(&out));
    assert!(out.stdout.is_empty(), "{}", stdout(&out));
    assert!(out.stderr.is_empty(), "{}", stderr(&out));
    let written = fs::read_to_string(&out_file).unwrap();
    assert!(written.ends_with("}\n"), "{written}");
    // the file holds what standard output would have
    assert_eq!(written, env.ok(&["export", "--otel"]));
    let doc = json(&written);
    assert_eq!(spans(&doc).len(), 4);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&out_file).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600, "{mode:o}");
    }

    let s1 = spans(&json(&env.ok(&["export", "--otel", "--session", "s1"])));
    assert_eq!(s1.len(), 2);
    assert!(s1.iter().all(|s| attr(s, "gen_ai.conversation.id") == "s1"));
    let beta = spans(&json(&env.ok(&["export", "--otel", "--agent", "beta"])));
    assert_eq!(beta.len(), 2);
    assert!(beta.iter().all(|s| attr(s, "gen_ai.agent.name") == "beta"));
    assert!(spans(&json(&env.ok(&["export", "--otel", "--session", "none"]))).is_empty());
}

#[test]
fn undo_json_has_the_undo_action_and_session() {
    let env = Env::new();
    let (_, edit, _) = edit_and_create(&env);
    let u = json(&env.ok(&["undo", &id(&edit), "--json"]));
    assert_eq!(u["id"], edit["id"]);
    assert_eq!(u["path"], edit["target"]);
    assert_eq!(u["effect"], "restored");
    assert_eq!(u["forced"], false);
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), b"v1\n");
    let undo_row = row(&env, &u["undo_action"].to_string());
    assert_eq!(undo_row["undo_of"], edit["id"]);
    assert_eq!(undo_row["session"], u["session"]);
    assert_eq!(undo_row["agent"], "footprints");
    let s = env.ok(&["show", &id(&edit)]);
    assert_eq!(field(&s, "state"), "undone");
    assert_eq!(field(&s, "undone by"), format!("#{}", u["undo_action"]));
    let s = env.ok(&["show", &u["undo_action"].to_string()]);
    assert_eq!(field(&s, "undo of"), format!("#{}", id(&edit)));
    // the undo is itself an action that puts the agent's bytes back
    env.ok(&["undo", &u["undo_action"].to_string()]);
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), b"v2\n");

    let env = Env::new();
    let (cmd, edit, made) = edit_and_create(&env);
    let r = json(&env.ok(&["undo", "--session", "s1", "--json"]));
    let done = r["done"].as_array().unwrap();
    assert_eq!(done.len(), 2, "{r}");
    // newest first
    assert_eq!(done[0]["id"], made["id"]);
    assert_eq!(done[0]["effect"], "deleted");
    assert_eq!(done[1]["id"], edit["id"]);
    assert_eq!(done[1]["effect"], "restored");
    assert!(done.iter().all(|d| d["session"] == r["session"]));
    assert_eq!(
        r["skipped"],
        serde_json::json!([[
            cmd["id"],
            format!(
                "#{0} is a shell command. A command cannot be undone as a whole; undo the file \
                 changes listed under it instead (footprints show {0})",
                id(&cmd)
            )
        ]])
    );
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), b"v1\n");
    assert!(!env.path("made.txt").exists());
    let session = r["session"].as_str().unwrap();
    assert!(session.starts_with("undo-"), "{session}");
    env.ok(&["undo", "--session", session]);
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), b"v2\n");
    assert_eq!(fs::read(env.path("made.txt")).unwrap(), b"new\n");
}

#[test]
fn a_plain_session_undo_lists_skipped_steps_and_how_to_reverse_it() {
    let env = Env::new();
    let (cmd, edit, made) = edit_and_create(&env);
    let next = env
        .log()
        .iter()
        .map(|a| a["id"].as_i64().unwrap())
        .max()
        .unwrap()
        + 1;
    let out = env.ok(&["undo", "--session", "s1"]);
    let lines: Vec<&str> = out.lines().collect();
    assert_eq!(lines.len(), 4, "{out}");
    let last = lines[3];
    let session = last.rsplit(' ').next().unwrap().to_string();
    assert_eq!(
        lines[0],
        format!(
            "undid #{}: deleted {} (recorded as #{} in session {session})",
            id(&made),
            made["target"].as_str().unwrap(),
            next
        )
    );
    assert_eq!(
        lines[1],
        format!(
            "undid #{}: restored {} (recorded as #{} in session {session})",
            id(&edit),
            edit["target"].as_str().unwrap(),
            next + 1
        )
    );
    assert_eq!(
        lines[2],
        format!(
            "skipped: #{0} is a shell command. A command cannot be undone as a whole; undo the \
             file changes listed under it instead (footprints show {0})",
            id(&cmd)
        )
    );
    assert_eq!(
        last,
        format!(
            "2 action(s) undone, 1 skipped. To reverse this undo: footprints undo --session {session}"
        )
    );
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), b"v1\n");
    assert!(!env.path("made.txt").exists());
    // the line it prints is the command that reverses it
    let again = env.ok(&["undo", "--session", &session]);
    assert!(again.ends_with(&format!(
        "2 action(s) undone, 0 skipped. To reverse this undo: footprints undo --session {}\n",
        again.lines().last().unwrap().rsplit(' ').next().unwrap()
    )));
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), b"v2\n");
    assert_eq!(fs::read(env.path("made.txt")).unwrap(), b"new\n");
}

fn assert_exit(out: &Output, code: i32, prefix: &str, what: &str) {
    assert_eq!(
        out.status.code(),
        Some(code),
        "{what}: {}{}",
        stdout(out),
        stderr(out)
    );
    assert!(stderr(out).starts_with(prefix), "{what}: {}", stderr(out));
}

#[test]
fn exit_statuses_match_the_documented_table() {
    let env = Env::new();
    let (_, edit, _) = edit_and_create(&env);

    // 0
    for args in [
        &["log"][..],
        &["show", &id(&edit)],
        &["budget", "500MB"],
        &["budget"],
        &["install", "claude-code", "--print"],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr(&out));
    }

    // 1, an error
    assert_exit(
        &env.run(&["undo", "999"]),
        1,
        "footprints: error: ",
        "undo 999",
    );
    assert_exit(&env.run(&["export"]), 1, "footprints: error: ", "export");
    // a data folder that is a plain file cannot hold a budget
    let file_home = env.path("plain-file");
    fs::write(&file_home, "x").unwrap();
    let out = env
        .cmd()
        .env("FOOTPRINTS_HOME", &file_home)
        .args(["budget", "1GB"])
        .output()
        .unwrap();
    assert_exit(&out, 1, "footprints: error: ", "budget in a file");

    // 2, a usage error from the argument parser
    for args in [
        &["log", "--nope"][..],
        &["undo"],
        &["undo", "1", "--session", "s"],
        &["budget", "lots"],
        &["install"],
        &["install", "nope"],
        &["install", "claude-code", "--print", "--yes"],
        &["no-such-command"],
    ] {
        // clap prints its own error or the help on standard error when a subcommand is
        // missing, never a footprints: line
        let out = env.run(args);
        let err = stderr(&out);
        assert_eq!(out.status.code(), Some(2), "{args:?}: {err}");
        assert!(out.stdout.is_empty(), "{args:?}: {}", stdout(&out));
        assert!(
            err.starts_with("error: ") || err.contains("\nUsage: footprints "),
            "{args:?}: {err}"
        );
        assert!(!err.contains("footprints: "), "{args:?}: {err}");
    }

    // 3, a refusal that changed nothing
    fs::write(env.path("edit.txt"), "mine\n").unwrap();
    let out = env.run(&["undo", &id(&edit)]);
    assert_exit(&out, 3, "footprints: refused: conflict: ", "conflict");
    assert_eq!(fs::read(env.path("edit.txt")).unwrap(), b"mine\n");
    // without --yes and with no answer on standard input, so even a home found some other
    // way would only be shown, never written
    let out = env
        .cmd()
        .env_remove("HOME")
        .env_remove("USERPROFILE")
        .args(["install", "claude-code"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_exit(&out, 3, "footprints: refused: ", "install with no home");
    assert!(
        stderr(&out).contains("the home folder is not known"),
        "{}",
        stderr(&out)
    );
    assert!(
        stderr(&out).contains("nothing was written"),
        "{}",
        stderr(&out)
    );
    assert_eq!(fs::read_dir(env.user.path()).unwrap().count(), 0);
}

/// the tool's own colour codes taken out, which are the only escapes it ever prints.
fn strip_sgr(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(i) = rest.find("\x1b[") {
        out.push_str(&rest[..i]);
        let after = &rest[i + 2..];
        let end = after.find('m').expect("a finished colour code");
        assert!(
            after[..end].bytes().all(|b| b.is_ascii_digit()),
            "{:?}",
            &after[..end]
        );
        rest = &after[end + 1..];
    }
    out.push_str(rest);
    out
}

fn coloured(env: &Env, vars: &[(&str, &str)], args: &[&str]) -> String {
    let mut c = env.cmd();
    c.env_remove("NO_COLOR");
    for (k, v) in vars {
        c.env(k, v);
    }
    let out = c.args(args).output().unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    stdout(&out)
}

#[test]
fn term_dumb_and_empty_variables() {
    let env = Env::new();
    edit_and_create(&env);
    let on = |s: &str| s.contains('\x1b');
    assert!(on(&coloured(
        &env,
        &[("CLICOLOR_FORCE", "1"), ("TERM", "dumb")],
        &["log"]
    )));
    assert!(on(&coloured(
        &env,
        &[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "")],
        &["log"]
    )));
    assert!(!on(&coloured(&env, &[("CLICOLOR_FORCE", "")], &["log"])));
    assert!(!on(&coloured(&env, &[("TERM", "dumb")], &["log"])));
    assert!(!on(&coloured(
        &env,
        &[("CLICOLOR_FORCE", "1"), ("NO_COLOR", "1")],
        &["log"]
    )));
}

#[test]
fn colour_never_carries_the_meaning() {
    let env = Env::new();
    let (cmd, edit, made) = edit_and_create(&env);
    let forced = [("CLICOLOR_FORCE", "1")];
    let mut commands: Vec<Vec<String>> = vec![vec!["log".into(), "--all".into()]];
    for a in [&cmd, &edit, &made] {
        commands.push(vec!["show".into(), id(a)]);
        commands.push(vec!["diff".into(), id(a)]);
    }
    for args in &commands {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let plain = env.ok(&args);
        let colour = coloured(&env, &forced, &args);
        assert!(!plain.contains('\x1b'), "{plain}");
        assert_eq!(strip_sgr(&colour), plain, "{args:?}");
        if args[0] == "log" || (args[0] == "diff" && args[1] != id(&cmd)) {
            assert!(colour.contains('\x1b'), "{args:?} is coloured when forced");
        }
    }
    let diff = env.ok(&["diff", &id(&edit)]);
    assert!(diff.contains("\n-v1\n+v2\n"), "{diff}");
    let created = env.ok(&["diff", &id(&made)]);
    assert!(created.starts_with("--- /dev/null\n"), "{created}");
    assert!(created.contains("\n+new\n"), "{created}");
    let log = env.ok(&["log", "--all"]);
    assert!(log.contains(" not reversible "), "{log}");
    assert!(log.contains(" reversible "), "{log}");
    let coloured_log = coloured(&env, &forced, &["log", "--all"]);
    assert!(
        coloured_log.contains("\x1b[33mnot reversible"),
        "{coloured_log:?}"
    );
}

#[test]
fn hook_help_prints_help_not_a_hook_error() {
    let env = Env::new();
    for args in [
        &["hook", "--help"][..],
        &["hook", "pre", "--help"],
        &["hook", "-h"],
    ] {
        let out = env.run(args);
        assert_eq!(out.status.code(), Some(0), "{args:?}");
        assert!(out.stderr.is_empty(), "{args:?}: {}", stderr(&out));
        assert!(
            stdout(&out).contains("Usage: footprints hook"),
            "{}",
            stdout(&out)
        );
    }
    // a real argument error from an agent's settings still never blocks the tool call
    let out = env.with_stdin(&["hook", "pre", "--from", "nope"], "{}");
    assert_eq!(out.status.code(), Some(0));
    assert!(
        stderr(&out).starts_with("footprints: hook error: "),
        "{}",
        stderr(&out)
    );
}

fn commands_md() -> String {
    fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("docs/commands.md")).unwrap()
}

/// each `$ footprints ... --help` block in docs/commands.md, as (arguments, block text).
fn help_blocks(doc: &str) -> Vec<(Vec<String>, String)> {
    let mut blocks = Vec::new();
    let mut lines = doc.lines();
    while let Some(l) = lines.next() {
        let Some(cmd) = l.strip_prefix("$ footprints") else {
            continue;
        };
        let args: Vec<String> = cmd.split_whitespace().map(String::from).collect();
        if args.last().map(String::as_str) != Some("--help") {
            continue;
        }
        let body: Vec<&str> = lines.by_ref().take_while(|l| *l != "```").collect();
        blocks.push((args, body.join("\n")));
    }
    blocks
}

fn help(env: &Env, args: &[&str]) -> String {
    let out = env.run(args);
    assert_eq!(out.status.code(), Some(0), "{args:?}: {}", stderr(&out));
    assert!(out.stderr.is_empty(), "{args:?}: {}", stderr(&out));
    stdout(&out)
}

/// every `--name` a help text mentions in its options list.
fn long_flags(help: &str) -> Vec<String> {
    let mut flags: Vec<String> = help
        .lines()
        .filter(|l| l.trim_start().starts_with('-'))
        .flat_map(|l| l.split_whitespace())
        .map(|w| w.trim_end_matches(','))
        .filter(|w| w.starts_with("--") && w.len() > 2)
        .map(String::from)
        .collect();
    flags.sort();
    flags.dedup();
    flags
}

/// true when `flag` appears as a whole flag, so `--max` is not found inside `--max-size`.
fn mentions_flag(doc: &str, flag: &str) -> bool {
    doc.match_indices(flag).any(|(i, _)| {
        let next = doc[i + flag.len()..].chars().next();
        !next.is_some_and(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
    })
}

#[test]
fn every_help_block_in_commands_md_matches_the_binary() {
    let env = Env::new();
    let doc = commands_md();
    let blocks = help_blocks(&doc);
    assert!(blocks.len() >= 10, "{blocks:?}");
    let mut stale = Vec::new();
    for (args, body) in &blocks {
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        let real = help(&env, &args);
        if real.trim_end() != body.trim_end() {
            stale.push(format!(
                "$ footprints {}\n--- docs/commands.md\n{body}\n--- the binary\n{real}",
                args.join(" ")
            ));
        }
    }
    assert!(
        stale.is_empty(),
        "stale help blocks:\n\n{}",
        stale.join("\n\n")
    );
}

#[test]
fn every_command_has_its_usage_and_flags_in_commands_md() {
    let env = Env::new();
    let doc = commands_md();
    let top = help(&env, &["--help"]);
    let mut commands: Vec<Vec<String>> = top
        .lines()
        .skip_while(|l| *l != "Commands:")
        .skip(1)
        .take_while(|l| l.starts_with("  "))
        .map(|l| l.split_whitespace().next().unwrap())
        .filter(|c| *c != "help")
        .map(|c| vec![c.to_string()])
        .collect();
    for c in [
        "log", "show", "diff", "undo", "budget", "install", "hook", "prune",
    ] {
        assert!(
            commands.iter().any(|v| v[0] == c),
            "{c} is listed in\n{top}"
        );
    }
    for agent in ["claude-code", "cursor", "codex", "gemini"] {
        commands.push(vec!["install".into(), agent.into()]);
    }
    let mut missing = Vec::new();
    for c in &commands {
        let mut args: Vec<&str> = c.iter().map(String::as_str).collect();
        args.push("--help");
        let h = help(&env, &args);
        let usage = h
            .lines()
            .find(|l| l.starts_with("Usage: "))
            .unwrap_or_else(|| panic!("no Usage line for {args:?}"));
        if !doc.contains(usage) {
            missing.push(format!("{}: the line `{usage}`", c.join(" ")));
        }
        for f in long_flags(&h) {
            if !mentions_flag(&doc, &f) {
                missing.push(format!("{}: the flag {f}", c.join(" ")));
            }
        }
    }
    assert!(
        missing.is_empty(),
        "docs/commands.md is missing:\n{}",
        missing.join("\n")
    );
}

#[test]
fn version_prints_the_cargo_version() {
    let env = Env::new();
    for flag in ["--version", "-V"] {
        assert_eq!(
            help(&env, &[flag]),
            format!("footprints {}\n", env!("CARGO_PKG_VERSION"))
        );
    }
}

/// the default data folder a child should pick with FOOTPRINTS_HOME unset, under the
/// per-user folders the helper points it at.
fn default_data(env: &Env) -> std::path::PathBuf {
    if cfg!(windows) {
        env.user
            .path()
            .join("AppData")
            .join("Local")
            .join("footprints")
    } else {
        env.user
            .path()
            .join(".local")
            .join("share")
            .join("footprints")
    }
}

/// `Env::cmd` with every per-user folder set again here, so this file's tests that leave
/// FOOTPRINTS_HOME unset stay inside the temporary folder even if the helper ever stops
/// setting them.
fn sandboxed(env: &Env) -> std::process::Command {
    let u = env.user.path();
    let mut c = env.cmd();
    c.env("HOME", u)
        .env("USERPROFILE", u)
        .env("LOCALAPPDATA", u.join("AppData").join("Local"))
        .env("APPDATA", u.join("AppData").join("Roaming"))
        .env("XDG_DATA_HOME", u.join(".local").join("share"))
        .env("FOOTPRINTS_TRASH_DIR", u.join("trash"));
    c
}

#[test]
fn the_helper_points_every_child_at_its_own_home() {
    let env = Env::new();
    // shown and then declined, since standard input gives no answer: nothing is written
    let out = env
        .cmd()
        .args(["install", "claude-code"])
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    let all = format!("{}{}", stdout(&out), stderr(&out));
    let want = env.user.path().join(".claude").join("settings.json");
    assert!(
        all.contains(&format!("footprints: using {}", want.display())),
        "{all}"
    );
    assert_eq!(fs::read_dir(env.user.path()).unwrap().count(), 0);
}

#[test]
fn default_home_per_platform() {
    let env = Env::new();
    let data = default_data(&env);
    let out = sandboxed(&env)
        .env_remove("FOOTPRINTS_HOME")
        .args(["run", "--session", "fallback", "--", "sh", "-c", "true"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(data.join("ledger.db").is_file(), "{}", data.display());
    // nothing went to the folder the helper normally names
    assert!(!env.home.path().join("ledger.db").exists());
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&data), 0o700);
        assert_eq!(mode(&data.join("ledger.db")), 0o600);
    }

    // an empty FOOTPRINTS_HOME falls back to the same folder
    let out = sandboxed(&env)
        .env("FOOTPRINTS_HOME", "")
        .args(["log", "--json"])
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    let rows = json(&stdout(&out));
    assert_eq!(rows.as_array().unwrap().len(), 1, "{rows}");
    assert_eq!(rows[0]["session"], "fallback");

    // with neither set there is nowhere to keep the ledger. `budget` only reads, so even a
    // folder found some other way would not be written
    let var = if cfg!(windows) {
        "LOCALAPPDATA"
    } else {
        "HOME"
    };
    for home in [None, Some("")] {
        let mut c = sandboxed(&env);
        c.env_remove(var);
        match home {
            None => c.env_remove("FOOTPRINTS_HOME"),
            Some(v) => c.env("FOOTPRINTS_HOME", v),
        };
        let out = c.args(["budget", "--json"]).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{home:?}: {}", stdout(&out));
        assert_eq!(
            stderr(&out),
            format!("footprints: error: {var} is not set and FOOTPRINTS_HOME is empty\n")
        );
    }
}

#[test]
fn paths_under_the_home_folder_are_shown_with_a_tilde() {
    let env = Env::new();
    let proj = env.user.path().join("proj");
    fs::create_dir(&proj).unwrap();
    let proj = footprints::platform::canonical(&proj).unwrap();
    env.ok(&[
        "run",
        "--dir",
        proj.to_str().unwrap(),
        "--",
        "sh",
        "-c",
        "echo hi > f.txt",
    ]);
    // the helper's home stands in for the user's, so its path is the one that is shortened
    let home = footprints::platform::canonical(env.user.path()).unwrap();
    let out = env
        .cmd()
        .env("HOME", &home)
        .env("USERPROFILE", &home)
        .args(["log"])
        .output()
        .unwrap();
    let log = stdout(&out);
    let sep = std::path::MAIN_SEPARATOR;
    assert!(
        log.contains(&format!(" ~{sep}proj{sep}f.txt (via #1)\n")),
        "{log}"
    );
    let show = String::from_utf8(
        env.cmd()
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .args(["show", "1"])
            .output()
            .unwrap()
            .stdout,
    )
    .unwrap();
    assert_eq!(
        field(&show, "file changes"),
        format!("#2 file_create ~{sep}proj{sep}f.txt")
    );
}
