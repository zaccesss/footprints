//! capture tier 2: `footprints run`, a wrapper that works for any agent.
//!
//! before the child starts, every file under the watched directory is cloned into a staging
//! area. On APFS and on reflink file systems a clone shares blocks with the original, so this
//! costs almost nothing until a file changes; Windows and other file systems get a plain copy.
//! While the child runs a notify watcher (FSEvents on macOS, inotify on Linux,
//! ReadDirectoryChangesW on Windows) notes every touched path. Afterwards a rescan finds every
//! created, changed and deleted file and records it with its pre-image and post-image.
//!
//! the staging path and the list of files are saved on the pending command before the child
//! starts. If the wrapper is killed, `footprints recover` (also run at the start of every
//! `footprints run`) records the changes from that staging area later.

use crate::output::sanitise;
use crate::snapshot::{self, Before, Manifest};
use crate::store::{Action, Kind, Status, Store, now_ms};
use anyhow::{Context, Result, bail};
use notify::{RecursiveMode, Watcher};
use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

#[derive(Debug, Default, Clone)]
pub struct RunOptions {
    pub agent: Option<String>,
    pub session: Option<String>,
    pub dir: Option<PathBuf>,
    pub intent: Option<String>,
    pub command: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct RunOutcome {
    pub exit_code: i32,
    pub session: String,
    pub command_id: i64,
    pub changes: Vec<i64>,
    pub events: usize,
}

/// FSEvents batches notifications with a short latency, so the watcher is given a moment to
/// deliver the last events after the child exits.
const SETTLE: Duration = Duration::from_millis(300);

/// a staging area that no pending command refers to is only removed once it is this old, so a
/// run that is still starting up is never disturbed.
const STALE_STAGING: Duration = Duration::from_secs(3600);

pub fn run(store: &Store, opts: &RunOptions) -> Result<RunOutcome> {
    if opts.command.is_empty() {
        bail!("no command given. Usage: footprints run [--agent NAME] -- <command...>");
    }
    for r in recover(store)? {
        eprintln!("footprints: {r}");
    }
    let root = match &opts.dir {
        Some(d) => d.clone(),
        None => std::env::current_dir()?,
    };
    let root = crate::platform::canonical(&root).with_context(|| {
        format!(
            "watched directory {} does not exist",
            sanitise(&root.to_string_lossy())
        )
    })?;
    let excl = snapshot::exclusions(store);
    if excl.iter().any(|x| root.starts_with(x)) {
        bail!("the watched directory is inside the footprints data directory");
    }
    let _lock = RootLock::take(store, &root)?;
    let before = snapshot::walk(&root, &excl, snapshot::max_files())?;
    if before.truncated {
        bail!(
            "{} holds more than {} files, so a reliable pre-image cannot be taken. Pick a \
             narrower --dir or raise FOOTPRINTS_MAX_FILES",
            sanitise(&root.to_string_lossy()),
            snapshot::max_files()
        );
    }

    let agent = opts.agent.clone().unwrap_or_else(|| {
        Path::new(&opts.command[0])
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "unknown".into())
    });
    let session = opts.session.clone().unwrap_or_else(|| {
        let seed = format!("{}-{}", now_ms(), std::process::id());
        format!("run-{}", &blake3::hash(seed.as_bytes()).to_hex()[..8])
    });

    let staging_root = store.home().join("staging");
    crate::store::private_dir_all(&staging_root)?;
    let staging = staging_root.join(format!("{}-{}", std::process::id(), now_ms()));
    crate::store::private_dir_all(&staging)?;
    stage(&root, &staging, &before.files)?;

