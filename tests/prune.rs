//! `footprints prune` and `footprints import`. Every test uses its own data directory and sends
//! archives to a folder named by FOOTPRINTS_TRASH_DIR, so the real Trash is never touched.

mod common;

use common::Env;
use footprints::store::{Action, Kind, Status, Store};
use serde_json::{Value, json};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Output;

const DAY_MS: i64 = 24 * 60 * 60 * 1000;

/// tests here hold a `Store` (and so the ledger lock) while other tests spawn footprints. A
/// child briefly holds a copy of that lock between fork and exec, which made `prune --yes`
/// refuse at random, so the tests in this file run one at a time.
static SERIAL: std::sync::Mutex<()> = std::sync::Mutex::new(());

fn serial() -> std::sync::MutexGuard<'static, ()> {
    SERIAL.lock().unwrap_or_else(|e| e.into_inner())
}

fn now_ms() -> i64 {
    footprints::store::now_ms()
}

struct Ledger {
    env: Env,
    trash: tempfile::TempDir,
}

impl Ledger {
    fn new() -> Self {
        Ledger {
            env: Env::new(),
            trash: tempfile::tempdir().unwrap(),
        }
    }

    fn home(&self) -> &Path {
        self.env.home.path()
    }

    fn store(&self) -> Store {
        Store::open(self.home()).unwrap()
    }

    /// a recorded file write with its own pre-image and post-image, `days` days old.
    fn write(&self, session: &str, agent: &str, days: i64, before: &[u8], after: &[u8]) -> i64 {
        let store = self.store();
        let mut a = Action::new(agent, session, Kind::FileWrite, &format!("/demo/{session}"));
        a.time_ms = now_ms() - days * DAY_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(before).unwrap());
        a.pre_size = Some(before.len() as i64);
        a.post_hash = Some(store.blobs.put(after).unwrap());
        a.post_size = Some(after.len() as i64);
        a.reversible = true;
        store.insert(&a).unwrap()
    }

    fn prune(&self, args: &[&str]) -> Output {
        let mut c = self.env.cmd();
        c.arg("prune")
            .args(args)
            .env("FOOTPRINTS_TRASH_DIR", self.trash.path());
        c.output().unwrap()
    }

    fn prune_ok(&self, args: &[&str]) -> String {
        let out = self.prune(args);
        assert!(
            out.status.success(),
            "prune {args:?} failed: {}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        String::from_utf8(out.stdout).unwrap()
    }

    fn ids(&self) -> Vec<i64> {
        self.env
            .log()
            .iter()
            .map(|a| a["id"].as_i64().unwrap())
            .collect()
    }

    fn archives(&self) -> Vec<PathBuf> {
        let mut v: Vec<PathBuf> = fs::read_dir(self.trash.path())
            .unwrap()
            .map(|e| e.unwrap().path())
            .collect();
        v.sort();
        v
    }
}

fn blob_path(home: &Path, hash: &str) -> PathBuf {
    home.join("blobs").join(&hash[..2]).join(&hash[2..])
}

fn hash(bytes: &[u8]) -> String {
    footprints::blob::hash_bytes(bytes)
}

/// every file under `dir` with its bytes, leaving out the lock files that any open creates.
fn tree(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    fn walk(root: &Path, dir: &Path, out: &mut BTreeMap<PathBuf, Vec<u8>>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let p = e.path();
            if e.file_type().unwrap().is_dir() {
                if e.file_name() != "locks" {
                    walk(root, &p, out);
                }
            } else {
                out.insert(
                    p.strip_prefix(root).unwrap().to_path_buf(),
                    fs::read(&p).unwrap(),
                );
            }
        }
    }
    let mut out = BTreeMap::new();
    walk(dir, dir, &mut out);
    out
}

/// the blob hashes stored in an archive folder.
fn archive_blobs(archive: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for shard in fs::read_dir(archive.join("blobs")).unwrap() {
        let shard = shard.unwrap();
        for e in fs::read_dir(shard.path()).unwrap() {
            out.insert(format!(
                "{}{}",
                shard.file_name().to_string_lossy(),
                e.unwrap().file_name().to_string_lossy()
            ));
        }
    }
    out
}

/// the ids in an archive, read through footprints itself, which proves it is a usable data
/// directory.
fn archive_ids(archive: &Path) -> Vec<i64> {
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_footprints"))
        .args(["log", "--all", "--json"])
        .env("FOOTPRINTS_HOME", archive)
        .output()
        .unwrap();
    assert!(out.status.success());
    let v: Value = serde_json::from_slice(&out.stdout).unwrap();
    v.as_array()
        .unwrap()
        .iter()
        .map(|a| a["id"].as_i64().unwrap())
        .collect()
}

#[test]
fn a_dry_run_changes_nothing() {
    let _serial = serial();
    let l = Ledger::new();
    l.write("s1", "demo", 40, b"one", b"two");
    l.write("s2", "demo", 1, b"three", b"four");
    let before = tree(l.home());
    let out = l.prune_ok(&["--all"]);
    assert!(
        out.contains("Would prune 2 action(s) in 2 session(s)"),
        "{out}"
    );
    assert!(out.contains("Nothing was changed"), "{out}");
    assert_eq!(
        tree(l.home()),
        before,
        "the data directory must be byte for byte the same"
    );
    assert!(l.archives().is_empty());
}

#[test]
fn older_than_keeps_recent_actions() {
    let _serial = serial();
    let l = Ledger::new();
    let old = l.write("s1", "demo", 40, b"a", b"b");
    let recent = l.write("s2", "demo", 2, b"c", b"d");
    l.prune_ok(&["--older-than", "30d", "--yes"]);
    assert_eq!(l.ids(), [recent]);
    assert_eq!(archive_ids(&l.archives()[0]), [old]);
}

#[test]
fn before_selects_by_date() {
    let _serial = serial();
    let l = Ledger::new();
    let old = l.write("s1", "demo", 10, b"a", b"b");
    let recent = l.write("s2", "demo", 1, b"c", b"d");
    let cutoff = chrono::Local::now() - chrono::Duration::days(5);
    let date = cutoff.format("%Y-%m-%d").to_string();
    l.prune_ok(&["--before", &date, "--yes"]);
    assert_eq!(l.ids(), [recent]);
    assert_eq!(archive_ids(&l.archives()[0]), [old]);
}

#[test]
fn session_and_agent_selectors_combine() {
    let _serial = serial();
    let l = Ledger::new();
    let a1 = l.write("s1", "alpha", 1, b"a", b"b");
    let b1 = l.write("s1", "beta", 1, b"c", b"d");
    let a2 = l.write("s2", "alpha", 1, b"e", b"f");
    l.prune_ok(&["--session", "s1", "--agent", "alpha", "--yes"]);
    assert_eq!(
        l.ids(),
        [b1, a2],
        "only the action matching both selectors goes"
    );
    assert_eq!(archive_ids(&l.archives()[0]), [a1]);
    l.prune_ok(&["--agent", "alpha", "--yes"]);
    assert_eq!(l.ids(), [b1]);
    l.prune_ok(&["--session", "s1", "--yes"]);
    assert!(l.ids().is_empty());
    assert_eq!(l.archives().len(), 3, "each prune keeps its own archive");
}

#[test]
fn all_removes_everything_and_vacuums() {
    let _serial = serial();
    let l = Ledger::new();
    {
        let store = l.store();
        let long = "x".repeat(4000);
        for i in 0..200 {
            let mut a = Action::new("demo", "s1", Kind::Command, &format!("echo {i} {long}"));
            a.intent = Some(long.clone());
            store.insert(&a).unwrap();
        }
    }
    let db = l.home().join("ledger.db");
    let before = fs::metadata(&db).unwrap().len();
    let out = l.prune_ok(&["--all", "--yes"]);
    assert!(
        out.contains("Pruned 200 action(s) in 1 session(s)"),
        "{out}"
    );
    assert!(l.ids().is_empty());
    let after = fs::metadata(&db).unwrap().len();
    assert!(
        after * 10 < before,
        "VACUUM should give the space back: {before} bytes before, {after} after"
    );
}

