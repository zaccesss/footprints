//! `footprints budget` and the automatic check. Every test takes one process-wide lock, since
//! some hold the ledger lock or the budget lock in this process while a child runs. Every
//! command gets its own data folder, Trash folder and home folder, so nothing real is ever read
//! or pruned.

use footprints::budget::{self, Done};
use footprints::prune::Disposal;
use footprints::store::{Action, Kind, Status, Store};
use serde_json::{Value, json};
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;

static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());

fn serial() -> MutexGuard<'static, ()> {
    ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    footprints::store::now_ms()
}

/// bytes zstd cannot shrink, so each blob takes about `n` bytes on disk.
fn noise(seed: u64, n: usize) -> Vec<u8> {
    let mut x = seed
        .wrapping_mul(6364136223846793005)
        .wrapping_add(1442695040888963407);
    (0..n)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 24) as u8
        })
        .collect()
}

struct T {
    home: tempfile::TempDir,
    work: tempfile::TempDir,
    trash: tempfile::TempDir,
    user: tempfile::TempDir,
    seed: std::cell::Cell<u64>,
}

impl T {
    fn new() -> T {
        T {
            home: tempfile::tempdir().unwrap(),
            work: tempfile::tempdir().unwrap(),
            trash: tempfile::tempdir().unwrap(),
            user: tempfile::tempdir().unwrap(),
            seed: std::cell::Cell::new(1),
        }
    }

    fn home(&self) -> &Path {
        self.home.path()
    }

    fn cmd(&self) -> Command {
        let mut c = Command::new(env!("CARGO_BIN_EXE_footprints"));
        c.env("FOOTPRINTS_HOME", self.home())
            .env("FOOTPRINTS_TRASH_DIR", self.trash.path())
            .env("HOME", self.user.path())
            .env("USERPROFILE", self.user.path())
            .env("NO_COLOR", "1")
            .current_dir(footprints::platform::canonical(self.work.path()).unwrap());
        c
    }

    fn run(&self, args: &[&str]) -> Output {
        self.cmd().args(args).output().unwrap()
    }

    fn ok(&self, args: &[&str]) -> Output {
        let out = self.run(args);
        assert!(
            out.status.success(),
            "footprints {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        out
    }

    fn with_stdin(&self, args: &[&str], input: &str) -> Output {
        let mut child = self
            .cmd()
            .args(args)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let _ = child.stdin.take().unwrap().write_all(input.as_bytes());
        child.wait_with_output().unwrap()
    }

    fn store(&self) -> Store {
        Store::open(self.home()).unwrap()
    }

    /// a recorded file write `hours` old whose two file copies take about `bytes` together.
    fn write(&self, session: &str, hours: i64, bytes: usize) -> i64 {
        let store = self.store();
        let s = self.seed.get();
        self.seed.set(s + 2);
        let before = noise(s, bytes / 2);
        let after = noise(s + 1, bytes / 2);
        let mut a = Action::new(
            "demo",
            session,
            Kind::FileWrite,
            &format!("/demo/{session}"),
        );
        a.time_ms = now_ms() - hours * HOUR_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(&before).unwrap());
        a.pre_size = Some(before.len() as i64);
        a.post_hash = Some(store.blobs.put(&after).unwrap());
        a.post_size = Some(after.len() as i64);
        a.reversible = true;
        store.insert(&a).unwrap()
    }

    fn log(&self) -> Vec<Value> {
        let out = self.ok(&["log", "--all", "--json"]);
        serde_json::from_slice::<Value>(&out.stdout)
            .unwrap()
            .as_array()
            .unwrap()
            .clone()
    }

    /// the ids in the ledger, read in this process so no check runs.
    fn ids(&self) -> Vec<i64> {
        let store = self.store();
        let all = store.list(&footprints::store::Filter::default()).unwrap();
        all.iter().map(|a| a.id).collect()
    }