    let manifest = Manifest::from_walk(&root, &before);
    let mut cmd_action = Action::new(&agent, &session, Kind::Command, &shell_join(&opts.command));
    cmd_action.status = Status::Pending;
    cmd_action.tool = Some("run".into());
    cmd_action.cwd = Some(root.to_string_lossy().into_owned());
    cmd_action.intent = opts.intent.clone();
    cmd_action.manifest_hash = Some(store.blobs.put(&serde_json::to_vec(&manifest)?)?);
    cmd_action.staging = Some(staging.to_string_lossy().into_owned());
    cmd_action.id = store.insert(&cmd_action)?;

    let hints: Arc<Mutex<HashSet<PathBuf>>> = Arc::default();
    let events = Arc::new(Mutex::new(0usize));
    let watcher = start_watcher(&root, hints.clone(), events.clone());

    // dropped on every way out, so a waiting console close handler is never left hanging
    let _finished = Finished;
    let status = {
        let _guard = crate::signals::ChildGuard::new();
        let mut child = Command::new(&opts.command[0]);
        child
            .args(&opts.command[1..])
            .current_dir(&root)
            .env("FOOTPRINTS_SESSION", &session);
        restore_umask(&mut child);
        child
            .status()
            .with_context(|| format!("starting {}", sanitise(&opts.command[0])))
    };

    let status = match status {
        Ok(s) => s,
        Err(e) => {
            drop(watcher);
            remove_staging(store.home(), &staging);
            // a command that never started changed nothing, so its pending entry would only
            // mislead
            store.delete(cmd_action.id)?;
            return Err(e);
        }
    };
    std::thread::sleep(SETTLE);
    drop(watcher);
    let hinted = hints.lock().unwrap().clone();
    let n_events = *events.lock().unwrap();
    let code = exit_code(&status);
    let changes = finish(
        store,
        &mut cmd_action,
        &manifest,
        &staging,
        &hinted,
        &format!("exit status {code}; "),
        &format!(" from {n_events} filesystem event(s)"),
    )?;
    Ok(RunOutcome {
        exit_code: code,
        session,
        command_id: cmd_action.id,
        changes,
        events: n_events,
    })
}

/// tells a waiting Windows console close handler the record is written once it is dropped,
/// whether `finish` succeeded or not.
struct Finished;

impl Drop for Finished {
    fn drop(&mut self) {
        crate::signals::mark_finished();
    }
}

/// compares the watched directory with its staged copy, records every change under the
/// command, marks the command recorded and removes the staging area.
fn finish(
    store: &Store,
    cmd: &mut Action,
    manifest: &Manifest,
    staging: &Path,
    hints: &HashSet<PathBuf>,
    note_prefix: &str,
    note_suffix: &str,
) -> Result<Vec<i64>> {
    let excl = snapshot::exclusions(store);
    let root = &manifest.root;
    let after = snapshot::walk(root, &excl, usize::MAX)?;
    let before_meta = manifest.metas();
    let mut paths: BTreeSet<PathBuf> = snapshot::candidates(&before_meta, &manifest.links, &after)
        .into_iter()
        .collect();
    // a file rewritten with the same size inside one mtime tick only shows up as an event
    for h in hints {
        if before_meta.contains_key(h) || after.files.contains_key(h) {
            paths.insert(h.clone());
        }
    }
    let opaque_moved = snapshot::opaque_changed(&manifest.opaque, &after.opaque);
    let mut found = Vec::new();
    let mut unseen = snapshot::Unseen::default();
    for path in paths {
        let before = if let Some(meta) = before_meta.get(&path) {
            let rel = path.strip_prefix(root).unwrap_or(&path);
            let copy = staging.join(rel);
            let stored = if meta.size <= snapshot::max_file_bytes() && copy.is_file() {
                match staged_bytes(&copy) {
                    Ok(bytes) => Some(store.blobs.put(&bytes)?),
                    // a copy cloned with mode 000 can never be read back, so only this file
                    // loses its pre-image and its change is recorded as one that cannot be
                    // undone. Any other failure (a read error, a full disk) may pass, so the
                    // run is left pending with its staging area for a later recover
                    Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => None,
                    Err(e) => {
                        return Err(anyhow::Error::new(e).context(format!(
                            "reading the staged copy {}",
                            sanitise(&copy.to_string_lossy())
                        )));
                    }
                }
            } else {
                None
            };
            Before::File {
                meta: *meta,
                stored,
            }
        } else if let Some(t) = manifest.links.get(&path) {
            Before::Link(t.clone())
        } else {
            Before::Absent
        };
        match snapshot::change_action(store, cmd, &path, before, opaque_moved) {
            Ok(Some(mut a)) => {
                a.tool = Some("run".into());
                found.push(a);
            }
            Ok(None) => {}
            Err(e) => unseen.take(&path, e, &after.opaque)?,
        }
    }
    cmd.status = Status::Recorded;
    cmd.end_time_ms = Some(now_ms());
    cmd.staging = None;
    let mut note = format!(
        "{note_prefix}{} file change(s) recorded under {}{note_suffix}; changes outside it were \
         not captured",
        found.len(),
        root.display()
    );
    for g in unseen.notes() {
        note.push_str("; ");
        note.push_str(&g);
    }
    cmd.note = Some(note);
    // the rows and the finished command go in together, so a finish that fails part-way
    // leaves the command pending with no rows and a later recover never inserts them twice
    let changes = store.batch(|s| {
        let ids = found
            .iter()
            .map(|a| s.insert(a))
            .collect::<Result<Vec<_>>>()?;
        s.save(cmd)?;
        Ok(ids)
    })?;
    remove_staging(store.home(), staging);
    Ok(changes)
}

