//! reversing recorded file actions.
//!
//! an undo only goes ahead when the file still matches the recorded post-image. Anything else
//! means someone changed the file since. Overwriting that silently would lose work.

use crate::output::sanitise;
use crate::snapshot::{self, Image};
use crate::store::{Action, Filter, Kind, Status, Store, now_ms};
use anyhow::{Context, Result};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub const UNDO_AGENT: &str = "footprints";

/// an undo that was declined on purpose. The CLI exits with status 3 for these so scripts can
/// tell a refusal from a crash.
#[derive(Debug)]
pub struct Refused(pub String);

impl fmt::Display for Refused {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Refused {}

/// how one undo command behaves.
#[derive(Debug, Clone)]
pub struct UndoOpts {
    /// overwrite a conflicting change, only ever set from the command line
    pub force: bool,
    /// whether a conflict message may suggest `--force`; false for the MCP server, so an agent
    /// is never pointed at a way round the conflict check
    pub offer_force: bool,
    /// the session name the undo actions are recorded under
    pub batch: String,
}

impl UndoOpts {
    pub fn cli(force: bool) -> Self {
        UndoOpts {
            force,
            offer_force: true,
            batch: new_batch(),
        }
    }

    pub fn agent() -> Self {
        UndoOpts {
            force: false,
            offer_force: false,
            batch: new_batch(),
        }
    }
}

/// a new session name for one undo command, so the undo actions it records can be reversed
/// together without touching any other undo.
pub fn new_batch() -> String {
    let seed = format!("{}-{}", now_ms(), std::process::id());
    format!("undo-{}", &blake3::hash(seed.as_bytes()).to_hex()[..8])
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct Undone {
    pub id: i64,
    pub path: String,
    /// restored, deleted, recreated or [`ALREADY_GONE`]
    pub effect: &'static str,
    /// the new ledger entry describing the undo, which can itself be undone
    pub undo_action: i64,
    pub session: String,
    pub forced: bool,
}

/// the effect of a forced undo of a create whose file was already gone.
pub const ALREADY_GONE: &str = "already gone";

impl fmt::Display for Undone {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.effect == ALREADY_GONE {
            return write!(
                f,
                "undid #{}: nothing to remove, {} was already gone{} (recorded as #{} in session {})",
                self.id,
                sanitise(&self.path),
                if self.forced { ", forced" } else { "" },
                self.undo_action,
                sanitise(&self.session)
            );
        }
        write!(
            f,
            "undid #{}: {} {}{} (recorded as #{} in session {})",
            self.id,
            self.effect,
            sanitise(&self.path),
            if self.forced { ", forced" } else { "" },
            self.undo_action,
            sanitise(&self.session)
        )
    }
}

/// the first 12 characters of a stored hash, made safe to print. A hash read from the ledger
/// is normally hex, but slicing at a byte offset would panic on any other text, so a value
/// that cannot be cut there is shown whole.
fn short_hash(h: &str) -> Cow<'_, str> {
    sanitise(h.get(..12).unwrap_or(h))
}

/// a path or name from the ledger made safe to quote on one line.
fn q(s: &str) -> Cow<'_, str> {
    sanitise(s)
}

fn q_path(p: &Path) -> String {
    q(&p.to_string_lossy()).into_owned()
}

fn short(h: &Option<String>) -> String {
    match h {
        Some(h) => format!("blake3 {}", short_hash(h)),
        None => "not stored".into(),
    }
}

fn describe_expected(a: &Action) -> String {
    match a.post_size {
        Some(size) => format!("{} ({size} bytes)", short(&a.post_hash)),
        None => "file absent (the agent deleted it)".into(),
    }
}

fn describe_current(img: &Image) -> String {
    if !img.exists {
        return "file absent".into();
    }
    match &img.unstored {
        Some(why) => format!("present but not stored: {}", q(why)),
        None => format!("{} ({} bytes)", short(&img.hash), img.size.unwrap_or(0)),
    }
}

fn matches_post(a: &Action, current: &Image) -> bool {
    match a.post_size {
        Some(_) => {
            current.exists
                && current.unstored.is_none()
                && current.hash.is_some()
                && current.hash == a.post_hash
        }
        None => !current.exists,
    }
}

/// why this action can never be undone. None means it can be.
fn not_undoable(a: &Action) -> Option<String> {
    if !a.kind.is_file() {
        return Some(match a.kind {
            Kind::Network => format!(
                "#{} is a network call. Network calls cannot be undone: the data has already left the machine",
                a.id
            ),
            _ => format!(
                "#{} is a shell command. A command cannot be undone as a whole; undo the file changes listed under it instead (footprints show {})",
                a.id, a.id
            ),
        });
    }
    match a.status {
        Status::Undone => {
            return Some(match a.undone_by {
                Some(by) => format!("#{} was already undone (see #{by})", a.id),
                None => format!("#{} was already undone", a.id),
            });
        }
        Status::Pending => {
            return Some(format!(
                "#{} has no post-image yet: the tool call may have been denied or may still be running",
                a.id
            ));
        }
        Status::Recorded => {}
    }
    if !a.reversible {
        return Some(format!(
            "#{} is marked not reversible: {}",
            a.id,
            q(a.note.as_deref().unwrap_or("its pre-image was not stored"))
        ));
    }
    None
}

fn conflict_message(a: &Action, current: &Image, offer_force: bool) -> String {
    let advice = if !offer_force {
        "Forcing is only available from the command line".to_string()
    } else if a.pre_size.is_none() && !current.exists {
        // the created file is already gone, so a forced undo has nothing to remove or store
        // and records a step that cannot itself be undone
        format!(
            "The file is already gone. Run `footprints undo {} --force` to mark #{} undone; it \
             changes nothing on disk and cannot itself be undone",
            a.id, a.id
        )
    } else if current.recoverable() {
        format!(
            "Run `footprints undo {} --force` to overwrite it with the pre-image. The current \
             contents are stored first, so that undo can itself be undone",
            a.id
        )
    } else {
        format!(
            "--force is not available because the current contents cannot be stored first ({}). \
             Move the file aside by hand if the pre-image should win",
            q(current.unstored.as_deref().unwrap_or("unknown reason"))
        )
    };
    format!(
        "conflict: {} changed after #{} was recorded\n  recorded post-image: {}\n  current file:        {}\n\
         Nothing was changed. Run `footprints diff {}` to see the recorded change. {advice}",
        q(&a.target),
        a.id,
        describe_expected(a),
        describe_current(current),
        a.id,
    )
}

/// why the stored pre-image of `a` cannot be written back, read and checked against its hash
/// in full under the blob size cap. None means it can be or the action has none. Run for
/// every step before anything is touched, so a damaged copy is a refusal up front and never
/// a failure part way through.
fn unusable_blob(store: &Store, a: &Action) -> Option<String> {
    let h = a.pre_hash.as_ref()?;
    let copy = || {
        format!(
            "#{}: the stored pre-image of {} (blake3 {})",
            a.id,
            q(&a.target),
            short_hash(h)
        )
    };
    if !store.blobs.contains(h) {
        return Some(format!("{} is missing from the blob store", copy()));
    }
    let checked = store
        .blobs
        .path_for(h)
        .and_then(|p| crate::blob::verify_file(&p, h));
    let e = checked.err()?;
    Some(match crate::blob::over_cap(&e) {
        Some(cap) => format!(
            "{} cannot be read because {cap}. Raise or unset {} and try again",
            copy(),
            crate::blob::MAX_BLOB_BYTES_VAR
        ),
        None => format!(
            "{} is damaged and cannot be used: {}",
            copy(),
            q(&format!("{e:#}"))
        ),
    })
}

/// undoes one action. `force` overwrites a conflicting change, but only when the current
/// contents can be stored first, so a forced undo never destroys data outright.
pub fn undo_one(store: &Store, id: i64, o: &UndoOpts) -> Result<Undone> {
    let (force, batch) = (o.force, o.batch.as_str());
    let a = store.require(id)?;
    if let Some(why) = not_undoable(&a) {
        return Err(Refused(why).into());
    }
    if let Some(why) = unusable_blob(store, &a) {
        return Err(Refused(why).into());
    }
    let current = capture_now(store, Path::new(&a.target))?;
    let conflict = !matches_post(&a, &current);
    if conflict && (!force || !current.recoverable()) {
        return Err(Refused(conflict_message(&a, &current, o.offer_force)).into());
    }
    if let Some(blocker) = a
        .pre_size
        .and_then(|_| blocking_ancestor(Path::new(&a.target), &HashMap::new()))
    {
        return Err(Refused(format!(
            "#{}: cannot restore {} because {} is not a directory",
            a.id,
            q(&a.target),
            q_path(&blocker)
        ))
        .into());
    }
    apply(store, a, current, conflict, batch)
}