    fn archives(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(self.trash.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        v.sort();
        v
    }

    fn budget_file(&self) -> PathBuf {
        self.home().join("budget.json")
    }

    fn budget(&self) -> Value {
        serde_json::from_slice(&fs::read(self.budget_file()).unwrap()).unwrap()
    }

    fn put_budget(&self, v: &Value) {
        fs::write(self.budget_file(), serde_json::to_vec_pretty(v).unwrap()).unwrap();
    }

    /// sets a budget of `max` bytes with no check made yet.
    fn set_budget(&self, max: u64) {
        self.put_budget(&json!({ "max_bytes": max, "set_ms": now_ms() }));
    }

    /// moves the last check (or the import) back in time by `ms`.
    fn age(&self, field: &str, ms: i64) {
        let mut b = self.budget();
        let t = if field == "import_ms" {
            &mut b["import_ms"]
        } else {
            &mut b["last"]["time_ms"]
        };
        *t = json!(t.as_i64().unwrap() - ms);
        self.put_budget(&b);
    }

    fn size(&self) -> u64 {
        footprints::prune::data_size(self.home())
    }
}

fn stderr(o: &Output) -> String {
    String::from_utf8_lossy(&o.stderr).into_owned()
}

fn stdout(o: &Output) -> String {
    String::from_utf8_lossy(&o.stdout).into_owned()
}

/// three old sessions of about 300 KB each and one new one. The budget asks for about 450 KB
/// less, so the two oldest sessions go and the rest stay.
fn three_old_one_new(t: &T) -> (Vec<i64>, Vec<i64>) {
    let s1 = t.write("s1", 72, 300_000);
    let s2 = t.write("s2", 60, 300_000);
    let s3 = t.write("s3", 48, 300_000);
    let new = t.write("s4", 1, 300_000);
    t.set_budget(t.size() - 450_000);
    (vec![s1, s2], vec![s3, new])
}

#[test]
fn no_budget_prunes_nothing() {
    let _g = serial();
    let t = T::new();
    let a = t.write("s1", 72, 300_000);
    let out = t.ok(&["log", "--json"]);
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
    t.ok(&["recover"]);
    assert_eq!(t.ids(), [a]);
    assert!(!t.budget_file().exists());
    assert!(t.archives().is_empty());
}

#[test]
fn setting_a_budget_writes_a_private_file_and_prunes_nothing() {
    let _g = serial();
    let t = T::new();
    let a = t.write("s1", 72, 300_000);
    let b = t.write("s2", 1, 300_000);
    let out = t.ok(&["budget", "1KB"]);
    let text = stdout(&out);
    assert!(text.contains("Size budget set to 1.0 KB"), "{text}");
    assert!(
        text.contains("would prune 1 action(s) from 1 session(s), oldest actions first"),
        "{text}"
    );
    assert!(text.contains("below the"), "{text}");
    assert!(text.contains("Nothing was pruned now"), "{text}");
    assert_eq!(t.ids(), [a, b]);
    assert!(t.archives().is_empty());
    assert_eq!(t.budget()["max_bytes"], 1000);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(t.budget_file()).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }
    let json: Value = serde_json::from_slice(&t.ok(&["budget", "1KB", "--json"]).stdout).unwrap();
    assert_eq!(json["next_check"]["actions"], 1);
    // zero is a usage error that points at off
    let zero = t.run(&["budget", "0"]);
    assert_eq!(zero.status.code(), Some(2));
    assert!(stderr(&zero).contains("budget off"), "{}", stderr(&zero));
    assert_eq!(t.budget()["max_bytes"], 1000);
}

#[test]
fn over_budget_prunes_the_oldest_actions_after_log() {
    let _g = serial();
    let t = T::new();
    let (gone, kept) = three_old_one_new(&t);
    let out = t.ok(&["log", "--all", "--json"]);
    // stdout is still exactly the log, read before the check ran
    let log: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(log.as_array().unwrap().len(), 4);
    let err = stderr(&out);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(
        err.contains("pruned 2 action(s) from 2 session(s), oldest actions first"),
        "{err}"
    );
    assert_eq!(t.archives().len(), 1);
    assert_eq!(t.ids(), kept);
    let b = t.budget();
    assert_eq!(b["last"]["done"], "pruned");
    assert_eq!(b["last"]["actions"], 2);
    let shown = stdout(&t.ok(&["budget"]));
    assert!(
        shown.contains("pruned 2 action(s) from 2 session(s)"),
        "{shown}"
    );
    assert!(shown.contains("footprints-pruned-"), "{shown}");
    let _ = gone;
}

#[test]
fn nothing_under_a_day_old_is_pruned_and_the_check_runs_once_a_day() {
    let _g = serial();
    let t = T::new();
    let young = t.write("s1", 23, 300_000);
    t.set_budget(1000);
    let out = t.ok(&["log"]);
    assert!(
        stderr(&out).contains("nothing was pruned: no action finished more than 24 hours ago"),
        "{}",
        stderr(&out)
    );
    assert_eq!(t.ids(), [young]);
    assert_eq!(t.budget()["last"]["done"], "nothing");
    let old = t.write("s0", 48, 300_000);
    // checked under a day ago, so nothing happens and nothing is printed
    let out = t.ok(&["log"]);
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
    assert_eq!(t.ids(), [young, old]);
    t.age("last", 23 * HOUR_MS);
    t.ok(&["log"]);
    assert_eq!(t.ids(), [young, old]);
    t.age("last", 2 * HOUR_MS);
    t.ok(&["log"]);
    assert_eq!(t.ids(), [young]);
}

#[test]
fn a_last_check_in_the_future_counts_as_due() {
    let _g = serial();
    let t = T::new();
    let old = t.write("s0", 48, 300_000);
    t.set_budget(1000);
    t.ok(&["budget"]);
    let mut b = t.budget();
    b["last"] = json!({ "time_ms": now_ms() + 5 * DAY_MS, "done": "within", "size_before": 0 });
    t.put_budget(&b);
    t.ok(&["log"]);
    assert!(!t.ids().contains(&old));
}

#[test]
fn a_busy_ledger_is_skipped_and_retried_after_an_hour() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let before = t.ids();
    let held = t.store();
    let out = t.ok(&["log"]);
    drop(held);
    assert!(stderr(&out).is_empty(), "{}", stderr(&out));
    assert_eq!(t.ids(), before);
    assert_eq!(t.budget()["last"]["done"], "skipped");
    let shown = stdout(&t.ok(&["budget"]));
    assert!(shown.contains("skipped: ledger in use"), "{shown}");
    // not again within the hour
    t.ok(&["log"]);
    assert_eq!(t.ids(), before);
    t.age("last", HOUR_MS);
    t.ok(&["log"]);
    assert_eq!(t.ids(), kept);
}