#[test]
fn max_size_prunes_the_oldest_sessions_first() {
    let _serial = serial();
    let l = Ledger::new();
    // content that does not compress, so each session's share of the store is known
    let noise = |seed: u8| -> Vec<u8> {
        let mut x = seed as u64 | 1;
        (0..200_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                x as u8
            })
            .collect()
    };
    let oldest = l.write("old", "demo", 30, &noise(1), &noise(2));
    let middle = l.write("middle", "demo", 20, &noise(3), &noise(4));
    let newest = l.write("new", "demo", 10, &noise(5), &noise(6));
    let size = footprints::prune::data_size(l.home());
    // just under the current size, so removing the oldest session is enough
    let budget = (size - 100_000).to_string();
    l.prune_ok(&["--max-size", &budget, "--yes"]);
    assert_eq!(l.ids(), [middle, newest]);
    assert_eq!(archive_ids(&l.archives()[0]), [oldest]);
    assert!(footprints::prune::data_size(l.home()) <= size - 100_000);
    // already within budget: nothing more goes
    let out = l.prune_ok(&["--max-size", "1GB", "--yes"]);
    assert!(out.contains("Nothing to prune"), "{out}");
    assert_eq!(l.ids(), [middle, newest]);
}

#[test]
fn a_blob_another_action_uses_survives() {
    let _serial = serial();
    let l = Ledger::new();
    l.write("s1", "demo", 40, b"shared before\n", b"only old\n");
    let kept = l.write("s2", "demo", 1, b"shared before\n", b"only new\n");
    let home = l.home();
    l.prune_ok(&["--session", "s1", "--yes"]);
    assert!(blob_path(home, &hash(b"shared before\n")).exists());
    assert!(blob_path(home, &hash(b"only new\n")).exists());
    assert!(!blob_path(home, &hash(b"only old\n")).exists());
    // the remaining action still diffs and so still has both of its images
    let diff = l.env.ok(&["diff", &kept.to_string()]);
    assert!(diff.contains("+only new"), "{diff}");
}

#[test]
fn the_archive_holds_exactly_the_pruned_rows_and_their_blobs() {
    let _serial = serial();
    let l = Ledger::new();
    let gone = l.write("s1", "demo", 40, b"shared\n", b"old after\n");
    let gone2 = l.write("s1", "demo", 40, b"old two\n", b"old three\n");
    l.write("s2", "demo", 1, b"shared\n", b"new after\n");
    l.prune_ok(&["--session", "s1", "--yes"]);
    let archives = l.archives();
    assert_eq!(archives.len(), 1);
    let archive = &archives[0];
    let name = archive.file_name().unwrap().to_string_lossy().into_owned();
    assert!(
        name.starts_with("footprints-pruned-") && name.ends_with("-1"),
        "{name}"
    );
    assert_eq!(archive_ids(archive), [gone, gone2]);
    // self-contained: every image the pruned rows name, including one that also stays behind
    let want: BTreeSet<String> = [
        &b"shared\n"[..],
        b"old after\n",
        b"old two\n",
        b"old three\n",
    ]
    .iter()
    .map(|b| hash(b))
    .collect();
    assert_eq!(archive_blobs(archive), want);
    assert!(archive.join("README.txt").exists());
    // the archive reads like any data directory
    let out = std::process::Command::new(env!("CARGO_BIN_EXE_footprints"))
        .args(["diff", &gone.to_string()])
        .env("FOOTPRINTS_HOME", archive)
        .output()
        .unwrap();
    assert!(String::from_utf8_lossy(&out.stdout).contains("+old after"));
}

#[test]
fn permanent_keeps_no_archive() {
    let _serial = serial();
    let l = Ledger::new();
    l.write("s1", "demo", 40, b"a\n", b"b\n");
    let out = l.prune_ok(&["--all", "--permanent", "--yes"]);
    assert!(out.contains("No archive was kept"), "{out}");
    assert!(l.ids().is_empty());
    assert!(l.archives().is_empty());
    assert!(!blob_path(l.home(), &hash(b"a\n")).exists());
    assert!(!l.home().join("pruning").exists());
}

#[test]
fn no_selector_is_a_usage_error() {
    let _serial = serial();
    let l = Ledger::new();
    l.write("s1", "demo", 40, b"a", b"b");
    let before = tree(l.home());
    for args in [&["--yes"][..], &[][..], &["--permanent", "--yes"][..]] {
        let out = l.prune(args);
        assert_eq!(out.status.code(), Some(2), "{args:?}");
        assert!(String::from_utf8_lossy(&out.stderr).contains("--older-than"));
    }
    assert_eq!(tree(l.home()), before);
}

#[test]
fn refuses_while_another_process_has_the_ledger_open() {
    let _serial = serial();
    let l = Ledger::new();
    let id = l.write("s1", "demo", 40, b"a", b"b");
    let held = l.store();
    let out = l.prune(&["--all", "--yes"]);
    assert_eq!(out.status.code(), Some(3));
    let err = String::from_utf8_lossy(&out.stderr);
    assert!(err.contains("refused: another footprints process"), "{err}");
    // a dry run still answers and says why --yes would fail
    let dry = l.prune_ok(&["--all"]);
    assert!(dry.contains("would be refused"), "{dry}");
    drop(held);
    assert_eq!(l.ids(), [id]);
    assert!(l.archives().is_empty());
}

#[test]
fn a_session_still_being_recorded_is_kept() {
    let _serial = serial();
    let l = Ledger::new();
    let done = l.write("s1", "demo", 1, b"a", b"b");
    let live = {
        let store = l.store();
        let mut a = Action::new("demo", "s2", Kind::FileWrite, "/demo/live");
        a.status = Status::Pending;
        store.insert(&a).unwrap()
    };
    let out = l.prune_ok(&["--all", "--yes"]);
    assert!(
        out.contains("Kept 1 session(s) still being recorded: s2"),
        "{out}"
    );
    assert_eq!(l.ids(), [live]);
    assert_eq!(archive_ids(&l.archives()[0]), [done]);
}

#[test]
fn a_command_and_its_changes_go_together() {
    let _serial = serial();
    let l = Ledger::new();
    let (cmd, child) = {
        let store = l.store();
        let mut c = Action::new("demo", "s1", Kind::Command, "sh agent.sh");
        c.time_ms = now_ms() - 40 * DAY_MS;
        c.end_time_ms = Some(now_ms() - DAY_MS);
        let cmd = store.insert(&c).unwrap();
        let mut f = Action::new("demo", "s1", Kind::FileCreate, "/demo/new.txt");
        f.time_ms = now_ms() - 40 * DAY_MS;
        f.end_time_ms = Some(f.time_ms);
        f.parent_id = Some(cmd);
        (cmd, store.insert(&f).unwrap())
    };
    // the change is old but the command finished recently, so neither goes
    let out = l.prune_ok(&["--older-than", "30d", "--yes"]);
    assert!(out.contains("Nothing to prune"), "{out}");
    assert!(out.contains("Kept 1 matching action(s)"), "{out}");
    assert_eq!(l.ids(), [cmd, child]);
    l.prune_ok(&["--older-than", "12h", "--yes"]);
    assert!(l.ids().is_empty());
    assert_eq!(archive_ids(&l.archives()[0]), [cmd, child]);
}

#[test]
fn a_failed_archive_changes_nothing() {
    let _serial = serial();
    let l = Ledger::new();
    let id = l.write("s1", "demo", 40, b"a", b"b");
    let not_a_dir = l.trash.path().join("file");
    fs::write(&not_a_dir, "x").unwrap();
    let out = l
        .env
        .cmd()
        .args(["prune", "--all", "--yes"])
        .env("FOOTPRINTS_TRASH_DIR", &not_a_dir)
        .output()
        .unwrap();
    assert!(!out.status.success());
    assert_eq!(l.ids(), [id]);
    assert!(blob_path(l.home(), &hash(b"a")).exists());
    assert!(!l.home().join("pruning").exists());
}

