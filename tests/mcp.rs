mod common;

use common::Env;
use serde_json::{Value, json};
use std::fs;

fn session(env: &Env, messages: &[Value]) -> Vec<Value> {
    let input: String = messages.iter().map(|m| format!("{m}\n")).collect();
    let out = env.with_stdin(&["mcp"], &input);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect()
}

fn init() -> Value {
    json!({
        "jsonrpc": "2.0", "id": 1, "method": "initialize",
        "params": {
            "protocolVersion": "2025-06-18",
            "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" }
        }
    })
}

#[test]
fn initialize_and_tools_list() {
    let env = Env::new();
    let replies = session(
        &env,
        &[
            init(),
            json!({ "jsonrpc": "2.0", "method": "notifications/initialized" }),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
        ],
    );
    assert_eq!(replies.len(), 2, "notifications get no reply");

    let init = &replies[0];
    assert_eq!(init["id"], 1);
    assert_eq!(init["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(init["result"]["serverInfo"]["name"], "footprints");
    assert!(init["result"]["capabilities"]["tools"].is_object());

    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        ["footprints_log", "footprints_diff", "footprints_undo"]
    );
    for t in tools {
        assert_eq!(t["inputSchema"]["type"], "object");
    }
}

#[test]
fn tools_call_log_diff_and_undo() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "before\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo after > a.txt"]);
    let replies = session(
        &env,
        &[
            init(),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "footprints_log", "arguments": {} } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": { "name": "footprints_diff", "arguments": { "id": 2 } } }),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                    "params": { "name": "footprints_undo", "arguments": { "id": 1 } } }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                    "params": { "name": "footprints_undo", "arguments": { "id": 2 } } }),
            json!({ "jsonrpc": "2.0", "id": 6, "method": "no/such/method" }),
        ],
    );
    let text = |r: &Value| {
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let log: Value = serde_json::from_str(&text(&replies[1])).unwrap();
    assert_eq!(log.as_array().unwrap().len(), 2);
    assert!(text(&replies[2]).contains("+after"));
    assert_eq!(
        replies[3]["result"]["isError"], true,
        "a command cannot be undone"
    );
    assert_eq!(replies[4]["result"]["isError"], false);
    assert_eq!(fs::read_to_string(env.path("a.txt")).unwrap(), "before\n");
    assert_eq!(replies[5]["error"]["code"], -32601);
}

#[test]
fn malformed_json_gets_a_parse_error() {
    let env = Env::new();
    let out = env.with_stdin(&["mcp"], "{not json\n");
    let reply: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(reply["error"]["code"], -32700);
}

#[test]
fn undo_over_mcp_cannot_be_forced() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "before\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo after > a.txt"]);
    fs::write(env.path("a.txt"), "newer work\n").unwrap();
    let replies = session(
        &env,
        &[
            init(),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": { "name": "footprints_undo", "arguments": { "id": 2, "force": true } } }),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                    "params": { "name": "footprints_undo", "arguments": { "id": 2 } } }),
            json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                    "params": { "name": "no_such_tool", "arguments": {} } }),
            json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call",
                    "params": { "name": "footprints_diff", "arguments": { "id": 999 } } }),
        ],
    );
    let undo_tool = replies[1]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .find(|t| t["name"] == "footprints_undo")
        .unwrap()
        .clone();
    assert!(
        undo_tool["inputSchema"]["properties"]
            .get("force")
            .is_none()
    );
    assert_eq!(replies[2]["error"]["code"], -32602);
    assert_eq!(replies[3]["result"]["isError"], true);
    let msg = replies[3]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(msg.contains("conflict"), "{msg}");
    assert!(
        !msg.contains("--force"),
        "an agent is never pointed at force: {msg}"
    );
    assert_eq!(replies[4]["error"]["code"], -32602);
    assert_eq!(replies[5]["result"]["isError"], true);
    assert_eq!(
        fs::read_to_string(env.path("a.txt")).unwrap(),
        "newer work\n"
    );
}