#[test]
fn run_keeps_the_child_exit_status() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let out = t.run(&["run", "--session", "r1", "--", "sh", "-c", "exit 7"]);
    assert_eq!(out.status.code(), Some(7), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("pruned 2 action(s)"),
        "{}",
        stderr(&out)
    );
    let ids = t.ids();
    // the run's own command was recorded before the check and is kept
    assert_eq!(&ids[..2], &kept[..]);
    assert_eq!(ids.len(), 3);
    let log = t.log();
    assert_eq!(log[2]["session"], "r1");
    assert_eq!(t.archives().len(), 1);
}

#[cfg(unix)]
#[test]
fn run_keeps_a_signal_exit_status() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let out = t.run(&["run", "--", "sh", "-c", "kill -9 $$"]);
    assert_eq!(out.status.code(), Some(128 + 9), "{}", stderr(&out));
    assert!(
        stderr(&out).contains("pruned 2 action(s)"),
        "{}",
        stderr(&out)
    );
    assert_eq!(&t.ids()[..2], &kept[..]);
}

fn hook_payload(t: &T, event: &str, n: u32) -> String {
    let dir = footprints::platform::canonical(t.work.path()).unwrap();
    json!({
        "session_id": "sess-hook",
        "transcript_path": "/nowhere/transcript.jsonl",
        "cwd": dir,
        "hook_event_name": event,
        "tool_name": "Write",
        "tool_input": { "file_path": dir.join(format!("f{n}.txt")), "content": "x\n" },
        "tool_use_id": format!("tu_{n}"),
    })
    .to_string()
}

#[test]
fn hooks_never_apply_the_budget_and_their_output_is_unchanged() {
    let _g = serial();
    let t = T::new();
    let a = t.write("s1", 72, 300_000);
    let dir = footprints::platform::canonical(t.work.path()).unwrap();
    let pre = t.with_stdin(&["hook", "pre"], &hook_payload(&t, "PreToolUse", 1));
    fs::write(dir.join("f1.txt"), "x\n").unwrap();
    let without = (
        pre,
        t.with_stdin(&["hook", "post"], &hook_payload(&t, "PostToolUse", 1)),
    );
    t.set_budget(1000);
    let file = fs::read(t.budget_file()).unwrap();
    let pre = t.with_stdin(&["hook", "pre"], &hook_payload(&t, "PreToolUse", 2));
    fs::write(dir.join("f2.txt"), "x\n").unwrap();
    let with = (
        pre,
        t.with_stdin(&["hook", "post"], &hook_payload(&t, "PostToolUse", 2)),
    );
    for (w, o) in [(&with.0, &without.0), (&with.1, &without.1)] {
        assert_eq!(w.status.code(), o.status.code());
        assert_eq!(w.stdout, o.stdout);
        assert_eq!(w.stderr, o.stderr, "{}", String::from_utf8_lossy(&w.stderr));
    }
    assert!(t.ids().contains(&a));
    assert_eq!(t.ids().len(), 3);
    assert_eq!(fs::read(t.budget_file()).unwrap(), file);
    assert!(t.archives().is_empty());
}

#[test]
fn mcp_offers_no_budget_and_never_runs_the_check() {
    let _g = serial();
    let t = T::new();
    let a = t.write("s1", 72, 300_000);
    t.set_budget(1000);
    let file = fs::read(t.budget_file()).unwrap();
    let input: String = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "footprints_budget", "arguments": { "size": "1KB" } } }),
    ]
    .iter()
    .map(|m| format!("{m}\n"))
    .collect();
    let out = t.with_stdin(&["mcp"], &input);
    let text = stdout(&out);
    let list: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
    let names: Vec<&str> = list["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|x| x["name"].as_str().unwrap())
        .collect();
    assert!(!names.iter().any(|n| n.contains("budget")), "{names:?}");
    assert!(!text.to_lowercase().contains("pruned"), "{text}");
    assert_eq!(t.ids(), [a]);
    assert_eq!(fs::read(t.budget_file()).unwrap(), file);
}

#[test]
fn budget_off_stops_it() {
    let _g = serial();
    let t = T::new();
    let a = t.write("s1", 72, 300_000);
    t.ok(&["budget", "1KB"]);
    let out = stdout(&t.ok(&["budget", "off"]));
    assert!(out.contains("turned off"), "{out}");
    assert!(!t.budget_file().exists());
    t.ok(&["log"]);
    assert_eq!(t.ids(), [a]);
    assert!(!t.budget_file().exists());
    let again: Value = serde_json::from_slice(&t.ok(&["budget", "off", "--json"]).stdout).unwrap();
    assert_eq!(again["removed"], false);
    let shown: Value = serde_json::from_slice(&t.ok(&["budget", "--json"]).stdout).unwrap();
    assert_eq!(shown["budget"], Value::Null);
}