/// the bytes of a staged copy. Tests stand in a failed read here.
fn staged_bytes(copy: &Path) -> std::io::Result<Vec<u8>> {
    #[cfg(test)]
    if let Some(kind) = seam::READ_FAULT.with(|c| c.get()) {
        return Err(kind.into());
    }
    fs::read(copy)
}

#[cfg(test)]
mod seam {
    use std::cell::Cell;

    thread_local! {
        /// the error every read of a staged copy fails with on this thread, when set
        pub static READ_FAULT: Cell<Option<std::io::ErrorKind>> = const { Cell::new(None) };
    }
}

/// footprints runs with umask 077 so nothing it writes is ever readable by others, but the
/// command it wraps must create files exactly as it would without footprints. The inherited
/// mask is put back between fork and exec. umask is async-signal-safe and the closure neither
/// allocates nor locks, as `pre_exec` requires.
#[cfg(unix)]
fn restore_umask(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    let Some(mask) = crate::store::inherited_umask() else {
        return;
    };
    let mask = mask as libc::mode_t;
    // SAFETY: the closure only calls umask, which is async-signal-safe
    unsafe {
        cmd.pre_exec(move || {
            libc::umask(mask);
            Ok(())
        });
    }
}

#[cfg(not(unix))]
fn restore_umask(_cmd: &mut Command) {}

/// true only for a real folder (not a link) directly inside `<home>/staging`. A staging path
/// comes from the ledger, which an imported archive or a damaged row could fill with any
/// path, so nothing outside the staging folder is ever read, waited on or removed.
pub(crate) fn is_own_staging(home: &Path, staging: &Path) -> bool {
    let Ok(md) = fs::symlink_metadata(staging) else {
        return false;
    };
    if !md.is_dir() {
        return false;
    }
    let (Some(parent), Ok(root)) = (
        staging.parent(),
        crate::platform::canonical(&home.join("staging")),
    ) else {
        return false;
    };
    crate::platform::canonical(parent).is_ok_and(|p| p == root)
}

/// the only place a staging folder is removed.
fn remove_staging(home: &Path, staging: &Path) {
    if is_own_staging(home, staging) {
        let _ = fs::remove_dir_all(staging);
    }
}