/// a Write whose pre hook ran but whose post hook has not: the row is pending and holds the
/// pre-image of a call still in progress.
fn pending_write(env: &Env) -> i64 {
    fs::write(env.path("p.txt"), "private before\n").unwrap();
    let body = json!({
        "session_id": "s",
        "cwd": env.dir(),
        "hook_event_name": "PreToolUse",
        "tool_name": "Write",
        "tool_input": { "file_path": env.path("p.txt"), "content": "x" },
        "tool_use_id": "tu_p",
    });
    let out = env.with_stdin(&["hook", "pre"], &body.to_string());
    assert!(out.status.success());
    let a = env.find("file_write", &env.path("p.txt"));
    assert_eq!(a["status"], "pending");
    assert!(a["pre_hash"].is_string(), "the CLI still shows it: {a}");
    a["id"].as_i64().unwrap()
}

#[test]
fn a_pending_row_is_not_diffed_and_its_pre_image_is_hidden() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "before\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo after > a.txt"]);
    let done = env.find("file_write", &env.path("a.txt"));
    let pending = pending_write(&env);
    let replies = session(
        &env,
        &[
            init(),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "footprints_diff", "arguments": { "id": pending } } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": { "name": "footprints_diff", "arguments": { "id": done["id"] } } }),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                    "params": { "name": "footprints_log", "arguments": {} } }),
        ],
    );
    let text = |r: &Value| {
        r["result"]["content"][0]["text"]
            .as_str()
            .unwrap()
            .to_string()
    };

    assert_eq!(replies[1]["result"]["isError"], true);
    let refused = text(&replies[1]);
    assert!(refused.contains(&format!("#{pending}")), "{refused}");
    assert!(refused.contains("pending"), "{refused}");
    assert!(!refused.contains("private"), "{refused}");
    assert!(!refused.contains("blake3"), "{refused}");

    assert_eq!(replies[2]["result"]["isError"], false);
    assert!(
        text(&replies[2]).contains("+after"),
        "a finished row still diffs"
    );

    let log: Value = serde_json::from_str(&text(&replies[3])).unwrap();
    let rows = log.as_array().unwrap();
    let p = rows.iter().find(|a| a["id"] == pending).unwrap();
    assert!(p["pre_hash"].is_null() && p["pre_size"].is_null(), "{p}");
    let d = rows.iter().find(|a| a["id"] == done["id"]).unwrap();
    assert!(
        d["pre_hash"].is_string() && d["pre_size"].is_number(),
        "{d}"
    );
}

#[test]
fn diff_over_mcp_returns_the_stored_text_and_undo_replies_are_escaped() {
    let env = Env::new();
    // a file name may hold an escape only on Unix
    let name = if cfg!(unix) {
        "a\u{1b}[2J\nforged.txt"
    } else {
        "a.txt"
    };
    fs::write(env.path(name), "before\n").unwrap();
    let script = format!("printf 'x\\033[31my\\r\\n' > '{name}'");
    env.ok(&["run", "--", "sh", "-c", &script]);
    let w = env.find("file_write", &env.path(name));
    let replies = session(
        &env,
        &[
            init(),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "footprints_diff", "arguments": { "id": w["id"] } } }),
            json!({ "jsonrpc": "2.0", "id": 3, "method": "tools/call",
                    "params": { "name": "footprints_undo", "arguments": { "id": w["id"] } } }),
        ],
    );
    let d = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert!(d.contains("+x\u{1b}[31my\r\n"), "{d:?}");
    let u = replies[2]["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(replies[2]["result"]["isError"], false, "{u}");
    assert!(!u.contains('\u{1b}') && !u.contains('\n'), "{u:?}");
    if cfg!(unix) {
        assert!(u.contains("a\\x1b[2J\\nforged.txt"), "{u}");
    }
    assert_eq!(fs::read_to_string(env.path(name)).unwrap(), "before\n");
}