#[test]
fn import_restores_an_archive_once() {
    let _serial = serial();
    let l = Ledger::new();
    let old = l.write("s1", "demo", 40, b"before\n", b"after\n");
    let new = l.write("s2", "demo", 1, b"x\n", b"y\n");
    let original = l.env.log();
    l.prune_ok(&["--session", "s1", "--yes"]);
    assert_eq!(l.ids(), [new]);
    let archive = l.archives().remove(0);
    let archive = archive.to_str().unwrap();
    let out = l.env.ok(&["import", archive]);
    assert!(
        out.contains("restored 1 action(s) in 1 session(s)"),
        "{out}"
    );
    assert_eq!(l.env.log(), original, "every field and id comes back");
    let diff = l.env.ok(&["diff", &old.to_string()]);
    assert!(diff.contains("+after"), "{diff}");
    let again = l.env.run(&["import", archive]);
    assert_eq!(again.status.code(), Some(3));
    assert!(String::from_utf8_lossy(&again.stderr).contains("restored already"));
    assert_eq!(l.env.log(), original);
}

#[test]
fn prune_is_not_offered_over_mcp() {
    let _serial = serial();
    let l = Ledger::new();
    let id = l.write("s1", "demo", 40, b"a", b"b");
    let input: String = [
        json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/list" }),
        json!({ "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": { "name": "footprints_prune", "arguments": { "all": true } } }),
    ]
    .iter()
    .map(|m| format!("{m}\n"))
    .collect();
    let out = l.env.with_stdin(&["mcp"], &input);
    let text = String::from_utf8_lossy(&out.stdout);
    let replies: Vec<Value> = text
        .lines()
        .map(|x| serde_json::from_str(x).unwrap())
        .collect();
    let names: Vec<&str> = replies[0]["result"]["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|t| t["name"].as_str().unwrap())
        .collect();
    assert!(
        !names
            .iter()
            .any(|n| n.contains("prune") || n.contains("import"))
    );
    assert!(
        replies[1].get("error").is_some() || replies[1]["result"]["isError"] == true,
        "{}",
        replies[1]
    );
    assert_eq!(l.ids(), [id]);
}

/// prunes session `s1` (one old write) beside a session that stays, then returns the archive.
fn honest_archive(l: &Ledger) -> PathBuf {
    l.write("s1", "demo", 40, b"archived before\n", b"archived after\n");
    l.write("s2", "demo", 1, b"kept before\n", b"kept after\n");
    l.prune_ok(&["--session", "s1", "--yes"]);
    l.archives().remove(0)
}

/// a copy of an archive folder to tamper with.
fn copy_archive(from: &Path, to: &Path) {
    fs::create_dir_all(to).unwrap();
    for e in fs::read_dir(from).unwrap() {
        let e = e.unwrap();
        let dest = to.join(e.file_name());
        if e.file_type().unwrap().is_dir() {
            copy_archive(&e.path(), &dest);
        } else {
            fs::copy(e.path(), &dest).unwrap();
        }
    }
}

fn first_id(archive: &Path) -> i64 {
    let c = rusqlite::Connection::open(archive.join("ledger.db")).unwrap();
    c.query_row("SELECT MIN(id) FROM actions", [], |r| r.get(0))
        .unwrap()
}

fn sql(archive: &Path, statement: &str) {
    let c = rusqlite::Connection::open(archive.join("ledger.db")).unwrap();
    c.execute_batch(&format!("PRAGMA foreign_keys = OFF; {statement}"))
        .unwrap();
}

/// imports `archive` and checks it was refused with nothing written: the ledger and the blob
/// store are byte for byte what they were.
fn assert_refused(l: &Ledger, archive: &Path, extra_env: &[(&str, &str)], what: &str) -> String {
    let before = tree(l.home());
    let ids = l.ids();
    let mut c = l.env.cmd();
    c.arg("import").arg(archive);
    for (k, v) in extra_env {
        c.env(k, v);
    }
    let out = c.output().unwrap();
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(3), "{what}: {err}");
    assert!(err.contains("Nothing was imported"), "{what}: {err}");
    assert_eq!(tree(l.home()), before, "{what}: nothing may be written");
    assert_eq!(l.ids(), ids, "{what}");
    err
}