/// records unfinished runs whose wrapper is gone, then removes staging areas nothing refers
/// to. Returns a line for each run it recovered or had to leave for later.
pub fn recover(store: &Store) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut referenced: HashSet<PathBuf> = HashSet::new();
    for mut cmd in store.unfinished_runs()? {
        let Some(staging) = cmd.staging.clone().map(PathBuf::from) else {
            continue;
        };
        let own = is_own_staging(store.home(), &staging);
        if own && pid_of(&staging).is_some_and(crate::platform::process_alive) {
            referenced.insert(staging);
            continue;
        }
        let read = cmd
            .manifest_hash
            .as_deref()
            .filter(|_| own)
            .map(|h| store.blobs.get(h));
        if let Some(Err(e)) = &read
            && crate::blob::over_cap(e).is_some()
        {
            // the manifest is there, but this process was told not to read a blob of its
            // size. The staging area is the only copy of what the files held before the run,
            // so the command and its folder are left for a recover that can read the manifest
            referenced.insert(staging);
            out.push(format!(
                "#{} was left for a later recover: its manifest cannot be read ({e:#}). Its \
                 staging area is kept. Unset {} or raise it, then run `footprints recover` again",
                cmd.id,
                crate::blob::MAX_BLOB_BYTES_VAR
            ));
            continue;
        }
        let manifest: Option<Manifest> = read
            .and_then(|r| r.ok())
            .and_then(|b| serde_json::from_slice(&b).ok());
        let Some(manifest) = manifest else {
            cmd.status = Status::Recorded;
            cmd.staging = None;
            cmd.note = Some(
                "the wrapper stopped before recording and its staging area is gone, so the file \
                 changes of this command are unknown"
                    .into(),
            );
            store.save(&cmd)?;
            out.push(format!(
                "#{} could not be recovered: staging area missing",
                cmd.id
            ));
            continue;
        };
        let id = cmd.id;
        let finished = finish(
            store,
            &mut cmd,
            &manifest,
            &staging,
            &HashSet::new(),
            "recovered after the wrapper stopped early, exit status unknown; ",
            "",
        );
        match finished {
            Ok(changes) => out.push(format!(
                "recovered #{id} from an interrupted run with {} file change(s)",
                changes.len()
            )),
            // one run that cannot be finished must never stop the runs after it, nor the
            // command that called this. It wrote nothing, so a later recover tries it again
            Err(e) => {
                referenced.insert(staging);
                out.push(format!(
                    "#{id} was left for a later recover: {}. Its staging area is kept. Run \
                     `footprints recover` again once that is fixed",
                    sanitise(&format!("{e:#}"))
                ));
            }
        }
    }
    clean_stale_staging(store.home(), &referenced);
    Ok(out)
}

/// the process id of the wrapper that owns a staging area, taken from its name.
pub(crate) fn staging_pid(staging: &Path) -> Option<u32> {
    pid_of(staging)
}

fn pid_of(staging: &Path) -> Option<u32> {
    staging
        .file_name()?
        .to_str()?
        .split('-')
        .next()?
        .parse()
        .ok()
}

/// removes old staging areas left by a run whose ledger entry no longer refers to them.
fn clean_stale_staging(home: &Path, referenced: &HashSet<PathBuf>) {
    let Ok(entries) = fs::read_dir(home.join("staging")) else {
        return;
    };
    for e in entries.flatten() {
        let path = e.path();
        if referenced.contains(&path) || pid_of(&path).is_some_and(crate::platform::process_alive) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| t.elapsed().ok())
            .is_some_and(|age| age > STALE_STAGING);
        if old {
            remove_staging(home, &path);
        }
    }
}

/// one lock file per running wrapper, holding the root it watches. Two runs over the same or
/// nested directories would each record the other's changes, so the second one refuses.
struct RootLock {
    path: PathBuf,
}