#[test]
fn a_session_undo_over_mcp_escapes_each_line() {
    let env = Env::new();
    // a file name may hold an escape and a newline only on Unix
    let name = if cfg!(unix) {
        "b\u{1b}[2J\nforged.txt"
    } else {
        "b.txt"
    };
    fs::write(env.path(name), "before\n").unwrap();
    let script = format!("printf 'after\\n' > '{name}'");
    env.ok(&["run", "--session", "mcp-s", "--", "sh", "-c", &script]);
    // a failed Write with no pre hook is recorded as not reversible with the agent's error
    // text in its note, so the session undo skips it and quotes that note
    fs::write(env.path("c.txt"), "x").unwrap();
    let failed = json!({
        "session_id": "mcp-s",
        "cwd": env.dir(),
        "hook_event_name": "PostToolUseFailure",
        "tool_name": "Write",
        "tool_input": { "file_path": env.path("c.txt"), "content": "x" },
        "tool_use_id": "tu_m",
        "error": "boom\u{1b}[31m\u{7}",
    });
    assert!(
        env.with_stdin(&["hook", "post"], &failed.to_string())
            .status
            .success()
    );
    let replies = session(
        &env,
        &[
            init(),
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                    "params": { "name": "footprints_undo", "arguments": { "session": "mcp-s" } } }),
        ],
    );
    let u = replies[1]["result"]["content"][0]["text"].as_str().unwrap();
    assert_eq!(replies[1]["result"]["isError"], false, "{u}");
    assert!(!u.contains('\u{1b}') && !u.contains('\u{7}'), "{u:?}");
    // one line for the undone file and one each for the skipped command and failed Write
    assert_eq!(u.lines().count(), 3, "{u:?}");
    assert!(u.contains("boom\\x1b[31m\\x07"), "{u}");
    if cfg!(unix) {
        assert!(u.contains("b\\x1b[2J\\nforged.txt"), "{u}");
    }
    assert_eq!(fs::read_to_string(env.path(name)).unwrap(), "before\n");
}

fn call(id: i64, name: &str, arguments: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "method": "tools/call",
            "params": { "name": name, "arguments": arguments } })
}

fn reply_text(r: &Value) -> String {
    r["result"]["content"][0]["text"]
        .as_str()
        .unwrap_or_else(|| panic!("no text in {r}"))
        .to_string()
}

/// every file under the data folder with its bytes, leaving out the lock files any open makes
/// and SQLite's own WAL files, which a read may rewrite.
fn data_files(home: &std::path::Path) -> std::collections::BTreeMap<String, Vec<u8>> {
    fn walk(
        root: &std::path::Path,
        dir: &std::path::Path,
        out: &mut std::collections::BTreeMap<String, Vec<u8>>,
    ) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().to_string_lossy().into_owned();
            if e.file_type().unwrap().is_dir() {
                if name != "locks" {
                    walk(root, &e.path(), out);
                }
            } else if !name.ends_with("-wal") && !name.ends_with("-shm") {
                let rel = e.path().strip_prefix(root).unwrap().display().to_string();
                out.insert(rel, fs::read(e.path()).unwrap());
            }
        }
    }
    let mut out = std::collections::BTreeMap::new();
    walk(home, home, &mut out);
    out
}

#[test]
fn ping_and_bad_requests() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "before\n").unwrap();
    env.ok(&["run", "--", "sh", "-c", "echo after > a.txt"]);
    let w = env.find("file_write", &env.path("a.txt"));
    let input = [
        init().to_string(),
        String::new(),
        "   ".to_string(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "ping" }).to_string(),
        json!({ "jsonrpc": "2.0", "id": 3 }).to_string(),
        // a call sent as a notification has no id, so it gets no reply and does nothing
        json!({ "jsonrpc": "2.0", "method": "tools/call",
                "params": { "name": "footprints_undo", "arguments": { "id": w["id"] } } })
        .to_string(),
        json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                "params": { "name": "footprints_log", "arguments": [1, 2] } })
        .to_string(),
        json!({ "jsonrpc": "2.0", "id": 5, "method": "tools/call",
                "params": { "name": "footprints_log", "arguments": "all" } })
        .to_string(),
        json!({ "jsonrpc": "2.0", "id": 6, "method": "tools/call", "params": {} }).to_string(),
    ]
    .iter()
    .map(|l| format!("{l}\n"))
    .collect::<String>();
    let out = env.with_stdin(&["mcp"], &input);
    assert!(out.status.success());
    let replies: Vec<Value> = String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    let ids: Vec<&Value> = replies.iter().map(|r| &r["id"]).collect();
    assert_eq!(
        ids,
        [
            &json!(1),
            &json!(2),
            &json!(3),
            &json!(4),
            &json!(5),
            &json!(6)
        ],
        "blank lines and the notification get no reply: {replies:?}"
    );
    assert_eq!(replies[1]["result"], json!({}));
    assert_eq!(replies[2]["error"]["code"], -32600);
    assert!(
        replies[2]["error"]["message"]
            .as_str()
            .unwrap()
            .contains("missing method")
    );
    for r in &replies[3..5] {
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert_eq!(r["error"]["message"], "arguments must be an object");
    }
    assert_eq!(replies[5]["error"]["code"], -32602);
    assert_eq!(
        fs::read_to_string(env.path("a.txt")).unwrap(),
        "after\n",
        "the notification undid nothing"
    );
    assert_eq!(
        env.find("file_write", &env.path("a.txt"))["status"],
        w["status"]
    );
}