#[derive(Debug, Clone)]
enum Sim {
    File(Option<String>, Option<i64>),
    Absent,
    Dir,
}

fn sim_image(store: &Store, state: &HashMap<PathBuf, Sim>, path: &Path) -> Result<Image> {
    Ok(match state.get(path) {
        Some(Sim::File(hash, size)) => Image {
            exists: true,
            hash: hash.clone(),
            size: *size,
            ..Default::default()
        },
        Some(Sim::Absent) => Image::default(),
        Some(Sim::Dir) => Image {
            exists: true,
            size: Some(0),
            unstored: Some("it is a directory".into()),
            ..Default::default()
        },
        None => capture_now(store, path)?,
    })
}

/// the nearest ancestor of `path` that is something other than a directory, which would stop
/// a restore from creating the file.
fn blocking_ancestor(path: &Path, state: &HashMap<PathBuf, Sim>) -> Option<PathBuf> {
    let mut cur = path.parent();
    while let Some(dir) = cur {
        if dir.parent().is_none() {
            break;
        }
        match state.get(dir) {
            Some(Sim::Dir) | Some(Sim::Absent) => {}
            Some(Sim::File(..)) => return Some(dir.to_path_buf()),
            None => {
                if let Ok(md) = fs::symlink_metadata(dir) {
                    // a symlinked parent is refused too, since following it could write
                    // outside the recorded path
                    if !md.is_dir() || md.file_type().is_symlink() {
                        return Some(dir.to_path_buf());
                    }
                }
            }
        }
        cur = dir.parent();
    }
    None
}

#[derive(Debug, serde::Serialize)]
pub struct SessionUndo {
    pub done: Vec<Undone>,
    pub skipped: Vec<(i64, String)>,
    pub session: String,
}

/// undoes every reversible file action of a session, newest first.
///
/// before any file is touched the whole session is simulated: each step must match what is on
/// disk at that point, its pre-image must be in the blob store and its parent directories must
/// be creatable. A file that replaced a directory is removed before anything is restored under
/// that directory's path. Only when every step passes does the real undo start. If the disk
/// still changes underneath it or a write fails, it stops at that step and reports what was
/// already undone.
pub fn undo_session(store: &Store, session: &str, o: &UndoOpts) -> Result<SessionUndo> {
    let (force, batch) = (o.force, o.batch.as_str());
    let mut actions = store.list(&Filter {
        session: Some(session.to_string()),
        ..Default::default()
    })?;
    if actions.is_empty() {
        return Err(Refused(format!(
            "no actions recorded for session \"{}\"",
            q(session)
        ))
        .into());
    }
    actions.reverse();
    let mut remaining = Vec::new();
    let mut skipped = Vec::new();
    for a in actions {
        match not_undoable(&a) {
            // already undone or a command is expected in a session, so it is noted, not fatal
            Some(why) => skipped.push((a.id, why)),
            None => remaining.push(a),
        }
    }
    let total = remaining.len();
    let mut state: HashMap<PathBuf, Sim> = HashMap::new();
    let mut order: Vec<Action> = Vec::new();
    let mut failures: Vec<String> = Vec::new();
    while !remaining.is_empty() {
        let mut picked = None;
        let mut seen: HashSet<&str> = HashSet::new();
        for (i, a) in remaining.iter().enumerate() {
            // a path's own actions are always undone newest first
            if !seen.insert(a.target.as_str()) {
                continue;
            }
            if a.pre_size.is_some() && blocking_ancestor(Path::new(&a.target), &state).is_some() {
                continue;
            }
            picked = Some(i);
            break;
        }
        let Some(i) = picked else {
            for a in &remaining {
                let blocker = blocking_ancestor(Path::new(&a.target), &state)
                    .map(|b| q_path(&b))
                    .unwrap_or_else(|| "a parent path".into());
                failures.push(format!(
                    "#{}: cannot restore {} because {blocker} is not a directory",
                    a.id,
                    q(&a.target)
                ));
            }
            break;
        };
        let a = remaining.remove(i);
        let path = PathBuf::from(&a.target);
        if let Some(why) = unusable_blob(store, &a) {
            failures.push(why);
        }
        let current = sim_image(store, &state, &path)?;
        if !matches_post(&a, &current) && (!force || !current.recoverable()) {
            failures.push(conflict_message(&a, &current, o.offer_force));
        }
        if a.pre_size.is_some() {
            let mut anc = path.parent();
            while let Some(d) = anc {
                if d.parent().is_none() {
                    break;
                }
                state.insert(d.to_path_buf(), Sim::Dir);
                anc = d.parent();
            }
            state.insert(path, Sim::File(a.pre_hash.clone(), a.pre_size));
        } else {
            state.insert(path, Sim::Absent);
        }
        order.push(a);
    }
    if !failures.is_empty() {
        return Err(Refused(format!(
            "{} problem(s) found in session \"{}\" with {total} reversible action(s), so nothing was undone:\n\n{}",
            failures.len(),
            q(session),
            failures.join("\n\n")
        ))
        .into());
    }
    let mut done: Vec<Undone> = Vec::new();
    let n = order.len();
    for (step, a) in order.into_iter().enumerate() {
        let (id, target) = (a.id, a.target.clone());
        let result = (|| {
            let current = capture_now(store, Path::new(&a.target))?;
            let conflict = !matches_post(&a, &current);
            if conflict && (!force || !current.recoverable()) {
                return Err(Refused(conflict_message(&a, &current, o.offer_force)).into());
            }
            apply(store, a, current, conflict, batch)
        })();
        match result {
            Ok(u) => done.push(u),
            Err(e) => {
                let undone: Vec<String> = done.iter().map(|u| format!("#{}", u.id)).collect();
                return Err(Refused(format!(
                    "undo stopped at step {} of {n}, #{id} ({}): {e:#}\nalready undone: {}\n\
                     Those can be reversed with `footprints undo --session {}`",
                    step + 1,
                    q(&target),
                    if undone.is_empty() {
                        "none".into()
                    } else {
                        undone.join(" ")
                    },
                    q(batch)
                ))
                .into());
            }
        }
    }
    Ok(SessionUndo {
        done,
        skipped,
        session: batch.to_string(),
    })
}

fn same(a: &Image, b: &Image) -> bool {
    a.exists == b.exists && a.hash == b.hash && a.link == b.link && a.unstored == b.unstored
}

/// points inside an undo where a test can change the disk, to stand in for another process
/// racing it.
#[cfg(test)]
pub(crate) mod seam {
    use std::cell::RefCell;

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Stage {
        /// the parent folder was opened and nothing has been written yet
        Opened,
        /// the file to delete was opened and identified, before its bytes are read
        Identified,
        /// the temporary file is written (or the file to delete was read) and the last checks
        /// before the rename or delete are next
        Commit,
        /// every check passed and the rename through the folder handle is next
        Rename,
        /// every check passed and the delete through the folder handle is next
        Delete,
    }

    type Hook = Box<dyn FnMut(Stage)>;

    thread_local! {
        static HOOK: RefCell<Option<Hook>> = RefCell::new(None);
    }

    pub fn set(f: impl FnMut(Stage) + 'static) {
        HOOK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
    }

    pub fn clear() {
        HOOK.with(|h| *h.borrow_mut() = None);
    }

    pub(super) fn hit(stage: Stage) {
        HOOK.with(|h| {
            if let Some(f) = h.borrow_mut().as_mut() {
                f(stage);
            }
        });
    }
}

#[cfg(test)]
use seam::{Stage, hit};

#[cfg(not(test))]
#[derive(Clone, Copy)]
enum Stage {
    Opened,
    Identified,
    Commit,
    Rename,
    Delete,
}

#[cfg(not(test))]
#[inline(always)]
fn hit(_stage: Stage) {}

fn changed_while_running(path: &Path) -> anyhow::Error {
    Refused(format!(
        "{} changed while the undo was running, so it was left alone",
        q_path(path)
    ))
    .into()
}

fn moved_or_replaced(dir: &Path) -> anyhow::Error {
    Refused(format!(
        "{} was moved or replaced while the undo was running, so nothing was changed",
        q_path(dir)
    ))
    .into()
}

