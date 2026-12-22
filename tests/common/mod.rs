//! shared helpers: every test gets its own data directory and working directory in a temp
//! folder, so no test can read or change a real ledger.

#![allow(dead_code)]

use serde_json::Value;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

pub struct Env {
    pub home: tempfile::TempDir,
    pub work: tempfile::TempDir,
    /// stands in for the user's home and every per-user folder a child could fall back on
    pub user: tempfile::TempDir,
}

/// variables a developer's shell may set that would point a child at a real agent's settings
/// or change how output looks, so no test inherits them.
const SCRUBBED: [&str; 5] = [
    "CLAUDE_CONFIG_DIR",
    "CODEX_HOME",
    "GEMINI_CLI_HOME",
    "NO_COLOR",
    "CLICOLOR_FORCE",
];

/// points `c` at per-user folders inside `user` and removes every inherited variable that
/// could reach the real home, a real agent's settings or the real Trash. FOOTPRINTS_ variables
/// are removed too, so the caller sets the ones it needs afterwards.
pub fn isolate(c: &mut Command, user: &Path) {
    for (k, _) in std::env::vars_os() {
        if k.to_string_lossy()
            .to_ascii_uppercase()
            .starts_with("FOOTPRINTS_")
        {
            c.env_remove(&k);
        }
    }
    for k in SCRUBBED {
        c.env_remove(k);
    }
    c.env("HOME", user)
        .env("USERPROFILE", user)
        .env("LOCALAPPDATA", user.join("AppData").join("Local"))
        .env("APPDATA", user.join("AppData").join("Roaming"))
        .env("XDG_DATA_HOME", user.join(".local").join("share"))
        .env("XDG_CONFIG_HOME", user.join(".config"))
        .env("XDG_CACHE_HOME", user.join(".cache"))
        .env("FOOTPRINTS_TRASH_DIR", user.join("trash"));
}

impl Env {
    pub fn new() -> Self {
        Env {
            home: tempfile::tempdir().unwrap(),
            work: tempfile::tempdir().unwrap(),
            user: tempfile::tempdir().unwrap(),
        }
    }

    /// the working directory with symlinks resolved, matching the paths the ledger stores
    /// (on macOS the temp folder sits behind the /var to /private/var link)
    pub fn dir(&self) -> PathBuf {
        footprints::platform::canonical(self.work.path()).unwrap()
    }

    /// `rel` uses forward slashes; on Windows they become backslashes, as the ledger stores them
    pub fn path(&self, rel: &str) -> PathBuf {
        footprints::platform::normalise(&self.dir().join(rel))
    }

    pub fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_footprints"));
        isolate(&mut c, self.user.path());
        c.env("FOOTPRINTS_HOME", self.home.path())
            .env("NO_COLOR", "1")
            .current_dir(self.dir());
        c
    }

    pub fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    pub fn ok(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "footprints {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    pub fn with_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .cmd()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // a hook may exit before reading all of its input, which is not a test failure
        match child.stdin.take().unwrap().write_all(input.as_bytes()) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::BrokenPipe => {}
            Err(e) => panic!("writing the hook payload: {e}"),
        }
        child.wait_with_output().unwrap()
    }

    pub fn log(&self) -> Vec<Value> {
        let out = self.ok(&["log", "--all", "--json"]);
        serde_json::from_str::<Value>(&out)
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }

    /// the newest action of `kind` whose target is `path`
    pub fn find(&self, kind: &str, path: &Path) -> Value {
        let p = path.to_string_lossy();
        self.log()
            .into_iter()
            .rev()
            .find(|a| a["kind"] == kind && a["target"] == *p)
            .unwrap_or_else(|| panic!("no {kind} action for {p}"))
    }
}

pub fn id(a: &Value) -> String {
    a["id"].as_i64().unwrap().to_string()
}