#[test]
fn initialize_falls_back_to_the_newest_version() {
    let env = Env::new();
    let ask = |id: i64, params: Value| json!({ "jsonrpc": "2.0", "id": id, "method": "initialize", "params": params });
    let replies = session(
        &env,
        &[
            ask(1, json!({ "protocolVersion": "1999-01-01" })),
            ask(2, json!({})),
            ask(3, json!({ "protocolVersion": 20250618 })),
            ask(4, json!({ "protocolVersion": "2024-11-05" })),
        ],
    );
    let versions: Vec<&str> = replies
        .iter()
        .map(|r| r["result"]["protocolVersion"].as_str().unwrap())
        .collect();
    assert_eq!(
        versions,
        ["2025-11-25", "2025-11-25", "2025-11-25", "2024-11-05"]
    );
}

#[test]
fn log_tool_honours_limit_session_and_agent() {
    let env = Env::new();
    for (agent, session, file) in [
        ("alpha", "s1", "one.txt"),
        ("beta", "s1", "two.txt"),
        ("alpha", "s2", "three.txt"),
        ("alpha", "s2", "four.txt"),
    ] {
        let script = format!("echo x > {file}");
        env.ok(&[
            "run",
            "--agent",
            agent,
            "--session",
            session,
            "--",
            "sh",
            "-c",
            &script,
        ]);
    }
    let all = env.log();
    let replies = session(
        &env,
        &[
            init(),
            call(2, "footprints_log", json!({ "limit": 3 })),
            call(3, "footprints_log", json!({ "session": "s2" })),
            call(4, "footprints_log", json!({ "agent": "beta" })),
            call(
                5,
                "footprints_log",
                json!({ "agent": "alpha", "session": "s1" }),
            ),
            call(6, "footprints_log", json!({ "session": "none" })),
            call(7, "footprints_log", json!({})),
        ],
    );
    let listed = |r: &Value| -> Vec<Value> {
        assert_eq!(r["result"]["isError"], false, "{r}");
        serde_json::from_str::<Value>(&reply_text(r))
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    };
    let ids = |v: &[Value]| -> Vec<i64> { v.iter().map(|a| a["id"].as_i64().unwrap()).collect() };
    let want = |f: &dyn Fn(&Value) -> bool| -> Vec<i64> {
        ids(&all.iter().filter(|a| f(a)).cloned().collect::<Vec<_>>())
    };
    // the newest three, still oldest first
    assert_eq!(ids(&listed(&replies[1])), ids(&all[all.len() - 3..]));
    let s2 = listed(&replies[2]);
    assert_eq!(ids(&s2), want(&|a| a["session"] == "s2"));
    assert!(!s2.is_empty());
    assert_eq!(ids(&listed(&replies[3])), want(&|a| a["agent"] == "beta"));
    assert_eq!(
        ids(&listed(&replies[4])),
        want(&|a| a["agent"] == "alpha" && a["session"] == "s1")
    );
    assert!(listed(&replies[5]).is_empty());
    assert_eq!(ids(&listed(&replies[6])), ids(&all));
}