#[test]
fn hostile_archives_are_refused_whole() {
    let _serial = serial();
    let l = Ledger::new();
    let archive = honest_archive(&l);
    let work = tempfile::tempdir().unwrap();
    let fresh = |name: &str| {
        let d = work.path().join(name);
        copy_archive(&archive, &d);
        d
    };
    let first = first_id(&archive);

    let outside = work.path().join("outside");
    fs::create_dir_all(&outside).unwrap();
    let a = fresh("staging");
    sql(
        &a,
        &format!(
            "UPDATE actions SET staging = '{}' WHERE id = {first}",
            outside.display()
        ),
    );
    let err = assert_refused(&l, &a, &[], "a staging path");
    assert!(err.contains(&format!("action #{first} ")), "{err}");
    assert!(!err.contains(&outside.display().to_string()), "{err}");
    assert!(outside.exists());

    let good = hash(b"archived before\n");
    for (col, bad) in [
        ("pre_hash", good.to_uppercase()),
        ("post_hash", good[..63].to_string()),
        ("manifest_hash", "../../../../etc/passwd".to_string()),
        ("pre_hash", format!("{good}00")),
    ] {
        let a = fresh(&format!("hash-{col}-{}", bad.len()));
        sql(
            &a,
            &format!("UPDATE actions SET {col} = '{bad}' WHERE id = {first}"),
        );
        let err = assert_refused(&l, &a, &[], col);
        assert!(err.contains("malformed"), "{err}");
    }

    for col in ["time_ms", "end_time_ms"] {
        let a = fresh(&format!("future-{col}"));
        sql(
            &a,
            &format!(
                "UPDATE actions SET {col} = {} WHERE id = {first}",
                now_ms() + DAY_MS
            ),
        );
        let err = assert_refused(&l, &a, &[], col);
        assert!(err.contains("dated after this machine's clock"), "{err}");
    }

    let a = fresh("young-pending");
    sql(
        &a,
        &format!(
            "UPDATE actions SET status = 'pending', time_ms = {}, end_time_ms = NULL \
             WHERE id = {first}",
            now_ms() - 60_000
        ),
    );
    assert_refused(&l, &a, &[], "a pending row from the last day");

    let a = fresh("orphan");
    sql(
        &a,
        &format!("UPDATE actions SET parent_id = 999999 WHERE id = {first}"),
    );
    assert_refused(&l, &a, &[], "a parent that is not there");

    // every honest blob is far larger than this cap once expanded
    let a = fresh("cap");
    let err = assert_refused(
        &l,
        &a,
        &[("FOOTPRINTS_MAX_BLOB_BYTES", "4")],
        "a blob past the cap",
    );
    assert!(err.contains("limit"), "{err}");

    // a blob whose bytes do not match its name
    let a = fresh("corrupt");
    let h = hash(b"archived after\n");
    fs::write(
        blob_path(&a, &h),
        zstd::encode_all(&b"something else\n"[..], 3).unwrap(),
    )
    .unwrap();
    assert_refused(&l, &a, &[], "a corrupt blob");

    #[cfg(unix)]
    {
        let a = fresh("linked-blob");
        let p = blob_path(&a, &h);
        let real = work.path().join("real-blob");
        fs::rename(&p, &real).unwrap();
        std::os::unix::fs::symlink(&real, &p).unwrap();
        let err = assert_refused(&l, &a, &[], "a linked blob");
        assert!(err.contains("not a regular file"), "{err}");

        let a = fresh("linked-shard");
        let shard = a.join("blobs").join(&h[..2]);
        let real = work.path().join("real-shard");
        fs::rename(&shard, &real).unwrap();
        std::os::unix::fs::symlink(&real, &shard).unwrap();
        let err = assert_refused(&l, &a, &[], "a linked shard");
        assert!(err.contains("is not a folder"), "{err}");

        let a = fresh("linked-db");
        let real = work.path().join("real-ledger.db");
        fs::rename(a.join("ledger.db"), &real).unwrap();
        std::os::unix::fs::symlink(&real, a.join("ledger.db")).unwrap();
        let err = assert_refused(&l, &a, &[], "a linked ledger.db");
        assert!(err.contains("is not a regular file"), "{err}");
        assert!(!err.contains("has no ledger.db"), "{err}");
    }

    // a clock a few minutes behind the one that made the archive is not a reason to refuse
    let ahead = now_ms() + 5 * 60 * 1000;
    sql(
        &archive,
        &format!("UPDATE actions SET time_ms = {ahead}, end_time_ms = {ahead}"),
    );

    // the untouched archive still imports, with a stray file beside the blobs ignored
    fs::write(archive.join("blobs/.DS_Store"), "x").unwrap();
    let shard = fs::read_dir(archive.join("blobs"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .find(|p| p.is_dir())
        .unwrap();
    fs::write(shard.join(".DS_Store"), "x").unwrap();
    l.env.ok(&["import", archive.to_str().unwrap()]);
    assert_eq!(l.ids().len(), 2);
}

#[test]
fn an_old_unanswered_call_survives_prune_and_import() {
    let _serial = serial();
    let l = Ledger::new();
    let denied = {
        let store = l.store();
        let mut a = Action::new("demo", "s1", Kind::FileWrite, "/demo/denied");
        a.status = Status::Pending;
        a.time_ms = now_ms() - 2 * DAY_MS;
        a.tool = Some("Write".into());
        a.tool_use_id = Some("tu_denied".into());
        a.pre_hash = Some(store.blobs.put(b"denied before\n").unwrap());
        store.insert(&a).unwrap()
    };
    let original = l.env.log();
    l.prune_ok(&["--all", "--yes"]);
    assert!(l.ids().is_empty(), "an old pending call is not live");
    let archive = l.archives().remove(0);
    assert_eq!(archive_ids(&archive), [denied]);
    l.env.ok(&["import", archive.to_str().unwrap()]);
    assert_eq!(l.env.log(), original, "it comes back still pending");
    assert_eq!(l.env.log()[0]["status"], "pending");
}

#[test]
fn import_names_file_copies_that_are_missing() {
    let _serial = serial();
    let l = Ledger::new();
    let archive = honest_archive(&l);
    fs::remove_file(blob_path(&archive, &hash(b"archived after\n"))).unwrap();
    let out = l.env.ok(&["import", archive.to_str().unwrap()]);
    assert!(
        out.contains(
            "1 file copy(ies) named by these actions are in neither the archive nor the ledger, \
             so the changes that need them cannot be undone\n"
        ),
        "{out:?}"
    );
    assert!(!out.contains("  "), "no run of spaces: {out:?}");
}

/// every file under `dir` is 0600 and every folder 0700.
#[cfg(unix)]
fn assert_private(dir: &Path) -> usize {
    use std::os::unix::fs::PermissionsExt;
    let mut n = 0;
    for e in fs::read_dir(dir).unwrap() {
        let e = e.unwrap();
        let md = fs::symlink_metadata(e.path()).unwrap();
        let mode = md.permissions().mode() & 0o777;
        if md.is_dir() {
            assert_eq!(mode, 0o700, "{}", e.path().display());
            n += assert_private(&e.path());
        } else {
            assert_eq!(mode, 0o600, "{}", e.path().display());
            n += 1;
        }
    }
    n
}

/// sets the umask for the life of the guard. The umask is process wide, which the serial
/// lock makes safe here.
#[cfg(unix)]
struct Umask(libc::mode_t);

#[cfg(unix)]
impl Umask {
    fn set(m: libc::mode_t) -> Self {
        // SAFETY: umask only changes this process's file creation mask
        Umask(unsafe { libc::umask(m) })
    }
}

#[cfg(unix)]
impl Drop for Umask {
    fn drop(&mut self) {
        // SAFETY: as above
        unsafe { libc::umask(self.0) };
    }
}

#[cfg(unix)]
#[test]
fn an_archive_is_private_under_a_loose_umask() {
    let _serial = serial();
    let l = Ledger::new();
    l.write("s1", "demo", 40, b"secret before\n", b"secret after\n");
    let dest = tempfile::tempdir().unwrap();
    {
        let _mask = Umask::set(0o022);
        let store = Store::open_exclusive(l.home()).unwrap();
        let plan = footprints::prune::plan(
            &store,
            &footprints::prune::Selectors {
                all: true,
                ..Default::default()
            },
        )
        .unwrap();
        footprints::prune::apply(
            &store,
            &plan,
            &footprints::prune::Disposal::Folder(dest.path().to_path_buf()),
        )
        .unwrap();
    }
    let archive = fs::read_dir(dest.path())
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path();
    // ledger.db, README.txt and two blobs
    assert!(assert_private(&archive) >= 4);
    assert_private(l.home());
}

/// one Claude Code Write call through the real hooks. It must still be recorded, which an id
/// at the top of the range would stop: every later insert then fails and hooks never say so.
fn a_hook_pair_still_records(l: &Ledger, n: usize) {
    let file = l.env.path(&format!("after-{n}.txt"));
    let call = |event: &str| {
        json!({
            "session_id": "after-import",
            "cwd": l.env.dir(),
            "hook_event_name": event,
            "tool_name": "Write",
            "tool_input": { "file_path": file, "content": "fresh\n" },
            "tool_use_id": format!("tu_after_{n}"),
        })
        .to_string()
    };
    for (phase, event) in [("pre", "PreToolUse"), ("post", "PostToolUse")] {
        if phase == "post" {
            fs::write(&file, "fresh\n").unwrap();
        }
        let out = l.env.with_stdin(&["hook", phase], &call(event));
        assert!(out.status.success());
        assert!(
            out.stderr.is_empty(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }
    let a = l.env.find("file_create", &file);
    assert_eq!(a["status"], "recorded", "{a}");
}

#[test]
fn ids_outside_the_range_footprints_uses_are_refused() {
    let _serial = serial();
    let l = Ledger::new();
    let archive = honest_archive(&l);
    let first = first_id(&archive);
    let work = tempfile::tempdir().unwrap();
    let changes = [
        format!("id = {}", i64::MAX),
        format!("id = {}", (1i64 << 40) + 1),
        "id = 0".to_string(),
        "id = -5".to_string(),
        "parent_id = 0".to_string(),
    ];
    for (n, change) in changes.iter().enumerate() {
        let a = work.path().join(format!("case-{n}"));
        copy_archive(&archive, &a);
        sql(
            &a,
            &format!("UPDATE actions SET {change} WHERE id = {first}"),
        );
        let err = assert_refused(&l, &a, &[], change);
        assert!(err.contains("outside the range footprints uses"), "{err}");
        a_hook_pair_still_records(&l, n);
    }
    // 2^40 itself is allowed. The actions recorded after it stay far below 2^53, the largest
    // integer JavaScript reads exactly, so the menu bar app still undoes the action it shows
    sql(
        &archive,
        &format!("UPDATE actions SET id = {} WHERE id = {first}", 1i64 << 40),
    );
    l.env.ok(&["import", archive.to_str().unwrap()]);
    assert!(l.ids().contains(&(1i64 << 40)));
    a_hook_pair_still_records(&l, changes.len());
    assert_eq!(l.ids().iter().max(), Some(&((1i64 << 40) + 1)));
}

/// prunes session `s1`: a command with two file changes under it, each with its own copies.
/// A command in another session, recorded first, stays in the ledger. Returns the archive
/// with the ids of the pruned command and its two changes, then the id of the command that
/// stays.
fn family_archive(l: &Ledger) -> (PathBuf, i64, i64, i64, i64) {
    let (live, cmd, one, two) = {
        let store = l.store();
        let live = store
            .insert(&Action::new("demo", "live", Kind::Command, "sh live.sh"))
            .unwrap();
        let mut c = Action::new("demo", "s1", Kind::Command, "sh agent.sh");
        c.time_ms = now_ms() - 40 * DAY_MS;
        c.end_time_ms = Some(c.time_ms);
        let cmd = store.insert(&c).unwrap();
        let child = |name: &str| {
            let mut f = Action::new("demo", "s1", Kind::FileWrite, &format!("/demo/{name}"));
            f.time_ms = c.time_ms;
            f.end_time_ms = Some(f.time_ms);
            f.parent_id = Some(cmd);
            f.pre_hash = Some(
                store
                    .blobs
                    .put(format!("{name} before\n").as_bytes())
                    .unwrap(),
            );
            f.post_hash = Some(
                store
                    .blobs
                    .put(format!("{name} after\n").as_bytes())
                    .unwrap(),
            );
            f.reversible = true;
            store.insert(&f).unwrap()
        };
        (live, cmd, child("one"), child("two"))
    };
    l.write("s2", "demo", 1, b"kept before\n", b"kept after\n");
    l.prune_ok(&["--session", "s1", "--yes"]);
    (l.archives().remove(0), cmd, one, two, live)
}

/// every blob file in a data directory, by name.
fn blob_listing(home: &Path) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for shard in fs::read_dir(home.join("blobs")).unwrap() {
        let shard = shard.unwrap().path();
        for e in fs::read_dir(&shard).unwrap() {
            out.insert(e.unwrap().path().display().to_string());
        }
    }
    out
}

/// rows that SQLite itself would refuse are caught before anything is written, so none of
/// the archive's blobs reaches the store.
#[test]
fn rows_that_cannot_go_in_leave_the_ledger_and_blobs_alone() {
    let _serial = serial();
    let l = Ledger::new();
    let (archive, cmd, one, two, live) = family_archive(&l);
    let later = two + 10;
    let work = tempfile::tempdir().unwrap();
    let cases = [
        (
            "a negative id",
            format!("UPDATE actions SET id = -5 WHERE id = {two}"),
            "outside the range",
        ),
        (
            "a zero id",
            format!("UPDATE actions SET id = 0 WHERE id = {two}"),
            "outside the range",
        ),
        (
            "a change before its command",
            format!(
                "UPDATE actions SET id = {later} WHERE id = {cmd}; \
                 UPDATE actions SET parent_id = {later} WHERE parent_id = {cmd}"
            ),
            "does not come after the command it belongs to",
        ),
        (
            "a change that is its own command",
            format!("UPDATE actions SET parent_id = {one} WHERE id = {one}"),
            "does not come after the command it belongs to",
        ),
        (
            "a change filed under a command only the ledger holds",
            format!("UPDATE actions SET parent_id = {live} WHERE id = {two}"),
            "belongs to a command that is not in the archive",
        ),
        (
            "duplicate ids",
            format!(
                "CREATE TABLE copy AS SELECT * FROM actions; \
                 INSERT INTO copy SELECT * FROM copy WHERE id = {one}; \
                 DROP TABLE actions; ALTER TABLE copy RENAME TO actions;"
            ),
            "appears more than once",
        ),
        (
            "a view with a repeated row",
            format!(
                "ALTER TABLE actions RENAME TO stored; \
                 CREATE VIEW actions AS SELECT * FROM stored \
                 UNION ALL SELECT * FROM stored WHERE id = {one};"
            ),
            "appears more than once",
        ),
    ];
    for (n, (what, change, why)) in cases.iter().enumerate() {
        let a = work.path().join(format!("case-{n}"));
        copy_archive(&archive, &a);
        sql(&a, change);
        let blobs = blob_listing(l.home());
        let err = assert_refused(&l, &a, &[], what);
        assert!(err.contains(why), "{what}: {err}");
        assert_eq!(blob_listing(l.home()), blobs, "{what}");
    }
    // the archive as prune wrote it still goes in, with each change under its command
    l.env.ok(&["import", archive.to_str().unwrap()]);
    let log = l.env.log();
    for id in [one, two] {
        let a = log.iter().find(|a| a["id"] == id).unwrap();
        assert_eq!(a["parent_id"], cmd);
    }
}

/// a manifest that lists one file copy, written the way footprints writes one.
fn manifest_json(listed: &[u8]) -> Value {
    json!({
        "root": "/demo",
        "truncated": false,
        "files": {
            "/demo/listed.txt": {
                "meta": { "size": listed.len(), "mtime_ns": 0, "mode": null },
                "hash": hash(listed),
            },
        },
    })
}

/// puts `bytes` into an archive as a blob named by its hash.
fn put_archive_blob(archive: &Path, bytes: &[u8]) -> String {
    let h = hash(bytes);
    let p = blob_path(archive, &h);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, zstd::encode_all(bytes, 3).unwrap()).unwrap();
    h
}

/// prunes session `s1`: one command whose manifest lists `listed`, a file copy no row names
/// directly. Returns the archive and the command's id.
fn manifest_archive(l: &Ledger, listed: &[u8]) -> (PathBuf, i64) {
    let cmd = {
        let store = l.store();
        store.blobs.put(listed).unwrap();
        let mut c = Action::new("demo", "s1", Kind::Command, "sh agent.sh");
        c.time_ms = now_ms() - 40 * DAY_MS;
        c.end_time_ms = Some(c.time_ms);
        let manifest = manifest_json(listed).to_string();
        c.manifest_hash = Some(store.blobs.put(manifest.as_bytes()).unwrap());
        store.insert(&c).unwrap()
    };
    l.write("s2", "demo", 1, b"kept before\n", b"kept after\n");
    l.prune_ok(&["--session", "s1", "--yes"]);
    assert!(!blob_path(l.home(), &hash(listed)).exists());
    (l.archives().remove(0), cmd)
}

#[test]
fn only_blobs_the_restored_actions_use_are_copied() {
    let _serial = serial();
    let l = Ledger::new();
    let listed = b"only the manifest lists this\n";
    let (archive, _) = manifest_archive(&l, listed);
    assert!(blob_path(&archive, &hash(listed)).exists());
    // a valid blob that nothing in the archive uses
    let orphan = put_archive_blob(&archive, b"nothing uses this\n");
    let out = l.env.ok(&["import", archive.to_str().unwrap()]);
    assert!(
        out.contains("restored 1 action(s) in 1 session(s) and 2 stored file copy(ies)"),
        "{out}"
    );
    assert!(!out.contains("neither the archive nor"), "{out}");
    assert!(
        blob_path(l.home(), &hash(listed)).exists(),
        "a copy the manifest lists comes back"
    );
    assert!(
        !blob_path(l.home(), &orphan).exists(),
        "a blob no action uses is never copied"
    );
}

#[test]
fn a_copy_only_a_manifest_lists_is_reported_when_missing() {
    let _serial = serial();
    let l = Ledger::new();
    let listed = b"only the manifest lists this\n";
    let (archive, _) = manifest_archive(&l, listed);
    fs::remove_file(blob_path(&archive, &hash(listed))).unwrap();
    let out = l.env.ok(&["import", archive.to_str().unwrap()]);
    assert!(
        out.contains(
            "1 file copy(ies) named by these actions are in neither the archive nor the ledger"
        ),
        "{out}"
    );
}

#[test]
fn a_manifest_this_version_cannot_read_is_refused() {
    let _serial = serial();
    let l = Ledger::new();
    let listed = b"only the manifest lists this\n";
    let (archive, cmd) = manifest_archive(&l, listed);
    // the right hash for its bytes, but a field of a type this version does not know, as a
    // newer footprints might write
    let mut newer = manifest_json(listed);
    newer["files"]["/demo/listed.txt"]["meta"]["size"] = json!("29 bytes");
    let h = put_archive_blob(&archive, newer.to_string().as_bytes());
    sql(
        &archive,
        &format!("UPDATE actions SET manifest_hash = '{h}' WHERE id = {cmd}"),
    );
    let err = assert_refused(&l, &archive, &[], "an unreadable manifest");
    assert!(
        err.contains(&format!(
            "action #{cmd} in the archive names a manifest this version of footprints cannot \
             read"
        )),
        "{err}"
    );
}

/// a new ledger that recorded something before the import: its counter is behind the
/// archive's ids, so its own first action holds the archive's first id.
#[test]
fn an_id_a_different_action_holds_keeps_the_archive() {
    let _serial = serial();
    let l = Ledger::new();
    let archive = honest_archive(&l);
    let first = first_id(&archive);
    let fresh = Ledger::new();
    let mine = fresh.write("mine", "demo", 0, b"mine before\n", b"mine after\n");
    assert_eq!(mine, first);
    let err = assert_refused(&fresh, &archive, &[], "an id a different action holds");
    assert!(
        err.contains(&format!(
            "action #{first} in the archive cannot be restored here, since this ledger already \
             has a different action with that id. Nothing was imported, so keep the archive"
        )),
        "{err}"
    );
    assert!(!err.contains("restored already"), "{err}");
}

/// an archive restored before, one of whose ids now holds a different action. That action is
/// what the refusal names, since the archive still holds a row this ledger lacks.
#[test]
fn a_different_action_is_named_before_rows_restored_already() {
    let _serial = serial();
    let l = Ledger::new();
    let (archive, cmd, _, two, _) = family_archive(&l);
    l.env.ok(&["import", archive.to_str().unwrap()]);
    // a data directory is laid out as an archive is, so the same helper edits the ledger. The
    // target is fixed when an action is recorded, so it is one of the columns compared
    sql(
        l.home(),
        &format!("UPDATE actions SET target = '/demo/other' WHERE id = {two}"),
    );
    let err = assert_refused(&l, &archive, &[], "one id restored and one taken");
    assert!(
        err.contains(&format!(
            "action #{two} in the archive cannot be restored here"
        )),
        "{err}"
    );
    assert!(!err.contains(&format!("action #{cmd} is already")), "{err}");
}

/// an action restored and then undone is still the archive's own action: undo changes its
/// status, not what was recorded. Importing the archive again by mistake says it is restored.
#[test]
fn an_archive_restored_then_undone_is_still_restored_already() {
    let _serial = serial();
    let l = Ledger::new();
    let file = l.env.path("restored.txt");
    fs::write(&file, "after\n").unwrap();
    let id = {
        let store = l.store();
        let mut a = Action::new("demo", "s1", Kind::FileWrite, &file.to_string_lossy());
        a.time_ms = now_ms() - 40 * DAY_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(b"before\n").unwrap());
        a.pre_size = Some(7);
        a.post_hash = Some(store.blobs.put(b"after\n").unwrap());
        a.post_size = Some(6);
        a.reversible = true;
        store.insert(&a).unwrap()
    };
    l.write("s2", "demo", 1, b"kept before\n", b"kept after\n");
    l.prune_ok(&["--session", "s1", "--yes"]);
    let archive = l.archives().remove(0);
    l.env.ok(&["import", archive.to_str().unwrap()]);
    l.env.ok(&["undo", &id.to_string()]);
    assert_eq!(fs::read_to_string(&file).unwrap(), "before\n");
    let err = assert_refused(&l, &archive, &[], "an archive restored then undone");
    assert!(
        err.contains(&format!(
            "action #{id} is already in the ledger, so this archive looks restored already"
        )),
        "{err}"
    );
}

/// two sessions pruned as one archive, which is then restored before session s1 is pruned
/// again with `extra` added. Returns that archive and the id of s1's first action.
fn restored_then_partly_pruned(l: &Ledger, extra: &[&str]) -> (PathBuf, i64) {
    let one = l.write("s1", "demo", 40, b"one before\n", b"one after\n");
    l.write("s1", "demo", 40, b"two before\n", b"two after\n");
    let three = l.write("s2", "demo", 40, b"three before\n", b"three after\n");
    l.prune_ok(&["--all", "--yes"]);
    let archive = l.archives().remove(0);
    l.env.ok(&["import", archive.to_str().unwrap()]);
    let mut args = vec!["--session", "s1", "--yes"];
    args.extend_from_slice(extra);
    l.prune_ok(&args);
    assert_eq!(l.ids(), [three]);
    (archive, one)
}

/// an archive restored and then partly pruned is refused with the first action the ledger
/// lacks named. It is never called restored, since it may be the only copy of that action.
fn assert_partly_pruned(l: &Ledger, archive: &Path, missing: i64, what: &str) {
    let err = assert_refused(l, archive, &[], what);
    assert!(
        err.contains(&format!(
            "action #{missing} in the archive is not in this ledger though others are, so the \
             archive was restored before and then partly pruned. Nothing was imported, so keep \
             the archive"
        )),
        "{what}: {err}"
    );
    assert!(!err.contains("restored already"), "{what}: {err}");
}

/// pruned for good, session s1 is now only in the archive.
#[test]
fn a_restored_archive_pruned_again_for_good_in_part_is_kept() {
    let _serial = serial();
    let l = Ledger::new();
    let (archive, one) = restored_then_partly_pruned(&l, &["--permanent"]);
    assert_eq!(
        l.archives(),
        std::slice::from_ref(&archive),
        "no second archive was kept"
    );
    assert_partly_pruned(&l, &archive, one, "partly pruned for good");
}

/// pruned to the trash folder, session s1 is in a second archive too. Once that one is
/// imported every row of the first is back, so the first is then restored already.
#[test]
fn a_restored_archive_partly_pruned_to_the_trash_is_kept() {
    let _serial = serial();
    let l = Ledger::new();
    let (archive, one) = restored_then_partly_pruned(&l, &[]);
    assert_partly_pruned(&l, &archive, one, "partly pruned to the trash folder");
    let second = l.archives().into_iter().find(|a| *a != archive).unwrap();
    l.env.ok(&["import", second.to_str().unwrap()]);
    let err = assert_refused(&l, &archive, &[], "every row back");
    assert!(
        err.contains(&format!(
            "action #{one} is already in the ledger, so this archive looks restored already"
        )),
        "{err}"
    );
}

/// a restored archive with one change since removed and the other's id taken by a different
/// action. The different action is named, since it means the archive can never go in here.
#[test]
fn a_different_action_is_named_before_rows_that_are_missing() {
    let _serial = serial();
    let l = Ledger::new();
    let (archive, _, one, two, _) = family_archive(&l);
    l.env.ok(&["import", archive.to_str().unwrap()]);
    sql(
        l.home(),
        &format!(
            "DELETE FROM actions WHERE id = {one}; \
             UPDATE actions SET target = '/demo/other' WHERE id = {two}"
        ),
    );
    let err = assert_refused(&l, &archive, &[], "one id missing and one taken");
    assert!(
        err.contains(&format!(
            "action #{two} in the archive cannot be restored here"
        )),
        "{err}"
    );
    assert!(!err.contains("not in this ledger"), "{err}");
}

/// garbage where a blob should be, as a failing disk might leave it.
fn damage(home: &Path, hash: &str) {
    let p = blob_path(home, hash);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, b"not a zstd frame").unwrap();
}