/// [`snapshot::capture`] for an undo: a path that keeps changing while it is read is a
/// refusal, not an error. So is a path that cannot be looked at because a folder above it
/// cannot be entered. The walk a restore or delete would take finds that folder, so the
/// refusal names it in every mode and before anything is compared or marked undone.
fn capture_now(store: &Store, path: &Path) -> Result<Image> {
    snapshot::capture(store, path).map_err(|e| {
        if e.is::<snapshot::Changed>() {
            return changed_while_running(path);
        }
        #[cfg(unix)]
        if e.is::<snapshot::LookFailed>()
            && let Some(blocked) = blocked_walk(path)
        {
            return blocked;
        }
        e
    })
}

/// why the walk to the folder of `path` stops, as a restore or delete would report it. None
/// when the walk gets there, so the failed look has some other cause and stays as it is.
#[cfg(unix)]
fn blocked_walk(path: &Path) -> Option<anyhow::Error> {
    let dir = path.parent().filter(|d| !d.as_os_str().is_empty())?;
    crate::platform::at::Parent::open(dir, false)
        .err()
        .map(|e| walk_refusal(path, e))
}

fn apply(
    store: &Store,
    mut a: Action,
    current: Image,
    forced: bool,
    batch: &str,
) -> Result<Undone> {
    if forced && !current.recoverable() {
        return Err(Refused(conflict_message(&a, &current, true)).into());
    }
    let path = PathBuf::from(&a.target);
    let (effect, restored) = if a.pre_size.is_some() {
        let hash = a
            .pre_hash
            .as_deref()
            .with_context(|| format!("#{} has no stored pre-image", a.id))?;
        let bytes = store.blobs.get(hash)?;
        write_atomic(store, &path, &bytes, a.pre_mode, &current)?;
        let restored = Image {
            exists: true,
            hash: Some(hash.to_string()),
            size: Some(bytes.len() as i64),
            mode: a.pre_mode,
            ..Default::default()
        };
        let effect = if current.exists {
            "restored"
        } else {
            "recreated"
        };
        (effect, restored)
    } else if current.exists {
        delete_checked(store, &path, &current)?;
        ("deleted", Image::default())
    } else {
        // only a forced undo of a create gets here: the file is already gone, so the undo
        // has nothing to do and must not claim it removed anything
        (ALREADY_GONE, Image::default())
    };
    let mut u = Action::new(
        UNDO_AGENT,
        batch,
        Kind::for_file(current.exists, restored.exists),
        &a.target,
    );
    u.pre_hash = current.hash.clone();
    u.pre_size = if current.exists { current.size } else { None };
    u.pre_mode = current.mode;
    u.post_hash = restored.hash;
    u.post_size = if restored.exists { restored.size } else { None };
    u.reversible = current.recoverable();
    u.intent = Some(format!("undo of #{}", a.id));
    u.undo_of = Some(a.id);
    u.end_time_ms = Some(now_ms());
    if effect == ALREADY_GONE {
        // nothing was overwritten or removed, so this row only records that the change is
        // gone. Reversing it would do nothing either, so it is not offered
        u.reversible = false;
        u.note = Some(
            "the file was already gone when this undo ran, so nothing was changed and there is \
             nothing to reverse"
                .into(),
        );
    } else if forced {
        u.note = Some(
            "forced over a conflicting change; the overwritten contents are this action's pre-image"
                .into(),
        );
    }
    let uid = store.insert(&u)?;
    a.status = Status::Undone;
    a.undone_by = Some(uid);
    store.save(&a)?;
    // undoing an undo puts the original change back, so the original becomes undoable again
    if let Some(orig) = a.undo_of
        && let Some(mut o) = store.get(orig)?
        && o.status == Status::Undone
        && o.undone_by == Some(a.id)
    {
        o.status = Status::Recorded;
        o.undone_by = None;
        store.save(&o)?;
    }
    Ok(Undone {
        id: a.id,
        path: a.target,
        effect,
        undo_action: uid,
        session: batch.to_string(),
        forced,
    })
}

/// the longest name one folder entry can have, in bytes, on the file systems an undo writes to.
const NAME_MAX: usize = 255;

/// a random name for the temporary file written beside `name`. The part taken from the
/// file's own name is cut short, on a character boundary, when the whole would not fit in
/// [`NAME_MAX`]. A file whose name is already close to the limit can then still be restored.
fn temp_name(name: &str) -> String {
    const TAG: &str = ".footprints-";
    const RAND: usize = 12;
    let seed = format!("{}-{}-{}", now_ms(), std::process::id(), name);
    let rand = &blake3::hash(seed.as_bytes()).to_hex()[..RAND];
    // one byte for the leading dot
    let room = NAME_MAX - 1 - TAG.len() - RAND;
    let mut end = name.len().min(room);
    while !name.is_char_boundary(end) {
        end -= 1;
    }
    format!(".{}{TAG}{rand}", &name[..end])
}

/// splits a recorded target into its folder and file name, refusing anything without both.
fn split(path: &Path) -> Result<(&Path, &std::ffi::OsStr)> {
    match (path.parent(), path.file_name()) {
        (Some(dir), Some(name)) if !dir.as_os_str().is_empty() => Ok((dir, name)),
        _ => Err(Refused(format!(
            "{} has no parent folder, so it cannot be undone safely",
            q_path(path)
        ))
        .into()),
    }
}

/// turns a failure to open the recorded folder into a refusal when the tree changed or the
/// folder cannot be entered. A missing folder that could not be made stays an error that
/// names the folder it was to be made in, as a temporary file that cannot be created does.
/// Any other failure stays an error too.
#[cfg(unix)]
fn walk_refusal(path: &Path, e: crate::platform::at::WalkError) -> anyhow::Error {
    if e.changed {
        return Refused(format!(
            "{} cannot be undone safely because the folders above it changed while the undo \
             was running, so nothing was changed",
            q_path(path)
        ))
        .into();
    }
    if e.making {
        let above = e.at.parent().unwrap_or(&e.at);
        return anyhow::Error::new(e.err).context(format!(
            "making a folder in {} for {}",
            q_path(above),
            q_path(path)
        ));
    }
    let why = match e.err.raw_os_error() {
        // macOS and Linux both give ENOTDIR for a symlink opened with O_DIRECTORY |
        // O_NOFOLLOW, while POSIX names ELOOP, so either can mean a link. The wording comes
        // from a fresh look and the refusal does not depend on it
        Some(libc::ELOOP | libc::ENOTDIR) => match fs::symlink_metadata(&e.at) {
            Ok(md) if md.file_type().is_symlink() => "is now a symlink",
            _ => "is no longer a folder",
        },
        Some(libc::ENOENT) => "no longer exists",
        Some(libc::EACCES | libc::EPERM) => {
            return Refused(format!(
                "{} cannot be undone because {} cannot be opened: permission denied. Nothing \
                 was changed",
                q_path(path),
                q_path(&e.at)
            ))
            .into();
        }
        _ => {
            return anyhow::Error::new(e.err)
                .context(format!("opening the folder of {}", q_path(path)));
        }
    };
    Refused(format!(
        "{} cannot be undone safely because {} {why}. The tree changed after the action was \
         recorded, so nothing was changed",
        q_path(path),
        q_path(&e.at)
    ))
    .into()
}

/// the one place a failed step of a Unix undo is judged. A refusal stays a refusal. When the
/// folder is no longer at the recorded path (or the name no longer holds what the undo
/// examined) the tree changed underneath the undo and it is refused. Only a failure with the
/// tree unchanged (a full disk, a folder without write permission, a name the file system
/// will not take) stays an error.
#[cfg(unix)]
fn step_failed(
    parent: &crate::platform::at::Parent,
    path: &Path,
    name: &std::ffi::OsStr,
    expected: &Image,
    e: anyhow::Error,
) -> anyhow::Error {
    if e.is::<Refused>() {
        return e;
    }
    if e.is::<snapshot::Changed>() {
        return changed_while_running(path);
    }
    if !parent.still_at().unwrap_or(false) {
        return moved_or_replaced(parent.path());
    }
    match snapshot::capture_at(parent, name) {
        Ok(now) if same(&now, expected) => {}
        _ => return changed_while_running(path),
    }
    // a name that vanished or turned into a link or a folder between two system calls is a
    // change too, even when the last look shows the tree as it was. EINVAL is not one: a
    // removed folder already fails the check above, so it only comes from a lasting cause
    let raced = e
        .chain()
        .filter_map(|c| c.downcast_ref::<std::io::Error>())
        .any(|io| {
            matches!(
                io.raw_os_error(),
                Some(
                    libc::ENOENT
                        | libc::ELOOP
                        | libc::ENOTDIR
                        | libc::EEXIST
                        | libc::EISDIR
                        | libc::ENOTEMPTY
                )
            )
        });
    if raced {
        return changed_while_running(path);
    }
    e
}