#[test]
fn undo_by_session_over_mcp_restores_bytes_and_a_conflict_changes_nothing() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "a before\n").unwrap();
    fs::write(env.path("b.txt"), "b before\n").unwrap();
    env.ok(&[
        "run",
        "--session",
        "clean",
        "--",
        "sh",
        "-c",
        "echo a after > a.txt",
    ]);
    env.ok(&[
        "run",
        "--session",
        "clash",
        "--",
        "sh",
        "-c",
        "echo b after > b.txt",
    ]);
    // newer work on b.txt, so its session cannot be undone
    fs::write(env.path("b.txt"), "b newer\n").unwrap();
    let before = env.log();
    let replies = session(
        &env,
        &[
            init(),
            call(2, "footprints_undo", json!({ "session": "clash" })),
            call(3, "footprints_undo", json!({ "session": "clean" })),
        ],
    );
    assert_eq!(replies[1]["result"]["isError"], true, "{}", replies[1]);
    let refused = reply_text(&replies[1]);
    assert!(refused.contains("conflict"), "{refused}");
    assert!(!refused.contains("--force"), "{refused}");
    assert!(!refused.to_lowercase().contains("force"), "{refused}");
    assert_eq!(fs::read(env.path("b.txt")).unwrap(), b"b newer\n");

    assert_eq!(replies[2]["result"]["isError"], false, "{}", replies[2]);
    assert_eq!(fs::read(env.path("a.txt")).unwrap(), b"a before\n");
    let after = env.log();
    // the refused session gained no undo row and kept its status
    let clash = |v: &[Value]| -> Vec<Value> {
        v.iter()
            .filter(|a| a["session"] == "clash")
            .cloned()
            .collect()
    };
    assert_eq!(clash(&after), clash(&before));
    let clash_ids: Vec<&Value> = before
        .iter()
        .filter(|a| a["session"] == "clash")
        .map(|a| &a["id"])
        .collect();
    assert!(
        after.iter().all(|a| !clash_ids.contains(&&a["undo_of"])),
        "no undo was recorded for the refused session"
    );
}

#[test]
fn undo_needs_exactly_one_of_id_or_session() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "before\n").unwrap();
    env.ok(&[
        "run",
        "--session",
        "s",
        "--",
        "sh",
        "-c",
        "echo after > a.txt",
    ]);
    let w = env.find("file_write", &env.path("a.txt"));
    let before = env.log();
    let replies = session(
        &env,
        &[
            init(),
            call(
                2,
                "footprints_undo",
                json!({ "id": w["id"], "session": "s" }),
            ),
            call(3, "footprints_undo", json!({})),
            json!({ "jsonrpc": "2.0", "id": 4, "method": "tools/call",
                    "params": { "name": "footprints_undo" } }),
        ],
    );
    for r in &replies[1..] {
        assert_eq!(r["error"]["code"], -32602, "{r}");
        assert_eq!(
            r["error"]["message"],
            "footprints_undo needs either id or session, not both"
        );
    }
    assert_eq!(fs::read(env.path("a.txt")).unwrap(), b"after\n");
    assert_eq!(env.log(), before);
}

#[test]
fn the_tool_list_is_exactly_log_diff_and_undo_with_closed_schemas() {
    let env = Env::new();
    fs::write(env.path("a.txt"), "before\n").unwrap();
    env.ok(&[
        "run",
        "--session",
        "s",
        "--",
        "sh",
        "-c",
        "echo after > a.txt",
    ]);
    let files = data_files(env.home.path());
    let before = env.log();
    let refused_tools = [
        ("footprints_import", json!({ "archive": env.dir() })),
        ("footprints_prune", json!({ "all": true, "yes": true })),
        ("footprints_install", json!({ "agent": "claude-code" })),
        ("footprints_budget", json!({ "size": "1KB" })),
        ("footprints_force", json!({})),
    ];
    let mut messages = vec![
        init(),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" }),
    ];
    for (n, (name, args)) in refused_tools.iter().enumerate() {
        messages.push(call(3 + n as i64, name, args.clone()));
    }
    let replies = session(&env, &messages);
    let tools = replies[1]["result"]["tools"].as_array().unwrap();
    let names: Vec<&str> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
    assert_eq!(
        names,
        ["footprints_log", "footprints_diff", "footprints_undo"]
    );
    for t in tools {
        let schema = &t["inputSchema"];
        assert_eq!(schema["type"], "object", "{t}");
        assert_eq!(schema["additionalProperties"], false, "{t}");
        let props = schema["properties"].as_object().unwrap();
        for banned in ["force", "yes", "permanent", "archive", "budget", "install"] {
            assert!(
                props.keys().all(|k| !k.to_lowercase().contains(banned)),
                "{} offers {banned}: {schema}",
                t["name"]
            );
        }
    }
    for (r, (name, _)) in replies[2..].iter().zip(refused_tools.iter()) {
        assert_eq!(r["error"]["code"], -32602, "{name}: {r}");
        assert_eq!(r["error"]["message"], format!("unknown tool {name}"));
    }
    assert_eq!(env.log(), before);
    assert_eq!(data_files(env.home.path()), files);
    assert_eq!(fs::read(env.path("a.txt")).unwrap(), b"after\n");
}