#[test]
fn an_import_restores_the_archive_and_is_held_back_for_a_day() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let original = t.log();
    t.ok(&["log"]);
    assert_eq!(t.ids(), kept);
    let archive = t.archives().remove(0);
    // due again and over the budget, yet import itself never runs a check
    t.age("last", 2 * DAY_MS);
    let last = t.budget()["last"].clone();
    let out = t.ok(&["import", archive.to_str().unwrap()]);
    let err = stderr(&out);
    assert!(err.contains("size budget of"), "{err}");
    assert!(err.contains("budget off"), "{err}");
    assert_eq!(err.lines().count(), 1, "{err}");
    assert_eq!(t.log(), original, "every id and field comes back");
    assert_eq!(t.budget()["last"], last);
    assert!(t.budget()["import_ms"].is_i64());
    // held back after the import
    t.ok(&["log"]);
    assert_eq!(t.log(), original);
    let shown = stdout(&t.ok(&["budget"]));
    assert!(shown.contains("held back until"), "{shown}");
    assert!(shown.contains("after an import"), "{shown}");
    // and may be pruned once the day is over
    t.age("import_ms", DAY_MS);
    t.ok(&["log"]);
    assert_eq!(t.ids(), kept);
}

#[test]
fn import_with_json_keeps_stdout_valid() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    t.ok(&["log"]);
    assert_eq!(t.ids(), kept);
    let archive = t.archives().remove(0);
    let out = t.ok(&["import", archive.to_str().unwrap(), "--json"]);
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    assert_eq!(v["actions"], 2);
}

#[test]
fn a_failed_command_runs_no_check_but_recover_does() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let before = t.ids();
    let out = t.run(&["show", "999"]);
    assert!(!out.status.success());
    assert_eq!(t.ids(), before);
    assert!(t.budget().get("last").is_none());
    t.ok(&["recover"]);
    assert_eq!(t.ids(), kept);
    assert_eq!(t.budget()["last"]["done"], "pruned");
}

#[test]
fn a_trash_dir_that_is_a_file_gives_one_warning_and_changes_nothing() {
    let _g = serial();
    let t = T::new();
    let (_, _) = three_old_one_new(&t);
    let before = t.ids();
    let file = t.trash.path().join("file");
    fs::write(&file, "x").unwrap();
    let out = t
        .cmd()
        .args(["log"])
        .env("FOOTPRINTS_TRASH_DIR", &file)
        .output()
        .unwrap();
    assert!(out.status.success());
    let err = stderr(&out);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with("footprints: warning:"), "{err}");
    assert_eq!(t.ids(), before);
    assert!(!t.home().join("pruning").exists());
    let shown = stdout(&t.ok(&["budget"]));
    assert!(shown.contains("skipped: failed"), "{shown}");
}

#[test]
fn a_corrupt_budget_file_warns_every_time_and_is_left_alone() {
    let _g = serial();
    let t = T::new();
    let a = t.write("s1", 72, 300_000);
    fs::write(t.budget_file(), "{ not json").unwrap();
    for _ in 0..2 {
        let out = t.ok(&["log", "--json"]);
        let err = stderr(&out);
        assert_eq!(err.lines().count(), 1, "{err}");
        assert!(err.contains("footprints budget <size>"), "{err}");
        assert!(err.contains("footprints budget off"), "{err}");
        serde_json::from_slice::<Value>(&out.stdout).unwrap();
    }
    assert_eq!(fs::read(t.budget_file()).unwrap(), b"{ not json");
    assert_eq!(t.ids(), [a]);
    // off still removes it
    t.ok(&["budget", "off"]);
    assert!(!t.budget_file().exists());
}

#[test]
fn a_pending_action_under_ten_minutes_old_holds_the_check_back() {
    let _g = serial();
    let t = T::new();
    let (_, _) = three_old_one_new(&t);
    {
        let store = t.store();
        let mut p = Action::new("demo", "live", Kind::FileWrite, "/demo/live");
        p.status = Status::Pending;
        p.time_ms = now_ms() - 60_000;
        store.insert(&p).unwrap();
    }
    let before = t.ids();
    t.ok(&["log"]);
    assert_eq!(t.ids(), before);
    let b = t.budget();
    assert_eq!(b["last"]["done"], "skipped");
    assert!(
        b["last"]["reason"].as_str().unwrap().contains("10 minutes"),
        "{b}"
    );
}

#[test]
fn a_trash_dir_inside_the_data_folder_prunes_nothing_and_says_why() {
    let _g = serial();
    let t = T::new();
    let (_, _) = three_old_one_new(&t);
    let before = t.ids();
    let inside = t.home().join("trash");
    let out = t
        .cmd()
        .args(["log"])
        .env("FOOTPRINTS_TRASH_DIR", &inside)
        .output()
        .unwrap();
    let err = stderr(&out);
    assert!(err.contains("inside the data folder"), "{err}");
    assert_eq!(t.ids(), before);
    assert!(!inside.exists());
    assert_eq!(t.budget()["last"]["done"], "nothing");
}

#[test]
fn an_empty_ledger_over_a_tiny_budget_says_so() {
    let _g = serial();
    let t = T::new();
    let set = stdout(&t.ok(&["budget", "1KB"]));
    assert!(set.contains("below the"), "{set}");
    assert!(set.contains("empty ledger"), "{set}");
    let out = t.ok(&["log"]);
    assert!(
        stderr(&out).contains("the ledger has no actions"),
        "{}",
        stderr(&out)
    );
    assert_eq!(t.budget()["last"]["done"], "nothing");
}