#[test]
fn a_damaged_ledger_manifest_is_replaced_from_the_archive() {
    let _serial = serial();
    let l = Ledger::new();
    let listed = b"only the manifest lists this\n";
    let (archive, cmd) = manifest_archive(&l, listed);
    let manifest = manifest_json(listed).to_string();
    let m = hash(manifest.as_bytes());
    damage(l.home(), &m);
    let out = l.env.ok(&["import", archive.to_str().unwrap()]);
    // the copy the manifest lists plus the manifest put back
    assert!(
        out.contains("restored 1 action(s) in 1 session(s) and 2 stored file copy(ies)"),
        "{out}"
    );
    assert!(!out.contains("neither the archive nor"), "{out}");
    assert!(
        blob_path(l.home(), &hash(listed)).exists(),
        "the listing was read from the archive's copy"
    );
    assert_eq!(
        l.store().blobs.get(&m).unwrap(),
        manifest.as_bytes(),
        "the ledger's copy reads again, giving back a listing this import and later ones can \
         read"
    );
    assert!(l.ids().contains(&cmd));
}

#[test]
fn a_damaged_ledger_manifest_the_archive_lacks_stops_the_import() {
    let _serial = serial();
    let l = Ledger::new();
    let listed = b"only the manifest lists this\n";
    let (archive, _) = manifest_archive(&l, listed);
    let m = hash(manifest_json(listed).to_string().as_bytes());
    fs::remove_file(blob_path(&archive, &m)).unwrap();
    damage(l.home(), &m);
    let before = tree(l.home());
    let ids = l.ids();
    let out = l.env.run(&["import", archive.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(
        err.contains(&format!("refused: the ledger's own copy of manifest {m}")),
        "{err}"
    );
    assert!(
        err.contains("is damaged and the archive has no copy to replace it. Nothing was imported"),
        "{err}"
    );
    assert_eq!(tree(l.home()), before, "nothing may be written");
    assert_eq!(l.ids(), ids);
}

/// the size cap is not damage, so the ledger's copy is never replaced for it. Here the
/// ledger's copy is a good frame with padding after it, which makes its file larger than any
/// blob under a 4096-byte cap could compress to, while the archive's copy passes that cap.
#[test]
fn a_ledger_manifest_over_the_size_cap_is_never_replaced() {
    let _serial = serial();
    let l = Ledger::new();
    let listed = b"only the manifest lists this\n";
    let (archive, _) = manifest_archive(&l, listed);
    let manifest = manifest_json(listed).to_string();
    let m = hash(manifest.as_bytes());
    let mut padded = zstd::encode_all(manifest.as_bytes(), 3).unwrap();
    padded.resize(9000, 0);
    let p = blob_path(l.home(), &m);
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(&p, &padded).unwrap();
    let err = assert_refused(
        &l,
        &archive,
        &[("FOOTPRINTS_MAX_BLOB_BYTES", "4096")],
        "a ledger manifest over the cap",
    );
    assert!(
        err.contains(&format!("the ledger's copy of manifest {m}")),
        "{err}"
    );
    assert!(
        err.contains("Raise FOOTPRINTS_MAX_BLOB_BYTES and import again"),
        "{err}"
    );
}

/// a replacement that fails is the ledger's fault, not the archive's. Here a folder stands
/// where the ledger's copy of the manifest should be, so the archive's checked copy cannot be
/// renamed over it.
#[test]
fn a_manifest_that_cannot_be_replaced_names_the_ledger_copy() {
    let _serial = serial();
    let l = Ledger::new();
    let listed = b"only the manifest lists this\n";
    let (archive, _) = manifest_archive(&l, listed);
    let m = hash(manifest_json(listed).to_string().as_bytes());
    let p = blob_path(l.home(), &m);
    fs::create_dir_all(p.join("in the way")).unwrap();
    let ids = l.ids();
    let out = l.env.run(&["import", archive.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(
        err.contains(&format!(
            "the ledger's copy of manifest {m} could not be replaced: "
        )),
        "{err}"
    );
    assert!(err.contains("Nothing was imported"), "{err}");
    assert!(!err.contains("in the archive cannot be used"), "{err}");
    assert_eq!(l.ids(), ids, "no row went in");
    assert!(
        p.join("in the way").is_dir(),
        "the folder is left as it was"
    );
    let left = fs::read_dir(p.parent().unwrap())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().starts_with(".tmp-"))
        .count();
    assert_eq!(left, 0, "no temporary file is left");
}

/// takes the import lock as a running import would.
fn hold_import_lock(home: &Path) -> fs::File {
    fs::create_dir_all(home.join("locks")).unwrap();
    let f = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(home.join("locks/import.lock"))
        .unwrap();
    f.try_lock().unwrap();
    f
}

#[test]
fn imports_run_one_at_a_time() {
    let _serial = serial();
    let l = Ledger::new();
    let archive = honest_archive(&l);
    {
        let _running = hold_import_lock(l.home());
        let err = assert_refused(&l, &archive, &[], "an import already running");
        assert!(
            err.contains("another footprints import is running"),
            "{err}"
        );
    }
    // two at once: one goes in and the other is refused, whichever order they run in, and
    // every copy the restored rows name is in the store afterwards
    let start = || {
        l.env
            .cmd()
            .arg("import")
            .arg(&archive)
            .stdout(std::process::Stdio::piped())
            .stderr(std::process::Stdio::piped())
            .spawn()
            .unwrap()
    };
    let (first, second) = (start(), start());
    let outs = [
        first.wait_with_output().unwrap(),
        second.wait_with_output().unwrap(),
    ];
    let mut codes: Vec<Option<i32>> = outs.iter().map(|o| o.status.code()).collect();
    codes.sort();
    assert_eq!(
        codes,
        [Some(0), Some(3)],
        "{}\n{}",
        String::from_utf8_lossy(&outs[0].stderr),
        String::from_utf8_lossy(&outs[1].stderr)
    );
    for bytes in [&b"archived before\n"[..], b"archived after\n"] {
        assert!(blob_path(l.home(), &hash(bytes)).exists());
    }
    assert_eq!(l.ids().len(), 2);
    let diff = l.env.ok(&["diff", &first_id(&archive).to_string()]);
    assert!(diff.contains("+archived after"), "{diff}");
}

#[test]
fn an_import_lock_that_cannot_be_opened_is_named() {
    let _serial = serial();
    let l = Ledger::new();
    let archive = honest_archive(&l);
    fs::create_dir_all(l.home().join("locks").join("import.lock")).unwrap();
    let out = l.env.run(&["import", archive.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(1), "{err}");
    assert!(err.contains("taking the import lock"), "{err}");
    assert!(err.contains("import.lock"), "{err}");
}

/// a folder that stands in for the user's home, so nothing a test runs can reach the real one.
fn private_user(l: &Ledger, c: &mut std::process::Command) -> tempfile::TempDir {
    let user = tempfile::tempdir().unwrap();
    c.env("HOME", user.path())
        .env("USERPROFILE", user.path())
        .env("FOOTPRINTS_HOME", l.home());
    user
}

/// footprints with every folder it could reach inside the test's own temporary folders.
fn contained(l: &Ledger, args: &[&str]) -> Output {
    let mut c = l.env.cmd();
    let _user = private_user(l, &mut c);
    c.args(args).env("FOOTPRINTS_TRASH_DIR", l.trash.path());
    c.output().unwrap()
}

#[test]
fn prune_json_lists_the_plan_and_where_the_archive_went() {
    let _serial = serial();
    let l = Ledger::new();
    let old = l.write("s1", "alpha", 40, b"json before\n", b"json after\n");
    let new = l.write("s2", "beta", 1, b"x\n", b"y\n");
    let before = tree(l.home());
    let out = contained(&l, &["prune", "--older-than", "30d", "--json"]);
    assert!(out.status.success());
    let dry: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON value");
    assert_eq!(dry["pruned"], false);
    assert_eq!(dry["archive_kept_in"], "none");
    assert_eq!(dry["busy"], false);
    assert_eq!(dry["plan"]["actions"], json!([old]));
    assert_eq!(dry["plan"]["sessions"][0]["session"], "s1");
    assert_eq!(dry["plan"]["sessions"][0]["agents"], json!(["alpha"]));
    assert_eq!(dry["plan"]["sessions"][0]["actions"], 1);
    let freed: BTreeSet<String> = dry["plan"]["freed_blobs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h.as_str().unwrap().to_string())
        .collect();
    let want: BTreeSet<String> = [hash(b"json before\n"), hash(b"json after\n")].into();
    assert_eq!(freed, want);
    assert_eq!(tree(l.home()), before, "a dry run changes nothing");
    assert!(l.archives().is_empty());

    let out = contained(&l, &["prune", "--older-than", "30d", "--yes", "--json"]);
    assert!(out.status.success());
    let done: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON value");
    assert_eq!(done["pruned"], true);
    assert_eq!(done["archive_kept_in"], "folder");
    assert_eq!(done["plan"]["actions"], json!([old]));
    let archive = PathBuf::from(done["archive_path"].as_str().unwrap());
    assert_eq!(l.archives(), std::slice::from_ref(&archive));
    assert_eq!(archive_ids(&archive), [old]);
    assert_eq!(l.ids(), [new]);
}

#[test]
fn a_killed_run_keeps_its_session_however_old() {
    let _serial = serial();
    let l = Ledger::new();
    let staging = tempfile::tempdir().unwrap();
    let (killed, beside) = {
        let store = l.store();
        let mut run = Action::new("demo", "killed", Kind::Command, "sh agent.sh");
        run.time_ms = now_ms() - 400 * DAY_MS;
        run.status = Status::Pending;
        run.staging = Some(staging.path().display().to_string());
        let killed = store.insert(&run).unwrap();
        drop(store);
        (
            killed,
            l.write("killed", "demo", 400, b"k before\n", b"k after\n"),
        )
    };
    let done = l.write("s1", "demo", 40, b"a\n", b"b\n");
    let out = l.prune_ok(&["--all", "--yes"]);
    assert!(
        out.contains(
            "Kept 1 session(s) still being recorded: killed. A killed run is recorded by \
             `footprints recover`."
        ),
        "{out}"
    );
    assert_eq!(l.ids(), [killed, beside]);
    assert_eq!(archive_ids(&l.archives()[0]), [done]);
    assert!(blob_path(l.home(), &hash(b"k after\n")).exists());
    assert!(
        staging.path().exists(),
        "prune never touches a staging folder"
    );
}

#[test]
fn more_than_twenty_sessions_are_summarised() {
    let _serial = serial();
    let l = Ledger::new();
    for n in 0..23 {
        let body = format!("session {n}\n");
        l.write(&format!("s{n:02}"), "demo", 40, body.as_bytes(), b"after\n");
    }
    let out = l.prune_ok(&["--all"]);
    assert!(
        out.contains("Would prune 23 action(s) in 23 session(s)"),
        "{out}"
    );
    assert!(
        out.contains("\nand 3 more session(s); --json lists them all\n"),
        "{out}"
    );
    let shown = out.lines().filter(|x| x.starts_with('s')).count();
    assert_eq!(shown, 20, "{out}");
    assert!(out.contains("s19 ") && !out.contains("s20 "), "{out}");
    let json = contained(&l, &["prune", "--all", "--json"]);
    let v: Value = serde_json::from_slice(&json.stdout).unwrap();
    assert_eq!(v["plan"]["sessions"].as_array().unwrap().len(), 23);
    // twenty or fewer need no summary line
    l.prune_ok(&["--session", "s00", "--yes"]);
    l.prune_ok(&["--session", "s01", "--yes"]);
    l.prune_ok(&["--session", "s02", "--yes"]);
    let out = l.prune_ok(&["--all"]);
    assert!(out.contains("in 20 session(s)"), "{out}");
    assert!(!out.contains("more session(s)"), "{out}");
}

/// runs `footprints import` on a path that is not an archive at all and checks it failed with
/// exit status 1 (a wrong path, not a refusal) and wrote nothing: the ledger and the blob
/// store are byte for byte what they were.
fn assert_import_error(l: &Ledger, archive: &Path, what: &str) -> String {
    let before = tree(l.home());
    let ids = l.ids();
    let out = contained(l, &["import", archive.to_str().unwrap()]);
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert_eq!(out.status.code(), Some(1), "{what}: {err}");
    assert!(out.stdout.is_empty(), "{what}");
    assert_eq!(tree(l.home()), before, "{what}: nothing may be written");
    assert_eq!(l.ids(), ids, "{what}");
    err
}

#[test]
fn import_refuses_a_folder_that_is_not_an_archive() {
    let _serial = serial();
    let l = Ledger::new();
    l.write("s1", "demo", 1, b"a\n", b"b\n");
    let empty = tempfile::tempdir().unwrap();
    fs::create_dir_all(empty.path().join("blobs/ab")).unwrap();
    let err = assert_import_error(&l, empty.path(), "an empty folder");
    assert!(
        err.contains("is not a pruned archive: it has no ledger.db"),
        "{err}"
    );
    let missing = empty.path().join("never-made");
    let err = assert_import_error(&l, &missing, "a missing folder");
    assert!(err.contains("has no ledger.db"), "{err}");
}

#[test]
fn import_refuses_the_data_folder_itself() {
    let _serial = serial();
    let l = Ledger::new();
    l.write("s1", "demo", 1, b"a\n", b"b\n");
    let err = assert_refused(&l, l.home(), &[], "the data folder");
    assert!(
        err.contains("refused: that folder is the data directory itself. Nothing was imported"),
        "{err}"
    );
    // the same folder named another way is still the data folder
    let other = l.home().join("blobs").join("..");
    let err = assert_refused(&l, &other, &[], "the data folder through ..");
    assert!(
        err.contains("that folder is the data directory itself"),
        "{err}"
    );
}

#[test]
fn import_refuses_another_schema() {
    let _serial = serial();
    let l = Ledger::new();
    let archive = honest_archive(&l);
    let work = tempfile::tempdir().unwrap();
    for version in [1, 3] {
        let a = work.path().join(format!("schema-{version}"));
        copy_archive(&archive, &a);
        sql(&a, &format!("PRAGMA user_version = {version}"));
        let err = assert_refused(&l, &a, &[], &format!("schema {version}"));
        assert!(
            err.contains(&format!(
                "the archive uses ledger schema {version} and this footprints uses 2, so it \
                 cannot be imported by this version. Nothing was imported"
            )),
            "{err}"
        );
    }
    // the archive itself still goes in
    l.env.ok(&["import", archive.to_str().unwrap()]);
    assert_eq!(l.ids().len(), 2);
}

#[test]
fn import_json_reports_every_count() {
    let _serial = serial();
    let l = Ledger::new();
    let archive = honest_archive(&l);
    fs::remove_file(blob_path(&archive, &hash(b"archived after\n"))).unwrap();
    let out = contained(&l, &["import", archive.to_str().unwrap(), "--json"]);
    assert!(
        out.status.success(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
    let v: Value = serde_json::from_slice(&out.stdout).expect("stdout is one JSON value");
    assert_eq!(
        v,
        json!({ "actions": 1, "sessions": 1, "blobs_added": 1, "blobs_missing": 1 })
    );
    assert!(blob_path(l.home(), &hash(b"archived before\n")).exists());
    assert_eq!(l.ids().len(), 2);
}

/// a prune with no FOOTPRINTS_TRASH_DIR, so the archive goes to the system Trash. Only Linux
/// lets the Trash be pointed at a temporary folder (through XDG_DATA_HOME), so this never runs
/// anywhere else.
#[cfg(target_os = "linux")]
fn prune_to_xdg(l: &Ledger, xdg: &Path, user: &Path) -> Output {
    let mut c = l.env.cmd();
    c.args(["prune", "--session", "s1", "--yes"])
        .env_remove("FOOTPRINTS_TRASH_DIR")
        .env("HOME", user)
        .env("USERPROFILE", user)
        .env("XDG_DATA_HOME", xdg);
    c.output().unwrap()
}

#[cfg(target_os = "linux")]
#[test]
fn prune_moves_the_archive_to_an_xdg_trash() {
    let _serial = serial();
    let l = Ledger::new();
    let old = l.write("s1", "demo", 40, b"xdg before\n", b"xdg after\n");
    let new = l.write("s2", "demo", 1, b"x\n", b"y\n");
    let original = l.env.log();
    // in the same temporary folder as the data folder, so the Trash is on the same file system
    // and the trash crate tries no other
    let user = tempfile::tempdir().unwrap();
    let user = user.path();
    let xdg = user.join("xdg");
    fs::create_dir_all(&xdg).unwrap();
    let out = prune_to_xdg(&l, &xdg, user);
    let text = String::from_utf8_lossy(&out.stdout);
    assert!(
        out.status.success(),
        "{text}{}",
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(
        text.contains("are archived as footprints-pruned-"),
        "{text}"
    );
    assert!(text.contains("in the Trash"), "{text}");
    assert_eq!(l.ids(), [new]);
    let files: Vec<PathBuf> = fs::read_dir(xdg.join("Trash/files"))
        .unwrap()
        .map(|e| e.unwrap().path())
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    let archive = &files[0];
    let name = archive.file_name().unwrap().to_string_lossy().into_owned();
    assert!(name.starts_with("footprints-pruned-"), "{name}");
    assert!(
        xdg.join("Trash/info")
            .join(format!("{name}.trashinfo"))
            .exists()
    );
    assert_eq!(archive_ids(archive), [old]);
    l.env.ok(&["import", archive.to_str().unwrap()]);
    assert_eq!(l.env.log(), original);
}

#[cfg(target_os = "linux")]
#[test]
fn a_trash_that_cannot_be_written_suggests_permanent_at_the_command_line() {
    let _serial = serial();
    let l = Ledger::new();
    let old = l.write("s1", "demo", 40, b"stuck before\n", b"stuck after\n");
    // in the same temporary folder as the data folder, so the Trash is on the same file system
    // and the trash crate tries no other
    let user = tempfile::tempdir().unwrap();
    let user = user.path();
    let xdg = user.join("xdg");
    fs::create_dir_all(&xdg).unwrap();
    // a file where the Trash folder should be, which no account can write into, root included
    fs::write(xdg.join("Trash"), "not a folder").unwrap();
    let before = tree(l.home());
    let out = prune_to_xdg(&l, &xdg, user);
    let err = String::from_utf8_lossy(&out.stderr);
    assert_eq!(out.status.code(), Some(3), "{err}");
    assert!(
        err.contains("refused: the archive could not be moved to the Trash: "),
        "{err}"
    );
    assert!(
        err.contains(
            "Nothing was pruned. Set FOOTPRINTS_TRASH_DIR to a folder to keep archives there \
             instead. Run again with --permanent to delete without an archive"
        ),
        "{err}"
    );
    assert_eq!(tree(l.home()), before);
    assert_eq!(l.ids(), [old]);
    assert_eq!(fs::read(xdg.join("Trash")).unwrap(), b"not a folder");
}