impl RootLock {
    fn take(store: &Store, root: &Path) -> Result<RootLock> {
        let dir = store.home().join("locks");
        crate::store::private_dir_all(&dir)?;
        let _guard = DirLock::take(&dir.join(".guard"))?;
        for e in fs::read_dir(&dir)?.flatten() {
            let p = e.path();
            if p.extension().and_then(|x| x.to_str()) != Some("lock") {
                continue;
            }
            let Some(pid) = p
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            if !crate::platform::process_alive(pid) {
                let _ = fs::remove_file(&p);
                continue;
            }
            let other = PathBuf::from(fs::read_to_string(&p).unwrap_or_default().trim());
            // a lock file written by hand or before paths were normalised still compares
            let other = crate::platform::normalise(&other);
            if other.as_os_str().is_empty() {
                continue;
            }
            if crate::platform::key_starts_with(&other, root)
                || crate::platform::key_starts_with(root, &other)
            {
                bail!(
                    "another footprints run (process {pid}) is already watching {}, which \
                     overlaps {}. Wait for it to finish or pick a separate --dir",
                    sanitise(&other.to_string_lossy()),
                    sanitise(&root.to_string_lossy())
                );
            }
        }
        let path = dir.join(format!("{}.lock", std::process::id()));
        crate::store::write_private(&path, root.to_string_lossy().as_bytes())?;
        Ok(RootLock { path })
    }
}

impl Drop for RootLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

/// an exclusive advisory lock held while the lock directory is read and written, so two runs
/// starting together cannot both see the other as absent.
/// `File::lock` is `flock` on Unix and `LockFileEx` on Windows. The lock is released
/// when the file is closed, so a wrapper that is killed never leaves it held.
pub(crate) struct DirLock {
    _file: fs::File,
}

impl DirLock {
    pub(crate) fn take(path: &Path) -> Result<DirLock> {
        let file = crate::store::open_private(
            crate::store::private_options()
                .create(true)
                .truncate(false)
                .write(true),
            path,
        )?;
        file.lock()
            .with_context(|| format!("could not lock {}", path.display()))?;
        Ok(DirLock { _file: file })
    }

    /// None when another process holds the lock.
    pub(crate) fn try_take(path: &Path) -> Result<Option<DirLock>> {
        let file = crate::store::open_private(
            crate::store::private_options()
                .create(true)
                .truncate(false)
                .write(true),
            path,
        )?;
        match file.try_lock() {
            Ok(()) => Ok(Some(DirLock { _file: file })),
            Err(fs::TryLockError::WouldBlock) => Ok(None),
            Err(fs::TryLockError::Error(e)) => {
                Err(e).with_context(|| format!("could not lock {}", path.display()))
            }
        }
    }
}

/// copies every file into the staging area. Files that are too large or unreadable are left
/// out and later recorded as not reversible.
fn stage(root: &Path, staging: &Path, files: &BTreeMap<PathBuf, snapshot::Meta>) -> Result<()> {
    let max = snapshot::max_file_bytes();
    for (path, meta) in files {
        if meta.size > max {
            continue;
        }
        let rel = path.strip_prefix(root).unwrap_or(path);
        let dest = staging.join(rel);
        if let Some(dir) = dest.parent() {
            crate::store::private_dir_all(dir)?;
        }
        if crate::platform::clone_or_copy(path, &dest).is_ok() {
            narrow_copy(&dest);
        }
    }
    Ok(())
}

/// a clone or copy carries the source file's mode, so a staged copy of a readable file would
/// be readable by others too. The copy is opened without following a link, so a staged link
/// never passes the change on to the file it points at.
fn narrow_copy(dest: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        let f = fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(dest);
        if let Ok(f) = f
            && f.metadata().is_ok_and(|m| m.is_file())
        {
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
    }
    #[cfg(not(unix))]
    let _ = dest;
}