#[test]
fn a_budget_reason_is_printed_escaped() {
    let _g = serial();
    let t = T::new();
    t.put_budget(&json!({
        "max_bytes": 1000,
        "set_ms": now_ms(),
        "last": { "time_ms": now_ms(), "done": "skipped", "size_before": 0,
                  "reason": "evil\u{1b}[2J\nline" },
    }));
    let out = stdout(&t.ok(&["budget"]));
    assert!(!out.contains('\u{1b}'), "{out:?}");
    assert!(out.contains("evil\\x1b[2J"), "{out:?}");
}

// the racing cases call the check in this process, with a seam between reading the budget and
// saving the outcome

fn folder(t: &T) -> Disposal {
    Disposal::Folder(t.trash.path().to_path_buf())
}

#[test]
fn a_budget_turned_off_during_a_check_stays_off() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let file = t.budget_file();
    let home = t.home().to_path_buf();
    let lines = budget::auto_check_lines(t.home(), || {
        budget::check_with(&home, now_ms(), &folder(&t), &mut || {
            fs::remove_file(&file).unwrap();
        })
    });
    assert!(!file.exists());
    assert_eq!(t.ids(), kept);
    // the prune still happened, so it is still reported
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].contains("pruned 2 action(s)"), "{lines:?}");
}

#[test]
fn a_budget_changed_during_a_check_keeps_its_new_value() {
    let _g = serial();
    let t = T::new();
    let (_, _) = three_old_one_new(&t);
    let raised = json!({ "max_bytes": 50_000_000_000u64, "set_ms": now_ms() + 1 });
    let ran = budget::check_with(t.home(), now_ms(), &folder(&t), &mut || {
        t.put_budget(&raised);
    })
    .unwrap()
    .unwrap();
    assert!(!ran.saved);
    assert_eq!(ran.check.done, Done::Pruned);
    assert_eq!(t.budget(), raised);
}

#[test]
fn a_newer_pruned_record_survives_a_racing_skip() {
    let _g = serial();
    let t = T::new();
    let (_, _) = three_old_one_new(&t);
    let before = t.ids();
    let held = t.store();
    let mut b = t.budget();
    let saved = budget::check_with(t.home(), now_ms(), &folder(&t), &mut || {
        b["last"] = json!({
            "time_ms": now_ms(), "done": "pruned", "size_before": 9, "size_after": 1,
            "actions": 2, "sessions": 2, "archive": "footprints-pruned-2026-01-01-1",
        });
        t.put_budget(&b);
    })
    .unwrap();
    drop(held);
    assert!(saved.is_none(), "the skip was neither saved nor reported");
    let last = &t.budget()["last"];
    assert_eq!(last["done"], "pruned");
    assert_eq!(last["archive"], "footprints-pruned-2026-01-01-1");
    assert_eq!(t.ids(), before);
}

#[test]
fn a_check_without_a_race_saves_its_outcome() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let ran = budget::check_with(t.home(), now_ms(), &folder(&t), &mut || {})
        .unwrap()
        .unwrap();
    assert!(ran.saved);
    assert_eq!(ran.check.done, Done::Pruned);
    assert_eq!(t.budget()["last"]["done"], "pruned");
    assert_eq!(t.ids(), kept);
}

#[test]
fn a_prune_wins_over_a_skip_saved_first() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let mut b = t.budget();
    let ran = budget::check_with(t.home(), now_ms(), &folder(&t), &mut || {
        b["last"] = json!({ "time_ms": now_ms(), "done": "skipped", "size_before": 1,
                            "reason": "ledger in use" });
        t.put_budget(&b);
    })
    .unwrap()
    .unwrap();
    assert!(ran.saved);
    assert_eq!(t.ids(), kept);
    assert_eq!(t.archives().len(), 1);
    let last = &t.budget()["last"];
    assert_eq!(last["done"], "pruned");
    assert_eq!(
        last["archive"].as_str().map(PathBuf::from),
        Some(t.archives()[0].clone())
    );
}

#[test]
fn a_prune_wins_over_a_later_check_saved_first() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let home = t.home().to_path_buf();
    let mut inner = None;
    let ran = budget::check_with(t.home(), now_ms(), &folder(&t), &mut || {
        inner = Some(budget::check_with(&home, now_ms() + 1, &folder(&t), &mut || {}).unwrap());
    })
    .unwrap()
    .unwrap();
    let inner = inner.unwrap().unwrap();
    assert_eq!(inner.check.done, Done::Within);
    assert!(ran.saved);
    assert_eq!(t.ids(), kept);
    assert_eq!(t.budget()["last"]["done"], "pruned");
    assert_eq!(t.archives().len(), 1);
}

#[test]
fn a_zero_budget_in_the_file_is_unreadable() {
    let _g = serial();
    let t = T::new();
    let a = t.write("s1", 72, 300_000);
    let body = br#"{"max_bytes":0,"set_ms":1}"#;
    fs::write(t.budget_file(), body).unwrap();
    let out = t.ok(&["log"]);
    let err = stderr(&out);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.contains("cannot be read"), "{err}");
    assert!(err.contains("footprints budget off"), "{err}");
    assert_eq!(t.ids(), [a]);
    assert_eq!(fs::read(t.budget_file()).unwrap(), body);
    assert!(t.archives().is_empty());
}

