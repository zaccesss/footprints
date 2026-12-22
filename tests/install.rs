//! `footprints install <agent>` against real files in a temporary folder. Every test points
//! HOME, USERPROFILE and the vendor variables into that folder or names the file with --file.

use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

struct T {
    _root: tempfile::TempDir,
    home: PathBuf,
    work: PathBuf,
    data: PathBuf,
}

const AGENTS: [(&str, &str); 4] = [
    ("claude-code", footprints::CLAUDE_CODE_SETTINGS),
    ("cursor", footprints::CURSOR_HOOKS),
    ("codex", footprints::CODEX_HOOKS),
    ("gemini", footprints::GEMINI_SETTINGS),
];

impl T {
    fn new() -> Self {
        let root = tempfile::tempdir().unwrap();
        let base = footprints::platform::canonical(root.path()).unwrap();
        let (home, work, data) = (base.join("home"), base.join("work"), base.join("data"));
        for d in [&home, &work, &data] {
            fs::create_dir(d).unwrap();
        }
        T {
            _root: root,
            home,
            work,
            data,
        }
    }

    fn cmd(&self, args: &[&str]) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_footprints"));
        c.args(args)
            .env("HOME", &self.home)
            .env("USERPROFILE", &self.home)
            .env("FOOTPRINTS_HOME", &self.data)
            .env("FOOTPRINTS_TRASH_DIR", self.data.join("trash"))
            .env("NO_COLOR", "1")
            .env_remove("CLAUDE_CONFIG_DIR")
            .env_remove("CODEX_HOME")
            .env_remove("GEMINI_CLI_HOME")
            .current_dir(&self.work)
            .stdin(Stdio::null());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd(args).output().unwrap()
    }

    fn file(&self, name: &str, body: &[u8]) -> PathBuf {
        let p = self.work.join(name);
        fs::write(&p, body).unwrap();
        p
    }
}

fn code(o: &Output) -> i32 {
    o.status.code().unwrap()
}

fn text(b: &[u8]) -> String {
    String::from_utf8_lossy(b).into_owned()
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    v.sort();
    v
}

fn backups(dir: &Path) -> Vec<String> {
    names(dir)
        .into_iter()
        .filter(|n| n.contains(".footprints-backup-"))
        .collect()
}

fn install(t: &T, agent: &str, file: &Path, extra: &[&str]) -> Output {
    let mut args = vec!["install", agent, "--file", file.to_str().unwrap()];
    args.extend_from_slice(extra);
    t.run(&args)
}

fn yes(t: &T, agent: &str, file: &Path) -> Output {
    let o = install(t, agent, file, &["--yes"]);
    assert_eq!(code(&o), 0, "{}\n{}", text(&o.stdout), text(&o.stderr));
    o
}

fn parse(p: &Path) -> Value {
    let s = fs::read_to_string(p).unwrap();
    serde_json::from_str(s.trim_start_matches('\u{feff}')).unwrap()
}

/// JSON text without the white space outside strings.
fn squeeze(text: &str) -> String {
    let (mut out, mut in_str, mut esc) = (String::new(), false, false);
    for c in text.chars() {
        if in_str {
            let was = esc;
            esc = !was && c == '\\';
            in_str = was || c != '"';
            out.push(c);
        } else if !c.is_ascii_whitespace() {
            in_str = c == '"';
            out.push(c);
        }
    }
    out
}

/// an example entry with its command (or its first hook's command) set to `cmd`.
fn with_command(mut entry: Value, cmd: &str) -> Value {
    if entry.get("hooks").is_some() {
        entry["hooks"][0]["command"] = json!(cmd);
    } else {
        entry["command"] = json!(cmd);
    }
    entry
}

fn want(agent: &str, event: &str) -> Value {
    let snippet = AGENTS.iter().find(|(a, _)| *a == agent).unwrap().1;
    serde_json::from_str::<Value>(snippet).unwrap()["hooks"][event][0].clone()
}

#[test]
fn print_is_byte_for_byte_for_all_four_agents() {
    let t = T::new();
    for (agent, snippet) in AGENTS {
        let o = t.run(&["install", agent, "--print"]);
        assert_eq!(code(&o), 0);
        assert_eq!(o.stdout, snippet.as_bytes(), "{agent}");
        assert!(o.stderr.is_empty(), "{agent}: {}", text(&o.stderr));
    }
    assert!(names(&t.home).is_empty());
    assert!(names(&t.work).is_empty());
}

#[test]
fn print_conflicts_with_the_writing_flags() {
    let t = T::new();
    for extra in [
        &["--print", "--yes"][..],
        &["--print", "--project"],
        &["--print", "--uninstall"],
        &["--print", "--file", "x.json"],
        &["--project", "--file", "x.json"],
    ] {
        let mut args = vec!["install", "codex"];
        args.extend_from_slice(extra);
        assert_eq!(code(&t.run(&args)), 2, "{extra:?}");
    }
    assert!(names(&t.work).is_empty());
}

#[test]
fn without_a_terminal_or_yes_it_shows_the_diff_and_refuses() {
    let t = T::new();
    let body = b"{\n  \"theme\": \"dark\"\n}\n";
    let f = t.file("settings.json", body);
    let o = install(&t, "claude-code", &f, &[]);
    assert_eq!(code(&o), 3, "{}", text(&o.stderr));
    // when asking, the diff goes to standard error beside the question
    let err = text(&o.stderr);
    assert!(err.contains("+  \"hooks\": {"), "{err}");
    assert!(err.contains("--yes"));
    assert!(o.stdout.is_empty(), "{}", text(&o.stdout));
    // with --yes the diff is on standard output
    let t2 = T::new();
    let g = t2.file("g.json", body);
    let o = install(&t2, "claude-code", &g, &["--yes"]);
    assert!(text(&o.stdout).contains("+  \"hooks\": {"));
    assert_eq!(fs::read(&f).unwrap(), body);
    assert_eq!(names(&t.work), ["settings.json"]);
    // the bare command at user level refuses the same way and creates nothing
    let o = t.run(&["install", "gemini"]);
    assert_eq!(code(&o), 3);
    assert!(names(&t.home).is_empty());
}