/// writes the pre-image to a new temporary file inside the recorded folder, checks the target
/// is still exactly what was examined, then renames over it.
///
/// on Unix every step goes through one handle on the folder, opened by walking the recorded
/// path without following any symlink (see [`crate::platform::at`]). A folder swapped for a
/// link before the walk is refused; one swapped after it cannot redirect anything, since the
/// handle still names the original folder. The final check refuses when that folder is no
/// longer at the recorded path. A refusal removes the temporary file and any folder the walk
/// created.
#[cfg(unix)]
fn write_atomic(
    _store: &Store,
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    expected: &Image,
) -> Result<()> {
    use crate::platform::at::{Parent, fchmod};
    use std::io::Write;
    let (dir, name) = split(path)?;
    let mut parent = Parent::open(dir, true).map_err(|e| walk_refusal(path, e))?;
    hit(Stage::Opened);
    let fail = |parent: &Parent, e: anyhow::Error| step_failed(parent, path, name, expected, e);
    let seen = snapshot::capture_at(&parent, name).and_then(|now| {
        if same(&now, expected) {
            Ok(())
        } else {
            Err(changed_while_running(path))
        }
    });
    if let Err(e) = seen {
        return Err(fail(&parent, e));
    }
    let tmp = std::ffi::OsString::from(temp_name(&name.to_string_lossy()));
    let f = match parent.create_new(&tmp, 0o600) {
        Ok(f) => f,
        // nothing of this undo's own exists yet, so a name already taken is left alone
        Err(e) => {
            let e = anyhow::Error::new(e)
                .context(format!("creating a temporary file beside {}", q_path(path)));
            return Err(fail(&parent, e));
        }
    };
    let result = (|| -> Result<()> {
        let mut f = f;
        // flushed before the rename so a crash cannot leave an empty file in place of the original
        f.write_all(bytes)
            .and_then(|()| f.sync_all())
            .with_context(|| format!("writing a temporary file beside {}", q_path(path)))?;
        if let Some(m) = mode {
            fchmod(&f, m).with_context(|| {
                format!(
                    "setting the mode of a temporary file beside {}",
                    q_path(path)
                )
            })?;
        }
        drop(f);
        hit(Stage::Commit);
        if !parent.still_at()? {
            return Err(moved_or_replaced(dir));
        }
        if !same(&snapshot::capture_at(&parent, name)?, expected) {
            return Err(changed_while_running(path));
        }
        hit(Stage::Rename);
        parent
            .rename(&tmp, name)
            .with_context(|| format!("replacing {}", q_path(path)))?;
        Ok(())
    })();
    match result {
        Ok(()) => {
            parent.keep();
            Ok(())
        }
        Err(e) => {
            let _ = parent.unlink(&tmp);
            Err(fail(&parent, e))
        }
    }
}

/// deletes a file the agent created, after checking through the same folder handle that it
/// is still exactly the file that was examined. The bytes are hashed from the very descriptor
/// whose device and inode are compared with the name just before the delete.
#[cfg(unix)]
fn delete_checked(_store: &Store, path: &Path, expected: &Image) -> Result<()> {
    use crate::platform::at::Parent;
    use std::os::unix::fs::MetadataExt;
    let (dir, name) = split(path)?;
    let parent = Parent::open(dir, false).map_err(|e| match e.err.raw_os_error() {
        // the file was there a moment ago, so a missing folder means it moved
        Some(libc::ENOENT) if !e.changed => changed_while_running(path),
        _ => walk_refusal(path, e),
    })?;
    hit(Stage::Opened);
    let result = (|| -> Result<()> {
        let f = parent
            .open_read(name)
            .with_context(|| format!("opening {}", q_path(path)))?;
        let md = f.metadata()?;
        hit(Stage::Identified);
        if !same(&snapshot::image_of_open(&f)?, expected) {
            return Err(changed_while_running(path));
        }
        drop(f);
        hit(Stage::Commit);
        if !parent.still_at()? {
            return Err(moved_or_replaced(dir));
        }
        // the name must still be the very file whose bytes were checked
        match parent.stat(name)? {
            Some(e) if e.dev == md.dev() && e.ino == md.ino() => {}
            _ => return Err(changed_while_running(path)),
        }
        hit(Stage::Delete);
        parent
            .unlink(name)
            .with_context(|| format!("deleting {}", q_path(path)))
    })();
    result.map_err(|e| step_failed(&parent, path, name, expected, e))
}

/// refuses when any folder above `path` is now a symlink, a junction or not a folder. A
/// missing folder is allowed, since a restore recreates it.
#[cfg(not(unix))]
fn ancestors_intact(path: &Path) -> Result<()> {
    for dir in path.ancestors().skip(1) {
        if dir.parent().is_none() {
            break;
        }
        match fs::symlink_metadata(dir) {
            Ok(md) if md.file_type().is_symlink() || !md.is_dir() => {
                return Err(Refused(format!(
                    "{} cannot be undone safely because {} is now a symlink, a junction or not \
                     a folder. The tree changed after the action was recorded, so nothing was \
                     changed",
                    q_path(path),
                    q_path(dir)
                ))
                .into());
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(anyhow::Error::new(e).context(format!("checking {}", q_path(dir))));
            }
        }
    }
    Ok(())
}

/// the path-based route for platforms without `openat` in std (Windows). The folders above
/// the target are checked again right before every write and delete. The temporary
/// file's landing folder is compared with the recorded parent. This narrows the race with a
/// process swapping a folder for a link or junction but does not close it.
#[cfg(not(unix))]
fn write_atomic(
    store: &Store,
    path: &Path,
    bytes: &[u8],
    mode: Option<u32>,
    expected: &Image,
) -> Result<()> {
    use std::io::Write;
    let (dir, name) = split(path)?;
    ancestors_intact(path)?;
    fs::create_dir_all(dir)?;
    hit(Stage::Opened);
    ancestors_intact(path)?;
    let tmp = path.with_file_name(temp_name(&name.to_string_lossy()));
    let result = (|| -> Result<()> {
        let mut f = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&tmp)
            .with_context(|| format!("creating {}", q_path(&tmp)))?;
        f.write_all(bytes)?;
        // flushed before the rename so a crash cannot leave an empty file in place of the original
        f.sync_all()?;
        drop(f);
        snapshot::restore_mode(&tmp, mode)?;
        hit(Stage::Commit);
        ancestors_intact(path)?;
        let landed = crate::platform::canonical(&tmp)?;
        if !landed
            .parent()
            .is_some_and(|p| crate::platform::same_key(p, dir))
        {
            return Err(moved_or_replaced(dir));
        }
        if !same(&capture_now(store, path)?, expected) {
            return Err(changed_while_running(path));
        }
        hit(Stage::Rename);
        crate::platform::replace(&tmp, path)
            .with_context(|| format!("replacing {}", q_path(path)))?;
        Ok(())
    })();
    if result.is_err() {
        let _ = crate::platform::remove_file(&tmp);
    }
    result
}