#[test]
fn an_import_note_keeps_an_off_budget_off() {
    let _g = serial();
    let t = T::new();
    t.set_budget(1000);
    let file = t.budget_file();
    let line = budget::note_import_with(t.home(), now_ms(), &mut || {
        fs::remove_file(&file).unwrap();
    });
    assert!(line.is_none(), "{line:?}");
    assert!(!file.exists());
}

#[test]
fn an_import_note_keeps_a_record_saved_meanwhile() {
    let _g = serial();
    let t = T::new();
    t.set_budget(1000);
    let now = now_ms();
    let mut b = t.budget();
    let line = budget::note_import_with(t.home(), now, &mut || {
        b["last"] = json!({ "time_ms": now, "done": "pruned", "size_before": 9,
                            "archive": "footprints-pruned-2026-01-01-1" });
        t.put_budget(&b);
    })
    .unwrap();
    assert!(line.contains("still set"), "{line}");
    let after = t.budget();
    assert_eq!(after["import_ms"], now);
    assert_eq!(after["last"]["archive"], "footprints-pruned-2026-01-01-1");
}

#[test]
fn a_panic_in_the_check_is_one_warning() {
    let _g = serial();
    let t = T::new();
    let lines = budget::auto_check_lines(t.home(), || panic!("boom"));
    // reaching this line means the panic did not unwind out of the check
    assert_eq!(lines.len(), 1, "{lines:?}");
    assert!(lines[0].starts_with("footprints: warning:"), "{lines:?}");
    assert!(lines[0].contains("internal panic"), "{lines:?}");
}

#[test]
fn a_budget_file_that_is_a_folder_is_left_alone_with_the_fix_that_works() {
    let _g = serial();
    let t = T::new();
    let a = t.write("s1", 72, 300_000);
    fs::create_dir(t.budget_file()).unwrap();
    let out = t.ok(&["log"]);
    let err = stderr(&out);
    assert_eq!(err.lines().count(), 1, "{err}");
    assert!(err.starts_with("footprints: warning:"), "{err}");
    // the warning names the one fix that works, not the two commands that refuse a folder
    assert!(err.contains("is a folder"), "{err}");
    assert!(err.contains("Remove that folder yourself"), "{err}");
    assert!(!err.contains("footprints budget off"), "{err}");
    for args in [&["budget", "off"][..], &["budget", "5MB"][..]] {
        let r = t.run(args);
        assert_eq!(r.status.code(), Some(3), "{args:?}: {}", stderr(&r));
        let e = stderr(&r);
        assert!(e.contains("is a folder"), "{e}");
        assert!(e.contains("budget.json"), "{e}");
    }
    let shown = t.run(&["budget"]);
    assert_eq!(shown.status.code(), Some(1));
    assert!(
        stderr(&shown).contains("Remove that folder yourself"),
        "{}",
        stderr(&shown)
    );
    assert!(t.budget_file().is_dir());
    assert_eq!(t.ids(), [a]);
}

#[test]
fn an_unreadable_budget_names_its_path_once() {
    let _g = serial();
    let t = T::new();
    fs::write(t.budget_file(), br#"{"max_bytes":0,"set_ms":1}"#).unwrap();
    let out = t.run(&["budget"]);
    assert_eq!(out.status.code(), Some(1));
    let err = stderr(&out);
    let p = t.budget_file().display().to_string();
    assert_eq!(err.matches(&p).count(), 1, "{err}");
    assert!(err.contains("max_bytes is 0"), "{err}");
    assert!(err.contains("footprints budget off"), "{err}");
}

#[test]
fn budget_off_without_a_data_folder_creates_nothing() {
    let _g = serial();
    let t = T::new();
    let missing = t.home().join("not-yet");
    let out = t
        .cmd()
        .args(["budget", "off"])
        .env("FOOTPRINTS_HOME", &missing)
        .output()
        .unwrap();
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(stdout(&out).contains("No size budget was set"));
    assert!(!missing.exists());
}

#[test]
fn a_prune_whose_record_cannot_be_saved_is_still_reported_in_full() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let file = t.budget_file();
    let home = t.home().to_path_buf();
    let lines = budget::auto_check_lines(t.home(), || {
        budget::check_with(&home, now_ms(), &folder(&t), &mut || {
            fs::write(&file, b"{ broken").unwrap();
        })
    });
    assert_eq!(t.ids(), kept);
    let archive = t.archives().remove(0);
    assert_eq!(lines.len(), 2, "{lines:?}");
    let report = &lines[0];
    assert!(report.starts_with("footprints: size budget "), "{report}");
    assert!(
        report.contains("pruned 2 action(s) from 2 session(s), oldest actions first"),
        "{report}"
    );
    assert!(report.contains(&archive.display().to_string()), "{report}");
    assert!(
        report.contains("`footprints import` restores it"),
        "{report}"
    );
    assert!(
        lines[1].starts_with("footprints: warning: could not record the size budget check"),
        "{lines:?}"
    );
    assert_eq!(fs::read(&file).unwrap(), b"{ broken");
}