fn start_watcher(
    root: &Path,
    hints: Arc<Mutex<HashSet<PathBuf>>>,
    events: Arc<Mutex<usize>>,
) -> Option<notify::RecommendedWatcher> {
    let (tx, rx) = mpsc::channel::<notify::Result<notify::Event>>();
    let mut w = match notify::recommended_watcher(tx) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("footprints: file watcher unavailable ({e}); relying on the rescan");
            return None;
        }
    };
    if let Err(e) = w.watch(root, RecursiveMode::Recursive) {
        eprintln!(
            "footprints: could not watch {} ({e}); relying on the rescan",
            sanitise(&root.to_string_lossy())
        );
        return None;
    }
    std::thread::spawn(move || {
        // the loop ends when the watcher is dropped and the channel closes
        for ev in rx.into_iter().flatten() {
            *events.lock().unwrap() += 1;
            let mut h = hints.lock().unwrap();
            for p in ev.paths {
                h.insert(p);
            }
        }
    });
    Some(w)
}

fn exit_code(status: &std::process::ExitStatus) -> i32 {
    if let Some(c) = status.code() {
        return c;
    }
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        if let Some(sig) = status.signal() {
            return 128 + sig;
        }
    }
    1
}

/// quotes arguments only where a shell would split them, so the log shows a command that can
/// be pasted back into a terminal.
pub fn shell_join(args: &[String]) -> String {
    args.iter()
        .map(|a| {
            let plain = !a.is_empty()
                && a.chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-_./=:,+@%".contains(c));
            if plain {
                a.clone()
            } else {
                format!("'{}'", a.replace('\'', r"'\''"))
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shell_join_quotes_only_when_needed() {
        let args: Vec<String> = ["sh", "-c", "echo 'hi' > a.txt"]
            .iter()
            .map(|s| s.to_string())
            .collect();
        assert_eq!(shell_join(&args), r#"sh -c 'echo '\''hi'\'' > a.txt'"#);
    }

    #[test]
    fn pid_of_reads_the_process_id_at_the_start_of_a_staging_name() {
        assert_eq!(
            pid_of(Path::new("/h/staging/4321-1700000000000")),
            Some(4321)
        );
        assert_eq!(pid_of(Path::new("4321")), Some(4321));
        for bad in ["/h/staging/abc-1", "/h/staging/-1", "/h/staging/", "", "/"] {
            assert_eq!(pid_of(Path::new(bad)), None, "{bad:?}");
        }
        assert_eq!(staging_pid(Path::new("/h/staging/7-8")), Some(7));
    }

    /// a staging area is removed only when nothing refers to it, its process is gone and it
    /// is older than an hour. Setting the age of a folder needs a handle on it, which std
    /// gives on Unix only.
    #[cfg(unix)]
    #[test]
    fn clean_stale_staging_removes_only_old_unreferenced_areas_of_dead_processes() {
        let home = tempfile::tempdir().unwrap();
        let staging = home.path().join("staging");
        fs::create_dir(&staging).unwrap();
        // far above any real process id, so no process has it. Spawning a real process here
        // could hand another test's ledger lock to the child between fork and exec
        let dead = 999_999_999u32;
        assert!(!crate::platform::process_alive(dead));
        let old = std::time::SystemTime::now() - Duration::from_secs(2 * 3600);
        let make = |name: String, aged: bool| {
            let p = staging.join(name);
            fs::create_dir(&p).unwrap();
            fs::write(p.join("copy.txt"), "staged\n").unwrap();
            if aged {
                fs::File::open(&p).unwrap().set_modified(old).unwrap();
            }
            p
        };
        let gone = make(format!("{dead}-1"), true);
        let young = make(format!("{dead}-2"), false);
        let live = make(format!("{}-3", std::process::id()), true);
        let kept = make(format!("{dead}-4"), true);
        let referenced: HashSet<PathBuf> = [kept.clone()].into_iter().collect();
        clean_stale_staging(home.path(), &referenced);
        assert!(!gone.exists(), "an old area of a dead process is removed");
        for p in [&young, &live, &kept] {
            assert_eq!(
                fs::read(p.join("copy.txt")).unwrap(),
                b"staged\n",
                "{}",
                p.display()
            );
        }
    }

    /// a run of `before` over a file, staged and pending, whose command then wrote `after`.
    struct Staged {
        _dir: tempfile::TempDir,
        store: Store,
        cmd: Action,
        manifest: Manifest,
        staging: PathBuf,
        file: PathBuf,
    }

    fn staged(before: &str, after: &str) -> Staged {
        let dir = tempfile::tempdir().unwrap();
        let root = crate::platform::canonical(dir.path()).unwrap().join("root");
        fs::create_dir_all(&root).unwrap();
        let file = root.join("f.txt");
        fs::write(&file, before).unwrap();
        let store = Store::open(&dir.path().join("home")).unwrap();
        let walked = snapshot::walk(&root, &[], 100).unwrap();
        let staging = store.home().join("staging").join("1-1");
        crate::store::private_dir_all(&staging).unwrap();
        stage(&root, &staging, &walked.files).unwrap();
        let manifest = Manifest::from_walk(&root, &walked);
        let mut cmd = Action::new("t", "s", Kind::Command, "sh agent.sh");
        cmd.status = Status::Pending;
        cmd.staging = Some(staging.to_string_lossy().into_owned());
        cmd.id = store.insert(&cmd).unwrap();
        fs::write(&file, after).unwrap();
        Staged {
            _dir: dir,
            store,
            cmd,
            manifest,
            staging,
            file,
        }
    }

    fn finish_with(s: &mut Staged, fault: Option<std::io::ErrorKind>) -> Result<Vec<i64>> {
        seam::READ_FAULT.with(|c| c.set(fault));
        let out = finish(
            &s.store,
            &mut s.cmd,
            &s.manifest,
            &s.staging,
            &HashSet::new(),
            "",
            "",
        );
        seam::READ_FAULT.with(|c| c.set(None));
        out
    }

    #[test]
    fn a_staged_copy_that_fails_to_read_leaves_the_run_for_a_later_recover() {
        let mut s = staged("before\n", "after\n");
        let err = finish_with(&mut s, Some(std::io::ErrorKind::Other)).unwrap_err();
        assert!(
            format!("{err:#}").contains("reading the staged copy"),
            "{err:#}"
        );
        // nothing is recorded and the only copy of the old contents is kept
        let stored = s.store.require(s.cmd.id).unwrap();
        assert_eq!(stored.status, Status::Pending);
        assert!(s.store.children(s.cmd.id).unwrap().is_empty());
        assert!(s.staging.join("f.txt").is_file());

        // the recover that follows can read it and records an edit that can be undone
        let mut cmd = s.store.require(s.cmd.id).unwrap();
        std::mem::swap(&mut s.cmd, &mut cmd);
        let ids = finish_with(&mut s, None).unwrap();
        assert_eq!(ids.len(), 1);
        let row = s.store.require(ids[0]).unwrap();
        assert!(row.reversible, "{row:?}");
        let pre = s.store.blobs.get(row.pre_hash.as_deref().unwrap()).unwrap();
        assert_eq!(pre, b"before\n");
        assert_eq!(fs::read(&s.file).unwrap(), b"after\n");
    }

    #[test]
    fn a_staged_copy_that_cannot_be_read_only_costs_its_own_pre_image() {
        let mut s = staged("before\n", "after\n");
        let ids = finish_with(&mut s, Some(std::io::ErrorKind::PermissionDenied)).unwrap();
        assert_eq!(ids.len(), 1);
        let row = s.store.require(ids[0]).unwrap();
        assert_eq!(row.kind, Kind::FileWrite);
        assert!(!row.reversible, "{row:?}");
        assert!(row.pre_hash.is_none());
        assert_eq!(s.store.require(s.cmd.id).unwrap().status, Status::Recorded);
    }
}