#[test]
fn yes_creates_a_missing_user_file_from_the_example() {
    let t = T::new();
    let o = t.run(&["install", "claude-code", "--yes"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let p = t.home.join(".claude").join("settings.json");
    assert_eq!(
        fs::read_to_string(&p).unwrap(),
        footprints::CLAUDE_CODE_SETTINGS
    );
    assert!(backups(&t.home.join(".claude")).is_empty());
    // the modes of the new file and folder follow the umask, which tests/install_modes.rs sets
    // a second run finds nothing to do
    let o = t.run(&["install", "claude-code"]);
    assert_eq!(code(&o), 0);
    assert!(text(&o.stdout).contains("already holds the footprints hooks"));
}

#[test]
fn other_keys_and_hooks_keep_every_byte_and_a_second_run_changes_nothing() {
    let t = T::new();
    let other_entry = "{ \"matcher\": \"Bash\", \"hooks\": [ { \"type\": \"command\", \"command\": \"lint --fast\" } ] }";
    let body = format!(
        "{{\n  \"model\": \"opus\",\n  \"permissions\": {{ \"allow\": [\"Bash(ls)\"] }},\n  \"hooks\": {{\n    \"Stop\": [ {{ \"hooks\": [ {{ \"type\": \"command\", \"command\": \"say done\" }} ] }} ],\n    \"PreToolUse\": [\n      {other_entry}\n    ]\n  }}\n}}\n"
    );
    let f = t.file("settings.json", body.as_bytes());
    yes(&t, "claude-code", &f);
    let new = fs::read_to_string(&f).unwrap();
    // everything up to the end of the other entry is untouched
    let cut = body.find(other_entry).unwrap() + other_entry.len();
    assert_eq!(&new[..cut], &body[..cut]);
    let v = parse(&f);
    let old: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(v["model"], old["model"]);
    assert_eq!(v["permissions"], old["permissions"]);
    assert_eq!(v["hooks"]["Stop"], old["hooks"]["Stop"]);
    assert_eq!(v["hooks"]["PreToolUse"][0], old["hooks"]["PreToolUse"][0]);
    assert_eq!(
        v["hooks"]["PreToolUse"][1],
        want("claude-code", "PreToolUse")
    );
    assert_eq!(
        v["hooks"]["PostToolUse"][0],
        want("claude-code", "PostToolUse")
    );
    assert_eq!(backups(&t.work).len(), 1);
    let o = install(&t, "claude-code", &f, &["--yes"]);
    assert_eq!(code(&o), 0);
    assert!(text(&o.stdout).contains("already holds"));
    assert_eq!(fs::read_to_string(&f).unwrap(), new);
    assert_eq!(backups(&t.work).len(), 1, "no second backup");
}

#[test]
fn layout_is_kept_and_uninstall_gives_back_the_original_bytes() {
    let cases: [(&str, Vec<u8>); 6] = [
        (
            "four spaces",
            b"{\n    \"a\": 1,\n    \"b\": [\n        2\n    ]\n}\n".to_vec(),
        ),
        (
            "tabs",
            b"{\n\t\"a\": 1,\n\t\"b\": [\n\t\t2\n\t]\n}\n".to_vec(),
        ),
        (
            "crlf",
            b"{\r\n  \"a\": 1,\r\n  \"b\": [\r\n    2\r\n  ]\r\n}\r\n".to_vec(),
        ),
        ("bom", b"\xef\xbb\xbf{\n  \"a\": 1\n}\n".to_vec()),
        ("no trailing newline", b"{\n  \"a\": 1\n}".to_vec()),
        ("one line", b"{\"a\": 1}".to_vec()),
    ];
    for (agent, _) in AGENTS {
        for (name, body) in &cases {
            let t = T::new();
            let f = t.file("s.json", body);
            yes(&t, agent, &f);
            let new = fs::read(&f).unwrap();
            let s = text(&new);
            let v = parse(&f);
            assert_eq!(v["a"], 1, "{agent} {name}");
            assert!(v["hooks"].is_object(), "{agent} {name}");
            match *name {
                "four spaces" => assert!(
                    s.lines()
                        .all(|l| l.bytes().take_while(|b| *b == b' ').count() % 4 == 0),
                    "{agent} {name}:\n{s}"
                ),
                "tabs" => assert!(
                    s.lines().all(|l| !l.starts_with(' ')),
                    "{agent} {name}:\n{s}"
                ),
                "crlf" => assert_eq!(
                    s.matches('\n').count(),
                    s.matches("\r\n").count(),
                    "{agent} {name}:\n{s}"
                ),
                "bom" => assert!(new.starts_with(b"\xef\xbb\xbf"), "{agent} {name}"),
                "one line" => {
                    assert!(!s.contains('\n'), "{agent} {name}:\n{s}");
                    // the example's hooks keep their key order, squeezed onto the one line
                    let snippet = AGENTS.iter().find(|(a, _)| *a == agent).unwrap().1;
                    let m = squeeze(snippet);
                    let hooks = &m[m.find("\"hooks\":").unwrap() + 8..m.len() - 1];
                    assert!(s.contains(hooks), "{agent} {name}:\n{s}");
                }
                _ => assert!(!s.ends_with('\n'), "{agent} {name}"),
            }
            yes(&t, agent, &f);
            let o = install(&t, agent, &f, &["--uninstall", "--yes"]);
            assert_eq!(code(&o), 0, "{}", text(&o.stderr));
            let back = fs::read(&f).unwrap();
            if agent == "cursor" {
                // the version line footprints added stays, since Cursor needs it
                let v = parse(&f);
                assert_eq!(v["version"], 1);
                assert!(v.get("hooks").is_none(), "{agent} {name}");
            } else {
                assert_eq!(text(&back), text(body), "{agent} {name}");
            }
        }
    }
}

#[test]
fn a_stale_own_entry_is_replaced_in_place() {
    let t = T::new();
    let body = json!({ "hooks": { "PreToolUse": [
        { "matcher": "Write", "hooks": [ { "type": "command", "command": "\"/opt/my tools/footprints\" hook pre" } ] },
        { "matcher": "Bash", "hooks": [ { "type": "command", "command": "lint" } ] }
    ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    let o = yes(&t, "claude-code", &f);
    let out = text(&o.stdout);
    assert!(
        out.lines()
            .any(|l| l.starts_with('-') && l.contains("\"matcher\": \"Write\"")),
        "{out}"
    );
    let v = parse(&f);
    let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(pre.len(), 2);
    // the matcher is refreshed and the quoted path is kept
    assert_eq!(
        pre[0],
        with_command(
            want("claude-code", "PreToolUse"),
            "\"/opt/my tools/footprints\" hook pre"
        )
    );
    assert_eq!(pre[1], body["hooks"]["PreToolUse"][1]);
}

#[test]
fn a_mixed_entry_keeps_the_other_command() {
    let t = T::new();
    let body = json!({ "hooks": { "PreToolUse": [
        { "matcher": "Edit", "hooks": [
            { "type": "command", "command": "lint" },
            { "type": "command", "command": "footprints hook pre" }
        ] }
    ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "claude-code", &f);
    let v = parse(&f);
    let pre = v["hooks"]["PreToolUse"].as_array().unwrap();
    assert_eq!(
        pre[0],
        json!({ "matcher": "Edit", "hooks": [ { "type": "command", "command": "lint" } ] })
    );
    assert_eq!(pre[1], want("claude-code", "PreToolUse"));
    // an entry that only looks like ours is not ours
    let body = json!({ "hooks": { "PreToolUse": [
        { "hooks": [ { "type": "command", "command": "env X=1 footprints hook pre" } ] }
    ] } });
    let f = t.file(
        "t.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "claude-code", &f);
    let v = parse(&f);
    assert_eq!(v["hooks"]["PreToolUse"][0], body["hooks"]["PreToolUse"][0]);
    assert_eq!(v["hooks"]["PreToolUse"].as_array().unwrap().len(), 2);
}

fn refused(t: &T, agent: &str, f: &Path, extra: &[&str]) -> String {
    let before_dir = names(f.parent().unwrap());
    let before = fs::symlink_metadata(f).ok().map(|_| fs::read(f).ok());
    let mut args = vec!["--yes"];
    args.extend_from_slice(extra);
    let o = install(t, agent, f, &args);
    assert_eq!(code(&o), 3, "{}\n{}", text(&o.stdout), text(&o.stderr));
    assert_eq!(
        names(f.parent().unwrap()),
        before_dir,
        "no file left behind"
    );
    assert_eq!(
        fs::symlink_metadata(f).ok().map(|_| fs::read(f).ok()),
        before
    );
    text(&o.stderr)
}

#[test]
fn each_refusal_leaves_the_file_alone() {
    let t = T::new();
    let e = refused(
        &t,
        "claude-code",
        &t.file("a.json", b"{\n  \"a\": 1,\n}\n"),
        &[],
    );
    assert!(
        e.contains("line 3") && e.contains("trailing commas") && e.contains("--print"),
        "{e}"
    );
    refused(&t, "claude-code", &t.file("b.json", b"// note\n{}\n"), &[]);
    refused(&t, "claude-code", &t.file("c.json", b"[1, 2]\n"), &[]);
    refused(
        &t,
        "claude-code",
        &t.file("d.json", b"{\"hooks\": []}\n"),
        &[],
    );
    refused(
        &t,
        "claude-code",
        &t.file("e.json", b"{\"hooks\": {\"PreToolUse\": {}}}\n"),
        &[],
    );
    refused(
        &t,
        "codex",
        &t.file("e2.json", b"{\"hooks\": {\"PreToolUse\": 1}}\n"),
        &["--uninstall"],
    );
    refused(
        &t,
        "gemini",
        &t.file("f.json", b"{\"name\": \"\xff\"}\n"),
        &[],
    );
    let e = refused(&t, "cursor", &t.file("g.json", b"{\"version\": 2}\n"), &[]);
    assert!(e.contains("version"), "{e}");
    let dir = t.work.join("h.json");
    fs::create_dir(&dir).unwrap();
    refused(&t, "codex", &dir, &[]);
    let ro = t.file("ro.json", b"{}\n");
    let mut p = fs::metadata(&ro).unwrap().permissions();
    p.set_readonly(true);
    fs::set_permissions(&ro, p).unwrap();
    let e = refused(&t, "codex", &ro, &[]);
    assert!(e.contains("read-only"), "{e}");
    #[cfg(unix)]
    {
        let link = t.work.join("dangling.json");
        std::os::unix::fs::symlink(t.work.join("nowhere.json"), &link).unwrap();
        let e = refused(&t, "codex", &link, &[]);
        assert!(e.contains("does not exist"), "{e}");
        assert!(!t.work.join("nowhere.json").exists());
    }
}

#[cfg(unix)]
#[test]
fn the_backup_holds_the_original_bytes_and_mode() {
    use std::os::unix::fs::PermissionsExt;
    for mode in [0o600, 0o644] {
        let t = T::new();
        let body = b"{\n  \"a\": 1\n}\n";
        let f = t.file("s.json", body);
        fs::set_permissions(&f, fs::Permissions::from_mode(mode)).unwrap();
        let o = yes(&t, "codex", &f);
        let b = backups(&t.work);
        assert_eq!(b.len(), 1);
        assert!(b[0].starts_with("s.json.footprints-backup-"), "{b:?}");
        let bp = t.work.join(&b[0]);
        assert!(text(&o.stdout).contains(&b[0]));
        assert_eq!(fs::read(&bp).unwrap(), body);
        let m = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(m(&bp), mode);
        assert_eq!(m(&f), mode);
        assert_eq!(names(&t.work).len(), 2, "no temporary file is left");
    }
}

#[cfg(unix)]
#[test]
fn a_symlinked_file_stays_a_link() {
    let t = T::new();
    let real_dir = t.work.join("dotfiles");
    fs::create_dir(&real_dir).unwrap();
    let real = real_dir.join("settings.json");
    fs::write(&real, b"{\"a\": 1}\n").unwrap();
    let link = t.work.join("settings.json");
    std::os::unix::fs::symlink(&real, &link).unwrap();
    yes(&t, "gemini", &link);
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );
    assert_eq!(fs::read_link(&link).unwrap(), real);
    assert!(parse(&real)["hooks"]["BeforeTool"].is_array());
    assert_eq!(
        backups(&real_dir).len(),
        1,
        "the backup sits beside the real file"
    );
    assert_eq!(names(&t.work), ["dotfiles", "settings.json"]);
}

#[test]
fn cursor_version_is_added_when_missing_and_kept_when_one() {
    let t = T::new();
    let f = t.file("a.json", b"{\"hooks\": {}}\n");
    yes(&t, "cursor", &f);
    let v = parse(&f);
    assert_eq!(v["version"], 1);
    assert_eq!(v["hooks"]["preToolUse"][0], want("cursor", "preToolUse"));
    let f = t.file("b.json", b"{\n  \"version\": 1\n}\n");
    yes(&t, "cursor", &f);
    let s = fs::read_to_string(&f).unwrap();
    assert!(s.starts_with("{\n  \"version\": 1,\n  \"hooks\": {"), "{s}");
    assert_eq!(s.matches("\"version\"").count(), 1);
    // with the version already there, uninstall gives back the original bytes
    let o = install(&t, "cursor", &f, &["--uninstall", "--yes"]);
    assert_eq!(code(&o), 0);
    assert_eq!(fs::read_to_string(&f).unwrap(), "{\n  \"version\": 1\n}\n");
}

#[test]
fn uninstall_never_creates_a_missing_file() {
    let t = T::new();
    let o = t.run(&["install", "codex", "--uninstall", "--yes"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert!(
        text(&o.stdout).contains("does not exist"),
        "{}",
        text(&o.stdout)
    );
    assert!(names(&t.home).is_empty());
    let f = t.file("s.json", b"{\"hooks\": {\"Stop\": []}}\n");
    let o = install(&t, "codex", &f, &["--uninstall", "--yes"]);
    assert_eq!(code(&o), 0);
    assert!(text(&o.stdout).contains("holds no footprints hooks"));
    assert_eq!(fs::read(&f).unwrap(), b"{\"hooks\": {\"Stop\": []}}\n");
}

#[test]
fn default_paths_and_vendor_variables() {
    let t = T::new();
    let ok = |c: &mut Command| {
        let o = c.output().unwrap();
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        text(&o.stderr)
    };
    ok(&mut t.cmd(&["install", "codex", "--yes"]));
    assert!(t.home.join(".codex/hooks.json").is_file());
    ok(&mut t.cmd(&["install", "gemini", "--yes"]));
    assert!(t.home.join(".gemini/settings.json").is_file());
    if !cfg!(windows) {
        ok(&mut t.cmd(&["install", "cursor", "--yes"]));
        assert!(t.home.join(".cursor/hooks.json").is_file());
    }
    let vendor = t.work.join("vendor");
    ok(t.cmd(&["install", "claude-code", "--yes"])
        .env("CLAUDE_CONFIG_DIR", &vendor));
    assert!(vendor.join("settings.json").is_file());
    ok(t.cmd(&["install", "codex", "--yes"])
        .env("CODEX_HOME", &vendor));
    assert!(vendor.join("hooks.json").is_file());
    ok(t.cmd(&["install", "gemini", "--yes"])
        .env("GEMINI_CLI_HOME", &vendor));
    assert!(vendor.join(".gemini/settings.json").is_file());
    // a relative or empty variable is ignored with a warning
    let e = ok(t
        .cmd(&["install", "claude-code", "--yes"])
        .env("CLAUDE_CONFIG_DIR", "rel"));
    assert!(
        e.contains("CLAUDE_CONFIG_DIR is not an absolute path"),
        "{e}"
    );
    assert!(t.home.join(".claude/settings.json").is_file());
    assert!(!t.work.join("rel").exists());
    let e = ok(t.cmd(&["install", "codex", "--yes"]).env("CODEX_HOME", ""));
    assert!(e.contains("CODEX_HOME is set but empty"), "{e}");
    // --project uses the current folder and names the file
    let e = ok(&mut t.cmd(&["install", "claude-code", "--project", "--yes"]));
    let p = t.work.join(".claude").join("settings.json");
    assert!(p.is_file());
    assert!(e.contains(&p.display().to_string()), "{e}");
}

#[cfg(windows)]
#[test]
fn cursor_at_user_level_refuses_on_windows() {
    let t = T::new();
    let o = t.run(&["install", "cursor", "--yes"]);
    assert_eq!(code(&o), 3);
    assert!(text(&o.stderr).contains("--project"));
    assert!(names(&t.home).is_empty());
}

#[test]
fn the_other_scope_is_warned_about() {
    let t = T::new();
    let o = t.run(&["install", "codex", "--project", "--yes"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    let o = t.run(&["install", "codex"]);
    assert_eq!(code(&o), 3);
    assert!(
        text(&o.stderr).contains("already holds the footprints hooks"),
        "{}",
        text(&o.stderr)
    );
    // --file never warns
    let f = t.file("x.json", b"{}\n");
    let o = install(&t, "codex", &f, &[]);
    assert!(!text(&o.stderr).contains("already holds"));
}

#[test]
fn codex_is_told_to_review_the_hooks() {
    let t = T::new();
    let f = t.file("h.json", b"{}\n");
    let o = yes(&t, "codex", &f);
    assert!(text(&o.stdout).contains("/hooks"));
}

#[test]
fn control_characters_in_the_file_are_escaped_in_the_diff() {
    let t = T::new();
    let f = t.file(
        "s.json",
        "{\"name\": \"a\u{9b}31mb\u{202e}c\u{85}\"}\n".as_bytes(),
    );
    let o = install(&t, "codex", &f, &[]);
    assert_eq!(code(&o), 3);
    let out = text(&o.stderr);
    assert!(out.contains("\\u{9b}31mb\\u{202e}c\\u{85}"), "{out}");
    assert!(
        !out.contains('\u{9b}') && !out.contains('\u{202e}'),
        "{out}"
    );
}

#[test]
fn the_mcp_server_offers_no_install_tool() {
    let t = T::new();
    let mut child = t
        .cmd(&["mcp"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    {
        use std::io::Write;
        let mut i = child.stdin.take().unwrap();
        let init = json!({ "jsonrpc": "2.0", "id": 1, "method": "initialize", "params": {
            "protocolVersion": "2025-06-18", "capabilities": {},
            "clientInfo": { "name": "test", "version": "0" } } });
        writeln!(i, "{init}").unwrap();
        writeln!(
            i,
            "{}",
            json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/list" })
        )
        .unwrap();
    }
    let out = child.wait_with_output().unwrap();
    let list: Value = text(&out.stdout)
        .lines()
        .map(|l| serde_json::from_str::<Value>(l).unwrap())
        .find(|v| v["id"] == 2)
        .unwrap();
    let tools: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(!tools.is_empty());
    for t in tools {
        for banned in ["install", "settings", "hook"] {
            assert!(!t.contains(banned), "{t}");
        }
    }
}

#[test]
fn a_blank_file_gets_the_example_with_its_byte_order_mark_kept() {
    let t = T::new();
    let f = t.file("blank.json", b" \n\t\n");
    yes(&t, "gemini", &f);
    assert_eq!(fs::read_to_string(&f).unwrap(), footprints::GEMINI_SETTINGS);
    let f = t.file("bom.json", b"\xef\xbb\xbf\n");
    yes(&t, "cursor", &f);
    let mut want = b"\xef\xbb\xbf".to_vec();
    want.extend_from_slice(footprints::CURSOR_HOOKS.as_bytes());
    assert_eq!(fs::read(&f).unwrap(), want);
}

#[test]
fn a_second_copy_of_our_entry_is_removed() {
    let t = T::new();
    let ours = want("codex", "PreToolUse");
    let body =
        json!({ "hooks": { "PreToolUse": [ ours, { "matcher": "x", "hooks": [] }, ours ] } });
    let f = t.file(
        "h.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "codex", &f);
    let v = parse(&f);
    assert_eq!(
        v["hooks"]["PreToolUse"],
        json!([ours, { "matcher": "x", "hooks": [] }])
    );
}

#[test]
fn a_chained_command_is_never_taken_for_ours() {
    for chained in [
        "footprints hook pre && my-guard check",
        "footprints hook pre; other-audit --log",
        "footprints hook pre | tee log.txt",
        "footprints hook pre 2>&1 >/dev/null || true",
    ] {
        let t = T::new();
        let entry =
            json!({ "matcher": "Bash", "hooks": [ { "type": "command", "command": chained } ] });
        let body = json!({ "hooks": { "PreToolUse": [ entry ] } });
        let f = t.file(
            "s.json",
            serde_json::to_string_pretty(&body).unwrap().as_bytes(),
        );
        yes(&t, "claude-code", &f);
        let v = parse(&f);
        assert_eq!(v["hooks"]["PreToolUse"][0], entry, "{chained}");
        assert_eq!(
            v["hooks"]["PreToolUse"][1],
            want("claude-code", "PreToolUse")
        );
        let o = install(&t, "claude-code", &f, &["--uninstall", "--yes"]);
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        assert_eq!(parse(&f), body, "{chained} survives uninstall");
    }
}

#[test]
fn a_file_over_4_mib_is_refused() {
    let t = T::new();
    let mut big = b"{\"a\": \"".to_vec();
    big.resize(4 * 1024 * 1024, b'x');
    big.extend_from_slice(b"\"}\n");
    let f = t.file("big.json", &big);
    let e = refused(&t, "codex", &f, &[]);
    assert!(e.contains("4 MiB"), "{e}");
}

#[cfg(unix)]
#[test]
fn a_symlink_loop_is_refused() {
    let t = T::new();
    let a = t.work.join("a.json");
    let b = t.work.join("b.json");
    std::os::unix::fs::symlink(&b, &a).unwrap();
    std::os::unix::fs::symlink(&a, &b).unwrap();
    let e = refused(&t, "codex", &a, &[]);
    assert!(e.contains("cannot be followed"), "{e}");
}

#[cfg(unix)]
#[test]
fn a_read_only_folder_is_refused() {
    use std::os::unix::fs::PermissionsExt;
    let t = T::new();
    let dir = t.work.join("locked");
    fs::create_dir(&dir).unwrap();
    let f = dir.join("s.json");
    fs::write(&f, b"{}\n").unwrap();
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o555)).unwrap();
    let o = install(&t, "codex", &f, &["--yes"]);
    let missing = dir.join("new").join("s.json");
    let o2 = install(&t, "codex", &missing, &["--yes"]);
    let left = names(&dir);
    fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
    assert_eq!(code(&o), 3, "{}", text(&o.stderr));
    assert!(
        text(&o.stderr).contains("not writable"),
        "{}",
        text(&o.stderr)
    );
    assert_eq!(code(&o2), 3, "{}", text(&o2.stderr));
    assert_eq!(left, ["s.json"]);
    assert_eq!(fs::read(&f).unwrap(), b"{}\n");
}

#[test]
fn an_entry_with_its_own_agent_name_is_ours() {
    let t = T::new();
    let theirs =
        json!({ "matcher": "Bash", "hooks": [ { "type": "command", "command": "lint" } ] });
    let named = json!({ "matcher": "Write", "hooks": [
        { "type": "command", "command": "/opt/homebrew/bin/footprints hook pre --agent work" }
    ] });
    let body = json!({ "hooks": { "PreToolUse": [ named, theirs ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "claude-code", &f);
    // refreshed where it was rather than added a second time. The full path and the agent
    // name survive and the matcher comes from the example
    let kept = with_command(
        want("claude-code", "PreToolUse"),
        "/opt/homebrew/bin/footprints hook pre --agent work",
    );
    assert_eq!(parse(&f)["hooks"]["PreToolUse"], json!([kept, theirs]));
    // the other forms the CLI accepts are ours too, so uninstall removes them
    let body = json!({ "hooks": {
        "PreToolUse": [
            { "matcher": "Write", "hooks": [
                { "type": "command", "command": "footprints hook --from cursor pre --agent=work" }
            ] },
            theirs
        ],
        "PostToolUse": [
            { "hooks": [
                { "type": "command", "command": "/usr/local/bin/footprints hook post --from=gemini --agent=x" }
            ] }
        ]
    } });
    let g = t.file(
        "g.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    let o = install(&t, "claude-code", &g, &["--uninstall", "--yes"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(parse(&g), json!({ "hooks": { "PreToolUse": [ theirs ] } }));
}

#[test]
fn a_refresh_keeps_the_program_word_and_agent_name_as_written() {
    for (agent, event, stale, kept) in [
        // a full path with a stale matcher: the matcher is refreshed and the path kept
        (
            "codex",
            "PreToolUse",
            json!({ "matcher": "^Bash$", "hooks": [
                { "type": "command", "command": "/opt/homebrew/bin/footprints hook pre --from codex" }
            ] }),
            "/opt/homebrew/bin/footprints hook pre --from codex",
        ),
        // a quoted Windows path keeps its quotes and `--agent=` keeps its form
        (
            "claude-code",
            "PreToolUse",
            json!({ "matcher": "Write", "hooks": [
                { "type": "command", "command": "\"C:\\Program Files\\footprints\\footprints.exe\" hook pre --agent=work" }
            ] }),
            "\"C:\\Program Files\\footprints\\footprints.exe\" hook pre --agent=work",
        ),
        // the agent name is kept and the rest of the command comes from the example
        (
            "cursor",
            "preToolUse",
            json!({ "command": "footprints hook --agent ci pre", "matcher": "Write" }),
            "footprints hook pre --from cursor --agent ci",
        ),
    ] {
        let t = T::new();
        let body = json!({ "hooks": { event: [ stale ] } });
        let f = t.file(
            "s.json",
            serde_json::to_string_pretty(&body).unwrap().as_bytes(),
        );
        yes(&t, agent, &f);
        let v = parse(&f);
        assert_eq!(
            v["hooks"][event],
            json!([with_command(want(agent, event), kept)]),
            "{agent}"
        );
        // a second run finds the refreshed entry current
        let o = install(&t, agent, &f, &["--yes"]);
        assert!(text(&o.stdout).contains("already holds"), "{agent}");
    }
}

#[test]
fn an_entry_that_differs_only_in_program_and_agent_is_left_byte_for_byte() {
    for (agent, snippet, from, to) in [
        (
            "cursor",
            footprints::CURSOR_HOOKS,
            "\"footprints hook",
            "\"/opt/homebrew/bin/footprints hook",
        ),
        (
            "claude-code",
            footprints::CLAUDE_CODE_SETTINGS,
            "\"footprints hook pre\"",
            "\"footprints hook pre --agent work\"",
        ),
    ] {
        let t = T::new();
        let body = snippet.replace(from, to);
        assert_ne!(body, snippet);
        let f = t.file("s.json", body.as_bytes());
        let o = yes(&t, agent, &f);
        assert!(text(&o.stdout).contains("already holds"), "{agent}");
        assert_eq!(fs::read_to_string(&f).unwrap(), body, "{agent}");
        assert!(backups(&t.work).is_empty(), "{agent}");
        // uninstall still finds every one of them
        let o = install(&t, agent, &f, &["--uninstall", "--yes"]);
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        assert!(parse(&f).get("hooks").is_none(), "{agent}");
    }
}

#[test]
fn a_mixed_group_passes_its_program_word_to_the_new_entry() {
    let t = T::new();
    // the first footprints command in the file is under PostToolUse, written before the mixed
    // group, so only the mixed-group rule gives the new PreToolUse entry the /m path
    let post = with_command(
        want("claude-code", "PostToolUse"),
        "/a/footprints hook post --agent a",
    );
    let mixed = json!({ "matcher": "Edit", "hooks": [
        { "type": "command", "command": "lint" },
        { "type": "command", "command": "/m/footprints hook pre --agent m" }
    ] });
    let body = format!("{{\"hooks\": {{\"PostToolUse\": [{post}], \"PreToolUse\": [{mixed}]}}}}\n");
    let f = t.file("s.json", body.as_bytes());
    yes(&t, "claude-code", &f);
    let v = parse(&f);
    assert_eq!(
        v["hooks"]["PreToolUse"],
        json!([
            { "matcher": "Edit", "hooks": [ { "type": "command", "command": "lint" } ] },
            with_command(
                want("claude-code", "PreToolUse"),
                "/m/footprints hook pre --agent m"
            )
        ])
    );
    assert_eq!(
        v["hooks"]["PostToolUseFailure"],
        json!([with_command(
            want("claude-code", "PostToolUseFailure"),
            "/a/footprints hook post --agent a"
        )])
    );
    assert_eq!(v["hooks"]["PostToolUse"], json!([post]));
    let o = install(&t, "claude-code", &f, &["--yes"]);
    assert!(
        text(&o.stdout).contains("already holds"),
        "{}",
        text(&o.stdout)
    );
}

#[test]
fn uninstall_removes_entries_with_any_program_word_or_agent_name() {
    let t = T::new();
    let theirs =
        json!({ "matcher": "Bash", "hooks": [ { "type": "command", "command": "lint" } ] });
    let body = json!({ "hooks": {
        "PreToolUse": [
            { "matcher": "Write", "hooks": [
                { "type": "command", "command": "\"C:\\Program Files\\footprints\\footprints.exe\" hook pre --agent=work" }
            ] },
            theirs
        ],
        "PostToolUse": [
            { "hooks": [ { "type": "command", "command": "/opt/homebrew/bin/footprints hook post --agent work" } ] }
        ],
        "PostToolUseFailure": [
            { "hooks": [ { "type": "command", "command": "'/opt/my tools/footprints' hook post" } ] }
        ]
    } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    let o = install(&t, "claude-code", &f, &["--uninstall", "--yes"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(parse(&f), json!({ "hooks": { "PreToolUse": [ theirs ] } }));
}

#[test]
fn a_new_event_takes_the_program_word_and_agent_name_already_in_the_file() {
    let t = T::new();
    let exe = "\"C:\\Program Files\\footprints\\footprints.exe\"";
    let before = with_command(
        want("gemini", "BeforeTool"),
        &format!("{exe} hook pre --from gemini --agent=work"),
    );
    let body = json!({ "hooks": { "BeforeTool": [ before ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "gemini", &f);
    let v = parse(&f);
    assert_eq!(v["hooks"]["BeforeTool"], json!([before]));
    assert_eq!(
        v["hooks"]["AfterTool"],
        json!([with_command(
            want("gemini", "AfterTool"),
            &format!("{exe} hook post --from gemini --agent=work")
        )])
    );
    let o = install(&t, "gemini", &f, &["--yes"]);
    assert!(
        text(&o.stdout).contains("already holds"),
        "{}",
        text(&o.stdout)
    );
}

#[test]
fn new_entries_stay_bare_when_the_file_has_no_footprints_command() {
    let t = T::new();
    let theirs = json!({ "matcher": "run_shell_command", "hooks": [
        { "type": "command", "command": "/opt/homebrew/bin/audit hook pre --agent=work" }
    ] });
    let body = json!({ "hooks": { "BeforeTool": [ theirs ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "gemini", &f);
    let v = parse(&f);
    assert_eq!(
        v["hooks"]["BeforeTool"],
        json!([theirs, want("gemini", "BeforeTool")])
    );
    assert_eq!(
        v["hooks"]["AfterTool"],
        json!([want("gemini", "AfterTool")])
    );
}

#[test]
fn new_entries_follow_the_first_footprints_command_in_file_order() {
    let t = T::new();
    // written PreToolUse first, though PostToolUse sorts first by name
    let pre = with_command(
        want("claude-code", "PreToolUse"),
        "/opt/a/footprints hook pre --agent a",
    );
    let post = with_command(
        want("claude-code", "PostToolUse"),
        "/opt/b/footprints hook post --agent b",
    );
    let body = format!("{{\"hooks\": {{\"PreToolUse\": [{pre}], \"PostToolUse\": [{post}]}}}}\n");
    let f = t.file("s.json", body.as_bytes());
    yes(&t, "claude-code", &f);
    let v = parse(&f);
    assert_eq!(
        v["hooks"]["PostToolUseFailure"],
        json!([with_command(
            want("claude-code", "PostToolUseFailure"),
            "/opt/a/footprints hook post --agent a"
        )])
    );
}

#[test]
fn an_entry_added_beside_other_tools_takes_the_program_word_in_the_file() {
    let t = T::new();
    let theirs =
        json!({ "matcher": "Bash", "hooks": [ { "type": "command", "command": "lint" } ] });
    let post = with_command(
        want("claude-code", "PostToolUse"),
        "/opt/homebrew/bin/footprints hook post --agent work",
    );
    let body = json!({ "hooks": { "PreToolUse": [ theirs ], "PostToolUse": [ post ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "claude-code", &f);
    let v = parse(&f);
    assert_eq!(
        v["hooks"]["PreToolUse"],
        json!([
            theirs,
            with_command(
                want("claude-code", "PreToolUse"),
                "/opt/homebrew/bin/footprints hook pre --agent work"
            )
        ])
    );
}

#[test]
fn a_hook_name_written_twice_counts_where_it_last_appears() {
    let t = T::new();
    let entry = |event: &str, cmd: &str| with_command(want("claude-code", event), cmd);
    let dead = entry("PreToolUse", "/a/footprints hook pre --agent a");
    let b = entry("PostToolUse", "/b/footprints hook post --agent b");
    let live = entry("PreToolUse", "/c/footprints hook pre --agent c");
    // a JSON reader keeps the last PreToolUse, the copy the agent runs, which comes after
    // PostToolUse. Counting it at its first place would give /c and the dead copy would give /a
    let body = format!(
        "{{\"hooks\": {{\"PreToolUse\": [{dead}], \"PostToolUse\": [{b}], \"PreToolUse\": [{live}]}}}}\n"
    );
    let f = t.file("s.json", body.as_bytes());
    yes(&t, "claude-code", &f);
    let v = parse(&f);
    assert_eq!(
        v["hooks"]["PostToolUseFailure"],
        json!([entry(
            "PostToolUseFailure",
            "/b/footprints hook post --agent b"
        )])
    );
    assert_eq!(v["hooks"]["PreToolUse"], json!([live]));
}

/// installs from a Claude Code file with one PreToolUse entry running `cmd` and returns the
/// result, after checking that a second run finds nothing to change.
fn from_one_entry(t: &T, cmd: &str) -> (PathBuf, Value) {
    let body = json!({ "hooks": { "PreToolUse": [
        { "matcher": "Write", "hooks": [ { "type": "command", "command": cmd } ] }
    ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(t, "claude-code", &f);
    let v = parse(&f);
    let o = install(t, "claude-code", &f, &["--yes"]);
    assert!(
        text(&o.stdout).contains("already holds"),
        "{cmd}: {}",
        text(&o.stdout)
    );
    (f, v)
}

/// every Claude Code hook as the example has it, run by `program` with `tail` at the end.
fn all_hooks(program: &str, tail: &str) -> Value {
    json!({
        "PreToolUse": [ with_command(want("claude-code", "PreToolUse"), &format!("{program} hook pre{tail}")) ],
        "PostToolUse": [ with_command(want("claude-code", "PostToolUse"), &format!("{program} hook post{tail}")) ],
        "PostToolUseFailure": [ with_command(want("claude-code", "PostToolUseFailure"), &format!("{program} hook post{tail}")) ]
    })
}

#[test]
fn a_path_dragged_in_from_finder_is_ours() {
    let t = T::new();
    // macOS Terminal puts a backslash before each space of a dragged-in file
    let exe = "/Users/a/My\\ Tools/footprints";
    // refreshed where it was with the path kept byte for byte and carried to every new hook
    let (f, v) = from_one_entry(&t, &format!("{exe} hook --agent work pre"));
    assert_eq!(v["hooks"], all_hooks(exe, " --agent work"));
    let o = install(&t, "claude-code", &f, &["--uninstall", "--yes"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(parse(&f), json!({}));
}

#[test]
fn a_backslash_before_a_quote_is_a_plain_character() {
    let t = T::new();
    // cmd.exe reads this as C:\Program Files\footprints\footprints.exe. Read as sh reads it, the
    // backslash would escape the quote and the entry would not count as ours
    let exe = "C:\\\"Program Files\"\\footprints\\footprints.exe";
    // refreshed where it was with the path kept byte for byte and carried to every new hook
    let (f, v) = from_one_entry(&t, &format!("{exe} hook pre"));
    assert_eq!(v["hooks"], all_hooks(exe, ""));
    let o = install(&t, "claude-code", &f, &["--uninstall", "--yes"]);
    assert_eq!(code(&o), 0, "{}", text(&o.stderr));
    assert_eq!(parse(&f), json!({}));
}

#[test]
fn windows_paths_quoted_or_not_are_read_as_before() {
    for exe in [
        "\"C:\\Program Files\\footprints\\footprints.exe\"",
        "C:\\tools\\footprints.exe",
        "\"C:\\Program Files\\\"footprints.exe",
    ] {
        let t = T::new();
        let (f, v) = from_one_entry(&t, &format!("{exe} hook --agent work pre"));
        assert_eq!(v["hooks"], all_hooks(exe, " --agent work"), "{exe}");
        let o = install(&t, "claude-code", &f, &["--uninstall", "--yes"]);
        assert_eq!(code(&o), 0, "{exe}: {}", text(&o.stderr));
        assert_eq!(parse(&f), json!({}), "{exe}");
    }
}

#[test]
fn two_backslashes_before_a_space_split_the_words() {
    let t = T::new();
    // sh reads the agent name a\ and then a stray b, which clap refuses. The command is someone
    // else's, so it keeps every byte and a working entry of ours goes beside it
    let cmd = "footprints hook pre --agent a\\\\ b";
    let theirs = with_command(want("claude-code", "PreToolUse"), cmd);
    let body = json!({ "hooks": { "PreToolUse": [ theirs ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "claude-code", &f);
    assert!(
        fs::read_to_string(&f)
            .unwrap()
            .contains(&serde_json::to_string(cmd).unwrap())
    );
    assert_eq!(
        parse(&f)["hooks"],
        json!({
            "PreToolUse": [ theirs, want("claude-code", "PreToolUse") ],
            "PostToolUse": [ want("claude-code", "PostToolUse") ],
            "PostToolUseFailure": [ want("claude-code", "PostToolUseFailure") ]
        })
    );
    let o = install(&t, "claude-code", &f, &["--yes"]);
    assert!(
        text(&o.stdout).contains("already holds"),
        "{}",
        text(&o.stdout)
    );
}

#[test]
fn a_comment_sign_that_starts_a_word_makes_the_command_someone_elses() {
    let t = T::new();
    // sh reads `#x` as a comment, so this runs with --agent and no name. It is left whole and
    // never copied into the new hooks
    let theirs =
        json!({ "command": "/usr/local/bin/footprints hook post --from cursor --agent #x" });
    let body = json!({ "version": 1, "hooks": { "stop": [ theirs ] } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    yes(&t, "cursor", &f);
    let v = parse(&f);
    assert_eq!(v["hooks"]["stop"], json!([theirs]));
    assert_eq!(
        v["hooks"]["preToolUse"],
        json!([want("cursor", "preToolUse")])
    );
    // inside quotes or inside a word a `#` is part of the name
    for agent in ["--agent \"#x\"", "--agent a#b"] {
        let t = T::new();
        let ours = json!({ "command": format!("/usr/local/bin/footprints hook post --from cursor {agent}") });
        let body = json!({ "version": 1, "hooks": { "stop": [ ours ] } });
        let f = t.file(
            "s.json",
            serde_json::to_string_pretty(&body).unwrap().as_bytes(),
        );
        yes(&t, "cursor", &f);
        assert_eq!(
            parse(&f)["hooks"]["preToolUse"],
            json!([with_command(
                want("cursor", "preToolUse"),
                &format!("/usr/local/bin/footprints hook pre --from cursor {agent}")
            )]),
            "{agent}"
        );
        let o = install(&t, "cursor", &f, &["--uninstall", "--yes"]);
        assert_eq!(code(&o), 0, "{}", text(&o.stderr));
        assert_eq!(parse(&f), json!({ "version": 1 }), "{agent}");
    }
}

/// a Claude Code file whose one hook runs `program`.
fn runs(t: &T, name: &str, program: &str) -> PathBuf {
    let pre = with_command(
        want("claude-code", "PreToolUse"),
        &format!("{program} hook pre"),
    );
    let body = json!({ "hooks": { "PreToolUse": [ pre ] } });
    t.file(
        name,
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    )
}

#[test]
fn a_missing_program_is_warned_about_once_and_changes_nothing_else() {
    let t = T::new();
    let gone = t.work.join("gone").join("footprints");
    let exe = format!("\"{}\"", gone.display());
    let f = runs(&t, "s.json", &exe);
    let warning = format!("{} does not exist", gone.display());
    let count = |o: &Output| text(&o.stderr).matches(&warning).count();
    // asked with no terminal: refused as before, with the warning beside the diff
    let o = install(&t, "claude-code", &f, &[]);
    assert_eq!(code(&o), 3, "{}", text(&o.stderr));
    assert_eq!(count(&o), 1, "{}", text(&o.stderr));
    // the warning comes after the diff and before the refusal, where the question would be
    let err = text(&o.stderr);
    let at = |s: &str| err.find(s).unwrap_or_else(|| panic!("{s} missing: {err}"));
    assert!(
        at("@@") < at("does not exist") && at("does not exist") < at("not a terminal"),
        "{err}"
    );
    // three hooks run it and it is named once. The file is written as it would be without it
    let o = yes(&t, "claude-code", &f);
    assert_eq!(count(&o), 1, "{}", text(&o.stderr));
    let err = text(&o.stderr);
    assert!(
        err.contains(&format!(
            "the footprints hooks in {} that run it cannot start",
            f.display()
        )) && err.contains("--uninstall"),
        "{err}"
    );
    assert_eq!(parse(&f)["hooks"], all_hooks(&exe, ""));
    // a rerun with nothing to change still says so
    let o = yes(&t, "claude-code", &f);
    assert!(
        text(&o.stdout).contains("already holds"),
        "{}",
        text(&o.stdout)
    );
    assert_eq!(count(&o), 1, "{}", text(&o.stderr));
}

#[test]
fn a_program_that_is_there_or_found_through_path_is_not_warned_about() {
    let t = T::new();
    let bin = t.work.join("bin");
    fs::create_dir(&bin).unwrap();
    fs::write(bin.join("footprints"), b"").unwrap();
    // none of the relative ones exists under the working folder either
    let other_system = if cfg!(windows) {
        "/gone/footprints"
    } else {
        "C:\\gone\\footprints.exe"
    };
    let present = format!("\"{}\"", bin.join("footprints").display());
    for (i, program) in [
        present.as_str(),
        "footprints",
        "./gone/footprints",
        "gone/footprints",
        other_system,
    ]
    .into_iter()
    .enumerate()
    {
        let f = runs(&t, &format!("s{i}.json"), program);
        let o = yes(&t, "claude-code", &f);
        assert!(
            !text(&o.stderr).contains("does not exist"),
            "{program}: {}",
            text(&o.stderr)
        );
    }
}

#[test]
fn a_leading_tilde_is_read_as_the_home_folder() {
    let t = T::new();
    let expanded = t.home.join("bin").join("footprints");
    let through_parent = t.home.join("bin").join("..").join("bin").join("footprints");
    // one file spelt three ways: through `~/`, in full and through `..`. Hooks `install` does not
    // manage still count, so the second and third sit there
    let group = |program: String, phase: &str| json!({ "hooks": [ { "type": "command", "command": format!("{program} hook {phase}") } ] });
    let body = json!({ "hooks": {
        "PreToolUse": [ with_command(want("claude-code", "PreToolUse"), "~/bin/footprints hook pre") ],
        "SessionStart": [ group(format!("\"{}\"", expanded.display()), "pre") ],
        "Stop": [ group(format!("\"{}\"", through_parent.display()), "post") ]
    } });
    let f = t.file(
        "s.json",
        serde_json::to_string_pretty(&body).unwrap().as_bytes(),
    );
    let o = yes(&t, "claude-code", &f);
    let err = text(&o.stderr);
    assert_eq!(
        err.matches(&format!("{} does not exist", expanded.display()))
            .count(),
        1,
        "{err}"
    );
    assert_eq!(err.matches("does not exist").count(), 1, "{err}");
    // with the file in the temporary home the warning goes
    fs::create_dir(t.home.join("bin")).unwrap();
    fs::write(&expanded, b"").unwrap();
    let o = yes(&t, "claude-code", &f);
    assert!(
        text(&o.stdout).contains("already holds"),
        "{}",
        text(&o.stdout)
    );
    assert!(
        !text(&o.stderr).contains("does not exist"),
        "{}",
        text(&o.stderr)
    );
}

#[test]
fn the_missing_program_warning_escapes_control_characters() {
    let t = T::new();
    let gone = t.work.join("gone\u{9b}31m\u{202e}x").join("footprints");
    let f = runs(&t, "s.json", &format!("\"{}\"", gone.display()));
    let o = yes(&t, "claude-code", &f);
    let err = text(&o.stderr);
    assert!(err.contains("gone\\u{9b}31m\\u{202e}x"), "{err}");
    assert!(
        !err.contains('\u{9b}') && !err.contains('\u{202e}'),
        "{err}"
    );
}

#[test]
fn a_program_path_through_a_file_counts_as_missing() {
    let t = T::new();
    let gone = t.file("plain", b"").join("footprints");
    let f = runs(&t, "s.json", &format!("\"{}\"", gone.display()));
    let o = yes(&t, "claude-code", &f);
    assert!(
        text(&o.stderr).contains(&format!("{} does not exist", gone.display())),
        "{}",
        text(&o.stderr)
    );
}

#[test]
fn uninstall_never_warns_about_a_missing_program() {
    let t = T::new();
    let gone = t.work.join("gone").join("footprints");
    let f = runs(&t, "s.json", &format!("\"{}\"", gone.display()));
    // the hooks that run it are the ones uninstall removes, so there is nothing to warn about
    for (extra, exit) in [
        (&["--uninstall"][..], 3),
        (&["--uninstall", "--yes"][..], 0),
    ] {
        let o = install(&t, "claude-code", &f, extra);
        assert_eq!(code(&o), exit, "{extra:?}: {}", text(&o.stderr));
        assert!(
            !text(&o.stderr).contains("does not exist"),
            "{extra:?}: {}",
            text(&o.stderr)
        );
    }
    assert_eq!(parse(&f), json!({}));
}