#[test]
fn an_older_prune_never_replaces_a_newer_prunes_record() {
    let _g = serial();
    let t = T::new();
    let (_, _) = three_old_one_new(&t);
    let home = t.home().to_path_buf();
    let mut inner = None;
    let ran = budget::check_with(t.home(), now_ms(), &folder(&t), &mut || {
        // more old work arrives, so a check that starts later finds the folder over again,
        // prunes too and saves its record first
        t.write("late1", 80, 300_000);
        t.write("late2", 80, 300_000);
        inner = Some(
            budget::check_with(&home, now_ms() + 1, &folder(&t), &mut || {})
                .unwrap()
                .unwrap(),
        );
    })
    .unwrap()
    .unwrap();
    let inner = inner.unwrap();
    assert_eq!(inner.check.done, Done::Pruned);
    assert!(inner.saved);
    // the older prune is still returned, so its own command reports it
    assert_eq!(ran.check.done, Done::Pruned);
    assert!(
        !ran.saved,
        "the older prune replaced the newer one's record"
    );
    assert_eq!(t.archives().len(), 2);
    assert_ne!(inner.check.archive, ran.check.archive);
    let last = t.budget()["last"].clone();
    assert_eq!(last["archive"].as_str(), inner.check.archive.as_deref());
    assert_eq!(last["time_ms"], inner.check.time_ms);
}

#[test]
fn a_newer_prune_replaces_an_older_prunes_record() {
    let _g = serial();
    let t = T::new();
    let (_, kept) = three_old_one_new(&t);
    let now = now_ms();
    let mut b = t.budget();
    let ran = budget::check_with(t.home(), now, &folder(&t), &mut || {
        // a check that started an hour earlier saves its prune only now
        b["last"] = json!({
            "time_ms": now - HOUR_MS, "done": "pruned", "size_before": 9, "size_after": 1,
            "actions": 1, "sessions": 1, "archive": "footprints-pruned-older",
        });
        t.put_budget(&b);
    })
    .unwrap()
    .unwrap();
    assert!(ran.saved);
    assert_eq!(t.ids(), kept);
    let last = &t.budget()["last"];
    assert_eq!(last["time_ms"], now);
    assert_eq!(
        last["archive"].as_str().map(PathBuf::from),
        Some(t.archives()[0].clone())
    );
}

// every change to budget.json holds locks/budget.lock from its read to its write

/// takes `locks/budget.lock` the way footprints does, until the file is dropped.
fn hold_budget_lock(home: &Path) -> fs::File {
    let dir = home.join("locks");
    fs::create_dir_all(&dir).unwrap();
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("budget.lock"))
        .unwrap();
    f.lock().unwrap();
    f
}