#[cfg(not(unix))]
fn delete_checked(store: &Store, path: &Path, expected: &Image) -> Result<()> {
    split(path)?;
    ancestors_intact(path)?;
    hit(Stage::Opened);
    hit(Stage::Identified);
    if !same(&capture_now(store, path)?, expected) {
        return Err(changed_while_running(path));
    }
    hit(Stage::Commit);
    ancestors_intact(path)?;
    hit(Stage::Delete);
    crate::platform::remove_file(path).with_context(|| format!("deleting {}", q_path(path)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn setup() -> (tempfile::TempDir, Store) {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(&d.path().join("home")).unwrap();
        (d, store)
    }

    /// the temporary folder as the ledger would record it: canonical, since on macOS it sits
    /// behind the /var to /private/var link
    fn base(d: &tempfile::TempDir) -> PathBuf {
        crate::platform::canonical(d.path()).unwrap()
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".footprints-"))
            .collect()
    }

    #[test]
    fn write_atomic_refuses_when_the_target_changed_since_it_was_checked() {
        let (d, store) = setup();
        let f = base(&d).join("f");
        fs::write(&f, "seen\n").unwrap();
        let seen = snapshot::capture(&store, &f).unwrap();
        // someone writes between the check and the rename
        fs::write(&f, "late edit\n").unwrap();
        let err = write_atomic(&store, &f, b"restored\n", None, &seen).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert!(
            err.to_string().contains("changed while the undo"),
            "{err:#}"
        );
        assert_eq!(fs::read_to_string(&f).unwrap(), "late edit\n");
        assert!(
            leftovers(d.path()).is_empty(),
            "the temporary file is removed"
        );
    }

    #[cfg(unix)]
    #[test]
    fn write_atomic_replaces_a_symlink_without_following_it() {
        let (d, store) = setup();
        let outside = base(&d).join("outside");
        fs::write(&outside, "must not change\n").unwrap();
        let f = base(&d).join("f");
        std::os::unix::fs::symlink(&outside, &f).unwrap();
        let seen = snapshot::capture(&store, &f).unwrap();
        write_atomic(&store, &f, b"restored\n", Some(0o644), &seen).unwrap();
        assert_eq!(fs::read_to_string(&outside).unwrap(), "must not change\n");
        assert!(!fs::symlink_metadata(&f).unwrap().file_type().is_symlink());
        assert_eq!(fs::read_to_string(&f).unwrap(), "restored\n");
        assert!(leftovers(d.path()).is_empty());
    }

    #[test]
    fn short_hash_never_panics_on_text_that_is_not_ascii() {
        assert_eq!(short_hash("0123456789abcdef"), "0123456789ab");
        assert_eq!(short_hash("abc"), "abc");
        // the 12th byte falls inside a two-byte character
        let odd = "aaaaaaaaaaa\u{e9}zz";
        assert_eq!(short_hash(odd), odd);
        assert_eq!(short(&Some("\u{1b}[2J".into())), "blake3 \\x1b[2J");
    }

    /// clears the undo hook when a test ends, even when it fails
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            seam::clear();
        }
    }

    #[cfg(unix)]
    /// every file name anywhere under `dir` that looks like an undo temporary file
    fn temp_files(dir: &Path) -> Vec<PathBuf> {
        let mut out = Vec::new();
        let mut stack = vec![dir.to_path_buf()];
        while let Some(d) = stack.pop() {
            let Ok(rd) = fs::read_dir(&d) else { continue };
            for e in rd.flatten() {
                let p = e.path();
                let md = fs::symlink_metadata(&p).unwrap();
                if md.is_dir() {
                    stack.push(p.clone());
                }
                if e.file_name().to_string_lossy().contains(".footprints-") {
                    out.push(p);
                }
            }
        }
        out
    }

    #[cfg(unix)]
    fn names(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    #[cfg(unix)]
    /// records that an agent created `path` with `bytes`
    fn record_create(store: &Store, path: &Path, bytes: &[u8]) -> i64 {
        let mut a = Action::new("agent", "s1", Kind::FileCreate, &path.to_string_lossy());
        a.post_hash = Some(store.blobs.put(bytes).unwrap());
        a.post_size = Some(bytes.len() as i64);
        a.reversible = true;
        store.insert(&a).unwrap()
    }

    /// records that an agent changed `path` from `pre` to `post` (or deleted it)
    fn record_change(
        store: &Store,
        path: &Path,
        pre: &[u8],
        mode: Option<u32>,
        post: Option<&[u8]>,
    ) -> i64 {
        let kind = if post.is_some() {
            Kind::FileWrite
        } else {
            Kind::FileDelete
        };
        let mut a = Action::new("agent", "s1", kind, &path.to_string_lossy());
        a.pre_hash = Some(store.blobs.put(pre).unwrap());
        a.pre_size = Some(pre.len() as i64);
        a.pre_mode = mode;
        if let Some(p) = post {
            a.post_hash = Some(store.blobs.put(p).unwrap());
            a.post_size = Some(p.len() as i64);
        }
        a.reversible = true;
        store.insert(&a).unwrap()
    }

    /// moves the real folder aside and puts a link to `to` in its place
    #[cfg(unix)]
    fn swap_for_link(dir: &Path, to: &Path) {
        let mut aside = dir.as_os_str().to_os_string();
        aside.push(".real");
        fs::rename(dir, &aside).unwrap();
        std::os::unix::fs::symlink(to, dir).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn undo_of_a_create_refuses_when_the_parent_was_swapped_for_a_link() {
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj/sub")).unwrap();
        fs::create_dir_all(b.join("outside")).unwrap();
        let f = b.join("proj/sub/f.txt");
        fs::write(&f, "made by the agent\n").unwrap();
        let id = record_create(&store, &f, b"made by the agent\n");
        // an identical file outside, so a check by contents alone would pass
        fs::write(b.join("outside/f.txt"), "made by the agent\n").unwrap();
        swap_for_link(&b.join("proj/sub"), &b.join("outside"));
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert!(err.to_string().contains("is now a symlink"), "{err:#}");
        assert_eq!(
            fs::read_to_string(b.join("outside/f.txt")).unwrap(),
            "made by the agent\n"
        );
        assert_eq!(store.require(id).unwrap().status, Status::Recorded);
    }

    #[cfg(unix)]
    #[test]
    fn undo_of_a_create_refuses_when_the_grandparent_was_swapped_for_a_link() {
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj/a/b")).unwrap();
        fs::create_dir_all(b.join("outside/b")).unwrap();
        let f = b.join("proj/a/b/f.txt");
        fs::write(&f, "x\n").unwrap();
        let id = record_create(&store, &f, b"x\n");
        fs::write(b.join("outside/b/f.txt"), "x\n").unwrap();
        swap_for_link(&b.join("proj/a"), &b.join("outside"));
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert_eq!(
            fs::read_to_string(b.join("outside/b/f.txt")).unwrap(),
            "x\n"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_restore_with_a_parent_that_flips_twice_is_refused() {
        let _r = Reset;
        let (d, store) = setup();
        let b = base(&d);
        let sub = b.join("proj/sub");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(b.join("outside")).unwrap();
        let f = sub.join("f.txt");
        fs::write(&f, "v2\n").unwrap();
        let id = record_change(&store, &f, b"v1\n", Some(0o644), Some(b"v2\n"));
        fs::write(b.join("outside/f.txt"), "v2\n").unwrap();
        let (s2, out2) = (sub.clone(), b.join("outside"));
        seam::set(move |stage| match stage {
            // folder to link, after the walk opened the real folder
            Stage::Opened => swap_for_link(&s2, &out2),
            // link to a new real folder holding the same file, just before the last checks
            Stage::Commit => {
                fs::remove_file(&s2).unwrap();
                fs::create_dir(&s2).unwrap();
                fs::write(s2.join("f.txt"), "v2\n").unwrap();
            }
            _ => {}
        });
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert!(err.to_string().contains("moved or replaced"), "{err:#}");
        assert_eq!(names(&b.join("outside")), ["f.txt"]);
        assert_eq!(fs::read_to_string(b.join("outside/f.txt")).unwrap(), "v2\n");
        assert_eq!(fs::read_to_string(&f).unwrap(), "v2\n");
        assert!(temp_files(&b).is_empty(), "{:?}", temp_files(&b));
    }

    #[cfg(unix)]
    #[test]
    fn a_refused_restore_leaves_no_temporary_file_and_no_new_folder() {
        let _r = Reset;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj")).unwrap();
        let f = b.join("proj/n1/n2/f.txt");
        let id = record_change(&store, &f, b"old\n", Some(0o644), None);
        // a file appears at the target just before the rename
        let f2 = f.clone();
        seam::set(move |stage| {
            if stage == Stage::Commit {
                fs::write(&f2, "someone else\n").unwrap();
            }
        });
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert_eq!(fs::read_to_string(&f).unwrap(), "someone else\n");
        assert!(temp_files(&b).is_empty(), "{:?}", temp_files(&b));

        // a refusal straight after the walk removes the folders the walk made
        seam::clear();
        let g = b.join("proj/m1/m2/g.txt");
        let expected = Image {
            exists: true,
            hash: Some("0".repeat(64)),
            size: Some(1),
            ..Default::default()
        };
        let err = write_atomic(&store, &g, b"x", None, &expected).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert!(
            !b.join("proj/m1").exists(),
            "the walk's folders are removed"
        );
        assert!(temp_files(&b).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_recreate_through_a_swapped_ancestor_creates_nothing_outside() {
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj/x")).unwrap();
        fs::create_dir_all(b.join("outside")).unwrap();
        let f = b.join("proj/x/new1/new2/f.txt");
        let id = record_change(&store, &f, b"old\n", Some(0o644), None);
        swap_for_link(&b.join("proj/x"), &b.join("outside"));
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        // the same swap met by the write itself, past the earlier ancestor check
        let err = write_atomic(&store, &f, b"old\n", Some(0o644), &Image::default()).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert!(
            names(&b.join("outside")).is_empty(),
            "{:?}",
            names(&b.join("outside"))
        );
        assert!(temp_files(&b).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_normal_undo_restores_bytes_and_mode_and_recreates_folders() {
        use std::os::unix::fs::PermissionsExt;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj")).unwrap();
        let f = b.join("proj/gone/deeper/f.sh");
        let id = record_change(&store, &f, b"#!/bin/sh\necho hi\n", Some(0o750), None);
        let u = undo_one(&store, id, &UndoOpts::cli(false)).unwrap();
        assert_eq!(u.effect, "recreated");
        assert_eq!(fs::read(&f).unwrap(), b"#!/bin/sh\necho hi\n");
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&f), 0o750);
        // no umask was saved in this process, as in the menu bar app, so a folder the undo
        // made has the mode any folder made here gets
        assert_eq!(crate::platform::at::recreated_dir_mode(), None);
        let plain = b.join("proj/plain");
        fs::create_dir(&plain).unwrap();
        assert_eq!(mode(&b.join("proj/gone")), mode(&plain));
        assert_eq!(mode(&b.join("proj/gone/deeper")), mode(&plain));
        assert!(temp_files(&b).is_empty());

        // an edit is restored in place, then the undo itself is undone
        let e = b.join("proj/e.txt");
        fs::write(&e, "after\n").unwrap();
        fs::set_permissions(&e, fs::Permissions::from_mode(0o600)).unwrap();
        let id = record_change(&store, &e, b"before\n", Some(0o640), Some(b"after\n"));
        let u = undo_one(&store, id, &UndoOpts::cli(false)).unwrap();
        assert_eq!(fs::read(&e).unwrap(), b"before\n");
        assert_eq!(mode(&e), 0o640);
        undo_one(&store, u.undo_action, &UndoOpts::cli(false)).unwrap();
        assert_eq!(fs::read(&e).unwrap(), b"after\n");
        assert_eq!(mode(&e), 0o600);

        // and a create is deleted
        let c = b.join("proj/c.txt");
        fs::write(&c, "new\n").unwrap();
        let id = record_create(&store, &c, b"new\n");
        undo_one(&store, id, &UndoOpts::cli(false)).unwrap();
        assert!(!c.exists());
    }

    #[cfg(unix)]
    #[test]
    fn a_project_under_tmp_is_undone_through_its_canonical_path() {
        let (_d, store) = setup();
        let t = tempfile::Builder::new()
            .prefix("footprints-test")
            .tempdir_in("/tmp")
            .unwrap();
        // the ledger stores what the hook resolves, which on macOS is /private/tmp
        let f = crate::platform::resolve_parent(&t.path().join("new/f.txt"));
        assert_eq!(
            f,
            crate::platform::canonical(t.path())
                .unwrap()
                .join("new/f.txt")
        );
        fs::create_dir(t.path().join("new")).unwrap();
        fs::write(&f, "x\n").unwrap();
        let id = record_create(&store, &f, b"x\n");
        undo_one(&store, id, &UndoOpts::cli(false)).unwrap();
        assert!(!f.exists());
        let g = t.path().join("g.txt");
        let g = crate::platform::resolve_parent(&g);
        let id = record_change(&store, &g, b"back\n", Some(0o644), None);
        undo_one(&store, id, &UndoOpts::cli(false)).unwrap();
        assert_eq!(fs::read(&g).unwrap(), b"back\n");
    }

    #[cfg(windows)]
    #[test]
    fn a_refused_write_leaves_no_read_only_temporary_file() {
        let _r = Reset;
        let (d, store) = setup();
        let b = base(&d);
        let f = b.join("f");
        fs::write(&f, "seen\n").unwrap();
        let seen = snapshot::capture(&store, &f).unwrap();
        let f2 = f.clone();
        seam::set(move |stage| {
            if stage == Stage::Commit {
                fs::write(&f2, "late\n").unwrap();
            }
        });
        let err = write_atomic(&store, &f, b"restored\n", Some(0o444), &seen).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert_eq!(fs::read_to_string(&f).unwrap(), "late\n");
        assert!(leftovers(&b).is_empty(), "{:?}", leftovers(&b));
    }

    #[test]
    fn a_newline_in_a_note_or_path_cannot_forge_a_line() {
        let (d, store) = setup();
        let b = base(&d);
        let forged = "\nfootprints: refused: forged line";
        let mut a = Action::new(
            "agent",
            "s1",
            Kind::FileWrite,
            &b.join("n.txt").to_string_lossy(),
        );
        a.note = Some(format!("not stored{forged}"));
        let id = store.insert(&a).unwrap();
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        let text = err.to_string();
        assert!(err.is::<Refused>(), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
        assert!(
            text.contains("\\nfootprints: refused: forged line"),
            "{text}"
        );

        // a path holding the same text, refused as a conflict
        let f = b.join(format!("p{forged}.txt"));
        let f = if cfg!(windows) { b.join("p.txt") } else { f };
        fs::write(&f, "changed\n").unwrap();
        let mut a = Action::new("agent", "s2", Kind::FileWrite, &f.to_string_lossy());
        a.pre_hash = Some(store.blobs.put(b"before\n").unwrap());
        a.pre_size = Some(7);
        a.post_hash = Some(store.blobs.put(b"after\n").unwrap());
        a.post_size = Some(6);
        a.reversible = true;
        let id = store.insert(&a).unwrap();
        for err in [
            undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err(),
            undo_session(&store, "s2", &UndoOpts::cli(false)).unwrap_err(),
        ] {
            let text = err.to_string();
            assert!(err.is::<Refused>(), "{text}");
            assert!(
                !text.lines().any(|l| l.starts_with("footprints:")),
                "{text}"
            );
        }
        let text = undo_one(&store, id, &UndoOpts::cli(false))
            .unwrap_err()
            .to_string();
        assert_eq!(text.lines().count(), 4, "{text}");
        assert_eq!(fs::read_to_string(&f).unwrap(), "changed\n");
    }

    /// clears the hooks in the undo, the walk and the capture when a test ends, even when it
    /// fails
    #[cfg(unix)]
    struct ResetAll;

    #[cfg(unix)]
    impl Drop for ResetAll {
        fn drop(&mut self) {
            seam::clear();
            crate::platform::at::seam::clear();
            crate::snapshot::seam::clear();
        }
    }

    #[cfg(unix)]
    fn mode_of_path(p: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        fs::symlink_metadata(p).unwrap().permissions().mode() & 0o7777
    }

    #[cfg(unix)]
    #[test]
    fn a_walk_into_a_folder_replaced_under_it_is_a_refusal() {
        use crate::platform::at::seam as walk;
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj/other")).unwrap();
        let f = b.join("proj/n1/n2/f.txt");
        let id = record_change(&store, &f, b"old\n", Some(0o644), None);
        let (n1, other) = (b.join("proj/n1"), b.join("proj/other"));
        walk::set(move |stage, here| {
            // the walk made n1 and stands inside it. An empty folder renamed over n1 removes
            // the folder the walk holds, so making n2 inside it fails (EINVAL on macOS)
            if stage == walk::Stage::Entered && here == n1.as_path() {
                fs::rename(&other, &n1).unwrap();
            }
        });
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert!(
            err.to_string().contains("changed while the undo"),
            "{err:#}"
        );
        assert!(
            names(&b.join("proj/n1")).is_empty(),
            "the folder renamed in stays as it was"
        );
        assert!(temp_files(&b).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_temporary_file_in_a_folder_removed_under_the_undo_is_a_refusal() {
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj/other")).unwrap();
        let f = b.join("proj/m/f.txt");
        let id = record_change(&store, &f, b"old\n", Some(0o644), None);
        let (m, other) = (b.join("proj/m"), b.join("proj/other"));
        seam::set(move |stage| {
            // the folder the walk made is replaced, so the handle names a removed folder
            if stage == Stage::Opened {
                fs::rename(&other, &m).unwrap();
            }
        });
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert!(names(&b.join("proj/m")).is_empty());
        assert!(temp_files(&b).is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_target_that_keeps_changing_while_it_is_read_is_a_refusal() {
        use crate::snapshot::seam as cap;
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        let f = b.join("f.txt");
        fs::write(&f, "after\n").unwrap();
        let id = record_change(&store, &f, b"before\n", Some(0o644), Some(b"after\n"));
        let f2 = f.clone();
        cap::set(move |stage| match stage {
            // gone for the open, back for every look
            cap::Stage::Looked => fs::remove_file(&f2).unwrap(),
            cap::Stage::OpenFailed => fs::write(&f2, "after\n").unwrap(),
            _ => {}
        });
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert!(
            err.to_string().contains("changed while the undo"),
            "{err:#}"
        );
        cap::clear();
        assert_eq!(fs::read(&f).unwrap(), b"after\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_create_replaced_after_the_check_is_not_deleted() {
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj")).unwrap();
        let f = b.join("proj/f.txt");
        fs::write(&f, "made\n").unwrap();
        let id = record_create(&store, &f, b"made\n");
        let (f2, copy) = (f.clone(), b.join("proj/copy"));
        seam::set(move |stage| {
            // an identical file takes the name after the bytes were checked
            if stage == Stage::Commit {
                fs::write(&copy, "made\n").unwrap();
                fs::rename(&copy, &f2).unwrap();
            }
        });
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert_eq!(
            fs::read(&f).unwrap(),
            b"made\n",
            "the file that took the name is kept"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_delete_goes_through_the_folder_handle() {
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj/sub")).unwrap();
        fs::create_dir_all(b.join("outside")).unwrap();
        let f = b.join("proj/sub/f.txt");
        fs::write(&f, "made\n").unwrap();
        let id = record_create(&store, &f, b"made\n");
        fs::write(b.join("outside/f.txt"), "made\n").unwrap();
        let (sub, out) = (b.join("proj/sub"), b.join("outside"));
        seam::set(move |stage| {
            // the folder becomes a link after every check, just before the delete
            if stage == Stage::Delete {
                swap_for_link(&sub, &out);
            }
        });
        let u = undo_one(&store, id, &UndoOpts::cli(false)).unwrap();
        assert_eq!(u.effect, "deleted");
        assert_eq!(fs::read(b.join("outside/f.txt")).unwrap(), b"made\n");
        assert!(
            !b.join("proj/sub.real/f.txt").exists(),
            "the file deleted is the one in the folder the undo held"
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_rename_goes_through_the_folder_handle() {
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj/sub")).unwrap();
        fs::create_dir_all(b.join("outside")).unwrap();
        let f = b.join("proj/sub/f.txt");
        fs::write(&f, "after\n").unwrap();
        let id = record_change(&store, &f, b"before\n", Some(0o644), Some(b"after\n"));
        fs::write(b.join("outside/f.txt"), "after\n").unwrap();
        let (sub, out) = (b.join("proj/sub"), b.join("outside"));
        seam::set(move |stage| {
            // the folder becomes a link after every check, just before the rename
            if stage == Stage::Rename {
                swap_for_link(&sub, &out);
            }
        });
        undo_one(&store, id, &UndoOpts::cli(false)).unwrap();
        assert_eq!(names(&b.join("outside")), ["f.txt"]);
        assert_eq!(fs::read(b.join("outside/f.txt")).unwrap(), b"after\n");
        assert_eq!(
            fs::read(b.join("proj/sub.real/f.txt")).unwrap(),
            b"before\n",
            "the restore landed in the folder the undo held"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_refusal_removes_only_the_folders_the_walk_made() {
        use std::os::unix::fs::PermissionsExt;
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj")).unwrap();
        let g = b.join("proj/n1/n2/g.txt");
        let (n1, moved) = (b.join("proj/n1"), b.join("proj/n1.moved"));
        seam::set(move |stage| {
            // the walk's own folder moves aside and another one takes its name
            if stage == Stage::Opened {
                fs::rename(&n1, &moved).unwrap();
                fs::create_dir(&n1).unwrap();
                fs::set_permissions(&n1, fs::Permissions::from_mode(0o700)).unwrap();
            }
        });
        let expected = Image {
            exists: true,
            hash: Some("0".repeat(64)),
            size: Some(1),
            ..Default::default()
        };
        let err = write_atomic(&store, &g, b"x", None, &expected).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert_eq!(
            mode_of_path(&b.join("proj/n1")),
            0o700,
            "the folder that took the name is left alone"
        );
        assert!(
            names(&b.join("proj/n1.moved")).is_empty(),
            "the walk's own inner folder is removed through its handle"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_swapped_in_before_the_walk_opens_it_is_left_alone() {
        use crate::platform::at::seam as walk;
        use std::os::unix::fs::PermissionsExt;
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj/other")).unwrap();
        fs::set_permissions(b.join("proj/other"), fs::Permissions::from_mode(0o700)).unwrap();
        let f = b.join("proj/m/f.txt");
        let id = record_change(&store, &f, b"old\n", Some(0o644), None);
        let (m, other) = (b.join("proj/m"), b.join("proj/other"));
        walk::set(move |stage, here| {
            // another folder replaces the one the walk just made, before the walk opens it
            if stage == walk::Stage::Made && here == m.as_path() {
                fs::rename(&other, &m).unwrap();
            }
        });
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert_eq!(
            mode_of_path(&b.join("proj/m")),
            0o700,
            "no mode is set on a folder the walk did not make"
        );
        assert!(names(&b.join("proj/m")).is_empty());
    }

    /// restores through the hook route inside a folder with `mode`, the way an agent's Write
    /// tool would have changed the file there.
    #[cfg(unix)]
    fn restore_in_a_folder_with_mode(mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        /// puts the folder's mode back however the test ends, so it can be cleaned up
        struct Reopen(PathBuf);
        impl Drop for Reopen {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let (d, store) = setup();
        let b = base(&d);
        let dir = b.join("drop");
        fs::create_dir(&dir).unwrap();
        let f = dir.join("f.txt");
        fs::write(&f, "before\n").unwrap();
        let _reopen = Reopen(dir.clone());
        fs::set_permissions(&dir, fs::Permissions::from_mode(mode)).unwrap();
        let payload = |event: &str| {
            serde_json::json!({
                "session_id": "s",
                "cwd": b,
                "hook_event_name": event,
                "tool_name": "Write",
                "tool_input": { "file_path": f, "content": "after\n" },
                "tool_use_id": "t1",
            })
            .to_string()
        };
        let pre = crate::hook::HookInput::parse(&payload("PreToolUse")).unwrap();
        crate::hook::pre(&store, &pre, "claude-code").unwrap();
        fs::write(&f, "after\n").unwrap();
        let post = crate::hook::HookInput::parse(&payload("PostToolUse")).unwrap();
        crate::hook::post(&store, &post, "claude-code").unwrap();
        let a = store
            .list(&Filter::default())
            .unwrap()
            .into_iter()
            .find(|a| a.kind == Kind::FileWrite)
            .expect("the hook recorded the write");
        assert!(a.reversible, "{a:?}");
        let u = undo_one(&store, a.id, &UndoOpts::cli(false));
        assert!(u.is_ok(), "mode {mode:o}: {:#}", u.unwrap_err());
        assert_eq!(fs::read(&f).unwrap(), b"before\n", "mode {mode:o}");
        assert_eq!(mode_of_path(&dir), mode, "the folder keeps its mode");
    }

    #[cfg(unix)]
    #[test]
    fn a_restore_works_in_a_folder_that_can_be_entered_but_not_listed() {
        restore_in_a_folder_with_mode(0o311);
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_entered_is_a_refusal_that_names_it() {
        use std::os::unix::fs::PermissionsExt;
        struct Reopen(PathBuf);
        impl Drop for Reopen {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let (d, store) = setup();
        let b = base(&d);
        let locked = b.join("locked");
        fs::create_dir(&locked).unwrap();
        let f = locked.join("f.txt");
        let id = record_change(&store, &f, b"old\n", Some(0o644), None);
        let _reopen = Reopen(locked.clone());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
        let probe = fs::symlink_metadata(locked.join("f.txt"));
        if probe.err().map(|e| e.kind()) != Some(std::io::ErrorKind::PermissionDenied) {
            // running as root, where permissions do not apply
            return;
        }
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        let text = err.to_string();
        assert!(text.contains("cannot be opened"), "{text}");
        assert!(text.contains(&*locked.to_string_lossy()), "{text}");
        assert_eq!(text.lines().count(), 1, "{text}");
    }

    #[cfg(unix)]
    #[test]
    fn the_bytes_checked_before_a_delete_are_those_of_the_file_deleted() {
        let _r = ResetAll;
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj")).unwrap();
        let f = b.join("proj/f.txt");
        fs::write(&f, "made\n").unwrap();
        let id = record_create(&store, &f, b"made\n");
        let (f2, other, made) = (f.clone(), b.join("proj/other"), b.join("proj/made"));
        fs::write(&other, "someone else's\n").unwrap();
        seam::set(move |stage| match stage {
            // another file is at the name when the undo opens it
            Stage::Opened => {
                fs::rename(&f2, &made).unwrap();
                fs::rename(&other, &f2).unwrap();
            }
            // the agent's file is back for any second look at the bytes
            Stage::Identified => {
                fs::rename(&f2, &other).unwrap();
                fs::rename(&made, &f2).unwrap();
            }
            // and the opened file is back at the name for the identity check
            Stage::Commit => {
                fs::rename(&f2, &made).unwrap();
                fs::rename(&other, &f2).unwrap();
            }
            _ => {}
        });
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        // the opened file had other bytes, so nothing is deleted
        assert_eq!(fs::read(&f).unwrap(), b"made\n");
        assert_eq!(fs::read(b.join("proj/other")).unwrap(), b"someone else's\n");
    }

    #[cfg(unix)]
    #[test]
    fn a_lasting_einval_stays_an_error_and_is_not_called_a_change() {
        let (d, _store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj")).unwrap();
        let f = b.join("proj/f.txt");
        fs::write(&f, "kept\n").unwrap();
        let parent = crate::platform::at::Parent::open(&b.join("proj"), false).unwrap();
        let name = std::ffi::OsStr::new("f.txt");
        let expected = snapshot::capture_at(&parent, name).unwrap();
        // a file system that will not take the temporary name gives EINVAL every time, with
        // the folder and the file just as the undo found them
        let e = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::EINVAL))
            .context("creating a temporary file beside the target");
        let judged = step_failed(&parent, &f, name, &expected, e);
        assert!(!judged.is::<Refused>(), "{judged:#}");
        assert!(
            format!("{judged:#}").starts_with("creating a temporary file"),
            "{judged:#}"
        );
        // a name that vanished between two calls is still a change
        let e = anyhow::Error::new(std::io::Error::from_raw_os_error(libc::ENOENT));
        let judged = step_failed(&parent, &f, name, &expected, e);
        assert!(judged.is::<Refused>(), "{judged:#}");
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_that_cannot_be_made_is_an_error_that_names_the_folder_above() {
        use std::os::unix::fs::PermissionsExt;
        struct Reopen(PathBuf);
        impl Drop for Reopen {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let (d, store) = setup();
        let b = base(&d);
        let holder = b.join("proj/holder");
        fs::create_dir_all(&holder).unwrap();
        // the file and the folder that held it were deleted, so the restore must make it
        let f = holder.join("gone/f.txt");
        let id = record_change(&store, &f, b"gone\n", Some(0o644), None);
        let _reopen = Reopen(holder.clone());
        fs::set_permissions(&holder, fs::Permissions::from_mode(0o555)).unwrap();
        if fs::create_dir(holder.join("probe")).is_ok() {
            // running as root, where permissions do not apply
            return;
        }
        let err = undo_one(&store, id, &UndoOpts::cli(false)).unwrap_err();
        assert!(!err.is::<Refused>(), "{err:#}");
        let text = format!("{err:#}");
        let want = format!(
            "making a folder in {} for {}: ",
            holder.display(),
            f.display()
        );
        assert!(text.starts_with(&want), "{text}");
        assert!(text.contains("Permission denied"), "{text}");
        assert!(names(&holder).is_empty(), "{:?}", names(&holder));
        assert_eq!(store.require(id).unwrap().status, Status::Recorded);
        assert_eq!(store.list(&Filter::default()).unwrap().len(), 1);
    }

    #[test]
    fn a_temporary_name_always_fits_in_one_folder_entry() {
        let short = temp_name("f.txt");
        assert!(short.starts_with(".f.txt.footprints-"), "{short}");
        assert_eq!(short.len(), ".f.txt.footprints-".len() + 12, "{short}");
        for name in [
            "a".repeat(NAME_MAX),
            "\u{20ac}".repeat(NAME_MAX / 3),
            format!("a{}", "\u{20ac}".repeat(84)),
            "\u{1f600}".repeat(63),
        ] {
            let t = temp_name(&name);
            assert!(t.len() <= NAME_MAX, "{} bytes", t.len());
            assert!(t.contains(".footprints-"), "{t}");
            // a character is at most four bytes, so no more is cut than needed
            assert!(t.len() > NAME_MAX - 4, "{} bytes", t.len());
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_file_with_a_name_of_255_bytes_is_restored() {
        let (d, store) = setup();
        let b = base(&d);
        fs::create_dir_all(b.join("proj")).unwrap();
        let name = format!("{}.txt", "a".repeat(NAME_MAX - 4));
        assert_eq!(name.len(), 255);
        let f = b.join("proj").join(&name);
        fs::write(&f, "after\n").unwrap();
        let id = record_change(&store, &f, b"before\n", Some(0o644), Some(b"after\n"));
        let done = undo_one(&store, id, &UndoOpts::cli(false));
        assert!(done.is_ok(), "{:#}", done.unwrap_err());
        assert_eq!(fs::read(&f).unwrap(), b"before\n");
        assert_eq!(names(&b.join("proj")), vec![name]);
        assert!(temp_files(&b).is_empty(), "{:?}", temp_files(&b));
    }

    /// the only partial session undo: a step that meets a change after the simulation passed
    /// stops the undo there. The message names what was already undone and the batch that
    /// reverses it. That batch then really does put the first file back.
    #[test]
    fn session_undo_reports_what_was_already_undone_when_a_step_fails() {
        let _r = Reset;
        let (d, store) = setup();
        let b = base(&d);
        let (fa, fb) = (b.join("a.txt"), b.join("b.txt"));
        fs::write(&fa, "a2\n").unwrap();
        fs::write(&fb, "b2\n").unwrap();
        let ida = record_change(&store, &fa, b"a1\n", None, Some(b"a2\n"));
        let idb = record_change(&store, &fb, b"b1\n", None, Some(b"b2\n"));
        // newest first, so b is step 1 and a is step 2. Someone writes a just before its
        // rename, after the whole session was simulated
        let (target, mut commits) = (fa.clone(), 0);
        seam::set(move |stage| {
            if stage == Stage::Commit {
                commits += 1;
                if commits == 2 {
                    fs::write(&target, "outside\n").unwrap();
                }
            }
        });
        let o = UndoOpts::cli(false);
        let err = undo_session(&store, "s1", &o).unwrap_err();
        seam::clear();
        assert!(err.is::<Refused>(), "{err:#}");
        let msg = err.to_string();
        assert!(
            msg.starts_with(&format!(
                "undo stopped at step 2 of 2, #{ida} ({}): ",
                fa.display()
            )),
            "{msg}"
        );
        assert!(msg.contains("changed while the undo was running"), "{msg}");
        assert!(
            msg.contains(&format!("\nalready undone: #{idb}\n")),
            "{msg}"
        );
        assert!(
            msg.ends_with(&format!(
                "Those can be reversed with `footprints undo --session {}`",
                o.batch
            )),
            "{msg}"
        );
        assert_eq!(fs::read(&fb).unwrap(), b"b1\n");
        assert_eq!(fs::read(&fa).unwrap(), b"outside\n");
        assert_eq!(store.require(idb).unwrap().status, Status::Undone);
        assert_eq!(store.require(ida).unwrap().status, Status::Recorded);

        let back = undo_session(&store, &o.batch, &UndoOpts::cli(false)).unwrap();
        assert_eq!(back.done.len(), 1);
        assert_eq!(fs::read(&fb).unwrap(), b"b2\n");
        assert_eq!(fs::read(&fa).unwrap(), b"outside\n");
        assert_eq!(store.require(idb).unwrap().status, Status::Recorded);
    }
}