/// waits up to a minute for a child, so a deadlock fails the test instead of hanging it. A
/// minute is far more than any of these commands takes, even on a loaded machine.
fn finish(mut child: Child, what: &str) -> Output {
    let deadline = Instant::now() + Duration::from_secs(60);
    while child.try_wait().unwrap().is_none() {
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("{what} did not finish within a minute");
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    child.wait_with_output().unwrap()
}

/// starts `footprints <args>` in a fresh folder set up by `prepare` while this test holds the
/// budget lock. It checks after a pause that budget.json is unchanged and the command still
/// waits, then lets the lock go and returns the folder and the output. The same command first
/// runs once in a second folder set up the same way. The pause is five times as long as that
/// run took, from half a second up to five seconds, so a command that skips the lock is caught
/// on a busy machine too. A slow machine only means the command got less far in the pause, so
/// it can never fail this on time alone.
fn waits_for_the_budget_lock(prepare: &dyn Fn(&T), args: &[&str]) -> (T, Output) {
    let warm = T::new();
    prepare(&warm);
    let start = Instant::now();
    warm.ok(args);
    let pause = (start.elapsed() * 5).clamp(Duration::from_millis(500), Duration::from_secs(5));
    let t = T::new();
    prepare(&t);
    let before = fs::read(t.budget_file()).ok();
    let held = hold_budget_lock(t.home());
    let mut child = t
        .cmd()
        .args(args)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    std::thread::sleep(pause);
    assert_eq!(
        fs::read(t.budget_file()).ok(),
        before,
        "footprints {args:?} changed budget.json while the lock was held"
    );
    assert!(
        child.try_wait().unwrap().is_none(),
        "footprints {args:?} finished while the lock was held"
    );
    drop(held);
    let out = finish(child, &format!("footprints {args:?}"));
    (t, out)
}

/// an archive of one small old action, made by a real `prune --yes` in `src`.
fn small_archive(src: &T) -> PathBuf {
    src.write("a1", 72, 2_000);
    src.ok(&["prune", "--all", "--yes"]);
    src.archives().remove(0)
}

#[test]
fn budget_off_waits_for_the_budget_lock() {
    let _g = serial();
    let (t, out) = waits_for_the_budget_lock(&|t| t.set_budget(1000), &["budget", "off"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(!t.budget_file().exists());
}

#[test]
fn a_new_budget_waits_for_the_budget_lock() {
    let _g = serial();
    let (t, out) = waits_for_the_budget_lock(&|t| t.set_budget(1000), &["budget", "5MB"]);
    assert!(out.status.success(), "{}", stderr(&out));
    assert_eq!(t.budget()["max_bytes"], 5_000_000);
}

#[test]
fn an_import_note_waits_for_the_budget_lock() {
    let _g = serial();
    let src = T::new();
    let archive = small_archive(&src);
    let (t, out) = waits_for_the_budget_lock(
        &|t| t.set_budget(10_000_000_000),
        &["import", archive.to_str().unwrap()],
    );
    assert!(out.status.success(), "{}", stderr(&out));
    assert!(t.budget()["import_ms"].is_i64(), "{}", t.budget());
    assert_eq!(t.ids().len(), 1);
}

#[test]
fn a_check_record_waits_for_the_budget_lock() {
    let _g = serial();
    let t = T::new();
    t.set_budget(10_000_000_000);
    let before = fs::read(t.budget_file()).unwrap();
    let held = hold_budget_lock(t.home());
    let home = t.home().to_path_buf();
    let trash = t.trash.path().to_path_buf();
    let worker = std::thread::spawn(move || {
        budget::check_with(&home, now_ms(), &Disposal::Folder(trash), &mut || {})
    });
    std::thread::sleep(Duration::from_millis(500));
    assert_eq!(
        fs::read(t.budget_file()).unwrap(),
        before,
        "the check recorded its outcome while the lock was held"
    );
    assert!(
        !worker.is_finished(),
        "the check finished while the lock was held"
    );
    drop(held);
    let deadline = Instant::now() + Duration::from_secs(60);
    while !worker.is_finished() {
        assert!(
            Instant::now() < deadline,
            "the check did not finish within a minute"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
    let ran = worker.join().unwrap().unwrap().unwrap();
    assert!(ran.saved);
    assert_eq!(t.budget()["last"]["done"], "within");
}

/// the reviewer's two-process race. For each round a second footprints process is started
/// while this test holds the budget lock. It waits at the lock until a check's seam lets it go,
/// just before the check re-reads budget.json, so the two change the file at the same moment
/// in either order. The check finds the folder within the budget and records that. Returns,
/// for each round, whether the check saved its outcome and budget.json as the round left it
/// (null when it is gone).
fn race(rounds: usize, settle_ms: u64, args: &dyn Fn(&T) -> Vec<String>) -> Vec<Value> {
    let mut finals = Vec::new();
    for _ in 0..rounds {
        let t = T::new();
        t.set_budget(10_000_000_000);
        let held = hold_budget_lock(t.home());
        let a = args(&t);
        let child = t
            .cmd()
            .args(&a)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        // time for the child to reach the lock; a slower start only moves where the race lands
        std::thread::sleep(Duration::from_millis(settle_ms));
        let mut held = Some(held);
        let ran = budget::check_with(t.home(), now_ms(), &folder(&t), &mut || drop(held.take()));
        drop(held);
        let out = finish(child, &format!("footprints {a:?}"));
        assert!(out.status.success(), "{}", stderr(&out));
        // when the other process went first the check finds its change and records nothing
        let saved = ran.unwrap().is_some_and(|r| r.saved);
        let file = fs::read(t.budget_file())
            .ok()
            .map(|b| serde_json::from_slice::<Value>(&b).unwrap())
            .unwrap_or(Value::Null);
        finals.push(json!({ "check_saved": saved, "file": file }));
    }
    let first = finals.iter().filter(|r| r["check_saved"] == true).count();
    eprintln!("the check saved its outcome in {first} of {rounds} rounds");
    finals
}

#[test]
fn a_budget_turned_off_by_another_process_is_never_brought_back() {
    let _g = serial();
    let r = race(40, 60, &|_| vec!["budget".into(), "off".into()]);
    let back = r.iter().filter(|f| !f["file"].is_null()).count();
    assert_eq!(
        back,
        0,
        "the budget came back in {back} of {} rounds",
        r.len()
    );
}

#[test]
fn a_budget_changed_by_another_process_is_never_reverted() {
    let _g = serial();
    let r = race(40, 100, &|_| vec!["budget".into(), "999999999999".into()]);
    let reverted = r
        .iter()
        .filter(|f| f["file"]["max_bytes"] != 999_999_999_999u64)
        .count();
    assert_eq!(
        reverted,
        0,
        "the new budget was reverted in {reverted} of {} rounds",
        r.len()
    );
}

#[test]
fn an_import_noted_by_another_process_keeps_both_records() {
    let _g = serial();
    let src = T::new();
    let archive = small_archive(&src);
    let path = archive.to_str().unwrap().to_string();
    let r = race(40, 250, &|_| vec!["import".into(), path.clone()]);
    let lost_import = r
        .iter()
        .filter(|f| !f["file"]["import_ms"].is_i64())
        .count();
    let lost_check = r
        .iter()
        .filter(|f| f["file"]["last"]["done"] != "within")
        .count();
    assert_eq!(
        (lost_import, lost_check),
        (0, 0),
        "of {} rounds the import note was lost in {lost_import} and the check's record in \
         {lost_check}",
        r.len()
    );
}
