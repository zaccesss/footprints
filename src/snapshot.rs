//! walking a directory and capturing file images into the blob store.

use crate::store::{Action, CacheKey, Kind, Store, now_ms};
use anyhow::Result;
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

/// directories that are either rebuilt from source or tracked by their own tool, so copying
/// them would cost a lot and protect nothing.
pub const SKIP_DIRS: &[&str] = &[".git", "target", "node_modules"];

const DEFAULT_MAX_FILE_BYTES: u64 = 32 * 1024 * 1024;
const DEFAULT_MAX_FILES: usize = 10_000;

/// files above this size are recorded but not stored, so one large log cannot fill the disk.
pub fn max_file_bytes() -> u64 {
    #[cfg(test)]
    if let Some(n) = seam::LIMIT.with(|l| l.get()) {
        return n;
    }
    env_number("FOOTPRINTS_MAX_FILE_BYTES").unwrap_or(DEFAULT_MAX_FILE_BYTES)
}

/// a walk stops here, so a command run from the home directory does not copy the whole disk.
pub fn max_files() -> usize {
    env_number("FOOTPRINTS_MAX_FILES")
        .map(|n| n as usize)
        .unwrap_or(DEFAULT_MAX_FILES)
}

fn env_number(name: &str) -> Option<u64> {
    std::env::var(name).ok().and_then(|v| v.trim().parse().ok())
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Meta {
    pub size: u64,
    pub mtime_ns: i64,
    pub mode: Option<u32>,
    #[serde(default)]
    pub ino: u64,
    #[serde(default)]
    pub ctime_ns: i64,
}

impl Meta {
    pub fn of(path: &Path, md: &fs::Metadata) -> Meta {
        let mtime_ns = md
            .modified()
            .ok()
            .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
            .map(|d| d.as_nanos() as i64)
            .unwrap_or(0);
        let (ino, ctime_ns) = crate::platform::file_identity(path, md);
        Meta {
            size: md.len(),
            mtime_ns,
            mode: mode_of(md),
            ino,
            ctime_ns,
        }
    }

    fn cache_key<'a>(&self, path: &'a str) -> CacheKey<'a> {
        CacheKey {
            path,
            size: self.size as i64,
            mtime_ns: self.mtime_ns,
            ino: self.ino as i64,
            ctime_ns: self.ctime_ns,
        }
    }
}

#[cfg(unix)]
pub fn mode_of(md: &fs::Metadata) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    Some(md.permissions().mode() & 0o7777)
}

/// Windows has no mode bits, only the read-only attribute, so that one flag is recorded as
/// 0o444 or 0o644. Never 0o666: a ledger moved to a Unix machine must not make a file
/// world-writable.
#[cfg(windows)]
pub fn mode_of(md: &fs::Metadata) -> Option<u32> {
    Some(mode_from_readonly(md.permissions().readonly()))
}

#[cfg(not(any(unix, windows)))]
pub fn mode_of(_md: &fs::Metadata) -> Option<u32> {
    None
}

/// the mode recorded for a file with or without the Windows read-only attribute.
pub fn mode_from_readonly(readonly: bool) -> u32 {
    if readonly { 0o444 } else { 0o644 }
}

/// whether a recorded mode means read-only: no write bit for anyone.
pub fn readonly_from_mode(mode: u32) -> bool {
    mode & 0o222 == 0
}

#[cfg(unix)]
pub fn set_mode(path: &Path, mode: Option<u32>) -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    if let Some(m) = mode {
        fs::set_permissions(path, fs::Permissions::from_mode(m))?;
    }
    Ok(())
}

#[cfg(not(unix))]
pub fn set_mode(_path: &Path, _mode: Option<u32>) -> Result<()> {
    Ok(())
}

/// puts a recorded mode back on a file: the full mode on Unix, only the read-only attribute
/// on Windows. None means no mode was recorded, so nothing changes.
#[cfg(unix)]
pub fn restore_mode(path: &Path, mode: Option<u32>) -> Result<()> {
    set_mode(path, mode)
}

#[cfg(windows)]
pub fn restore_mode(path: &Path, mode: Option<u32>) -> Result<()> {
    if let Some(m) = mode {
        let mut perms = fs::metadata(path)?.permissions();
        perms.set_readonly(readonly_from_mode(m));
        fs::set_permissions(path, perms)?;
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
pub fn restore_mode(_path: &Path, _mode: Option<u32>) -> Result<()> {
    Ok(())
}

pub use crate::platform::normalise;

#[derive(Debug, Default)]
pub struct Walk {
    pub files: BTreeMap<PathBuf, Meta>,
    /// symlinks and where they point. They are recorded so a change involving one is shown,
    /// but they are never followed or restored.
    pub links: BTreeMap<PathBuf, PathBuf>,
    /// true when the walk hit the file limit, so changes beyond it were not seen
    pub truncated: bool,
    /// directories whose contents were not looked at (`.git`, `target`, `node_modules` and
    /// unreadable ones) plus entries whose names are not UTF-8. Files appearing from one of
    /// these look new but may be the only copy of existing data.
    pub opaque: BTreeSet<PathBuf>,
}

/// lists regular files and symlinks under `root`.
pub fn walk(root: &Path, exclude: &[PathBuf], limit: usize) -> Result<Walk> {
    let mut out = Walk::default();
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(_) => {
                out.opaque.insert(dir);
                continue;
            }
        };
        let mut sorted: Vec<_> = entries.filter_map(|e| e.ok()).collect();
        sorted.sort_by_key(|e| e.file_name());
        for entry in sorted {
            let path = entry.path();
            if exclude.iter().any(|x| path.starts_with(x)) {
                continue;
            }
            // the ledger stores paths as UTF-8 text, so other names cannot be restored exactly
            if entry.file_name().to_str().is_none() {
                out.opaque.insert(path);
                continue;
            }
            let Ok(md) = fs::symlink_metadata(&path) else {
                out.opaque.insert(path);
                continue;
            };
            if md.file_type().is_symlink() {
                let target = fs::read_link(&path).unwrap_or_default();
                out.links.insert(path, target);
            } else if md.is_dir() {
                let name = entry.file_name();
                if SKIP_DIRS.iter().any(|s| name == *s) {
                    out.opaque.insert(path);
                } else {
                    stack.push(path);
                }
            } else if md.is_file() {
                if out.files.len() >= limit {
                    out.truncated = true;
                    return Ok(out);
                }
                let meta = Meta::of(&path, &md);
                out.files.insert(path, meta);
            }
        }
    }
    Ok(out)
}

/// what a file looked like at one moment.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Image {
    pub exists: bool,
    pub hash: Option<String>,
    pub size: Option<i64>,
    pub mode: Option<u32>,
    /// why the contents were not stored, when something exists at the path but cannot be
    /// restored: too large, a symlink or a directory
    pub unstored: Option<String>,
    /// where the path points when it is a symlink
    pub link: Option<PathBuf>,
}

impl Image {
    /// true when the path is absent or its exact bytes are in the blob store, so whatever is
    /// there now can be brought back after it is overwritten.
    pub fn recoverable(&self) -> bool {
        !self.exists || (self.unstored.is_none() && self.hash.is_some())
    }
}

/// captures what is at a path by reading it. Undo and conflict checks always use this, never
/// the cache.
pub fn capture(store: &Store, path: &Path) -> Result<Image> {
    capture_inner(store, path, None)
}

/// a key and hash waiting to be written to the file cache in one batch.
pub type CacheEntry = (String, Meta, String);

/// a recently modified file may still be changing within one timestamp tick (Linux mtimes can
/// be coarse), so the cache is only trusted for files untouched for this long.
const CACHE_MIN_AGE_NS: i64 = 2_000_000_000;

/// points inside a capture where a test can change the disk, to stand in for another process
/// racing it.
#[cfg(test)]
pub(crate) mod seam {
    use std::cell::{Cell, RefCell};

    thread_local! {
        /// a size limit for this test thread only, so over-limit tests need no large files
        /// and no change to the process environment
        pub static LIMIT: Cell<Option<u64>> = const { Cell::new(None) };
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Stage {
        /// after the first look at the path, before it is opened
        Looked,
        /// after an open failed, before the path is looked at again
        OpenFailed,
        /// after the open file's metadata was read, before its bytes are
        Opened,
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
    Looked,
    OpenFailed,
    Opened,
}

#[cfg(not(test))]
#[inline(always)]
fn hit(_stage: Stage) {}

fn link_image(target: PathBuf) -> Image {
    Image {
        exists: true,
        size: Some(0),
        unstored: Some("it is a symlink".into()),
        link: Some(target),
        ..Default::default()
    }
}

fn special_image(is_dir: bool) -> Image {
    Image {
        exists: true,
        size: Some(0),
        unstored: Some(if is_dir {
            "it is a directory".into()
        } else {
            "it is not a regular file".into()
        }),
        ..Default::default()
    }
}

/// what a path is when it is not a regular file, from metadata that did not follow a link.
fn not_a_file(path: &Path, md: &fs::Metadata) -> Option<Image> {
    if md.file_type().is_symlink() {
        return Some(link_image(fs::read_link(path).unwrap_or_default()));
    }
    (!md.is_file()).then(|| special_image(md.is_dir()))
}

fn too_large(img: &mut Image) {
    img.unstored = Some(format!(
        "it is larger than {} bytes (FOOTPRINTS_MAX_FILE_BYTES)",
        max_file_bytes()
    ));
}

/// reads at most `max + 1` bytes, so a file that grows while it is read can never make the
/// read unbounded. None means it went over `max`.
fn read_limited(f: impl std::io::Read, max: u64) -> Result<Option<Vec<u8>>> {
    use std::io::Read;
    let mut bytes = Vec::new();
    f.take(max.saturating_add(1)).read_to_end(&mut bytes)?;
    Ok((bytes.len() as u64 <= max).then_some(bytes))
}

/// a path that kept changing while it was being read, so no consistent image of it could be
/// taken. An undo turns this into a refusal.
#[derive(Debug)]
pub struct Changed(pub String);

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for Changed {}

/// true when an open failed because the path itself changed (it vanished or a link or a
/// non-folder took the place of one of its parts) rather than for a lasting reason such as
/// a permission.
fn path_moved(e: &std::io::Error) -> bool {
    use std::io::ErrorKind;
    // a link loop is only reported as such on Unix
    #[cfg(unix)]
    let looped = e.raw_os_error() == Some(libc::ELOOP);
    #[cfg(not(unix))]
    let looped = false;
    looped || matches!(e.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory)
}

/// how many times a capture looks again when a regular file is seen both before and after an
/// open that found none, which only happens while the path is being changed.
const CAPTURE_TRIES: usize = 3;

fn changed_while_read(path: &Path) -> anyhow::Error {
    Changed(format!(
        "{} changed while it was being read",
        crate::output::sanitise(&path.to_string_lossy())
    ))
    .into()
}

/// a path that could not be looked at for a reason other than it not being there, such as a
/// folder above it that cannot be entered. An undo turns this into a refusal that names the
/// folder. Everywhere else it is an error, the same as a file that cannot be read.
#[derive(Debug)]
pub struct LookFailed {
    pub path: PathBuf,
    pub err: std::io::Error,
}

impl std::fmt::Display for LookFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "looking at {}",
            crate::output::sanitise(&self.path.to_string_lossy())
        )
    }
}

impl std::error::Error for LookFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.err)
    }
}

/// a file that is there but could not be opened for reading, such as one with mode 000. Its
/// message is the one a failed read always gave, so an undo reports it as before.
#[derive(Debug)]
pub struct ReadFailed {
    pub path: PathBuf,
    pub err: std::io::Error,
}

impl std::fmt::Display for ReadFailed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "reading {}",
            crate::output::sanitise(&self.path.to_string_lossy())
        )
    }
}

impl std::error::Error for ReadFailed {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.err)
    }
}

/// true for a capture that failed only because the path could not be looked at or read.
pub fn unseen(err: &anyhow::Error) -> bool {
    err.is::<LookFailed>() || err.is::<ReadFailed>()
}

/// how many single files a note names before it only counts the rest.
const NAMED_FILES: usize = 5;

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Why {
    Looked,
    Read,
    ReadBefore,
}

impl Why {
    fn one(self) -> &'static str {
        match self {
            Why::Looked => "could not be looked at, so its change was not recorded",
            Why::Read => "could not be read, so its change was not recorded",
            Why::ReadBefore => {
                "could not be read before the command, so its old contents were not stored"
            }
        }
    }

    fn many(self) -> &'static str {
        match self {
            Why::Looked => "could not be looked at, so their changes were not recorded",
            Why::Read => "could not be read, so their changes were not recorded",
            Why::ReadBefore => {
                "could not be read before the command, so their old contents were not stored"
            }
        }
    }
}

/// the paths a shell hook or a run could not look at or read, kept for the command's note. A
/// recorder takes each one here and goes on, so one locked folder or unreadable file neither
/// leaves the command pending nor loses the paths after it. Such a path gets no row: nothing
/// is known about it, so it is never called created, deleted or written. A locked folder is
/// named once with a count and only the first few single files are named, so the note stays
/// short however many files there are.
#[derive(Default)]
pub struct Unseen {
    folders: BTreeMap<PathBuf, usize>,
    files: BTreeMap<Why, Vec<PathBuf>>,
}

impl Unseen {
    /// takes a capture of `path` that failed with `err`. `opaque` holds the folders the walk
    /// after the command could not list. Any error other than a failed look or read is handed
    /// back.
    pub fn take(
        &mut self,
        path: &Path,
        err: anyhow::Error,
        opaque: &BTreeSet<PathBuf>,
    ) -> Result<()> {
        if err.is::<ReadFailed>() {
            self.file(Why::Read, path);
            return Ok(());
        }
        if !err.is::<LookFailed>() {
            return Err(err);
        }
        // the outermost folder that could not be listed is the one that was locked
        match opaque
            .iter()
            .filter(|d| path.starts_with(d) && path != d.as_path())
            .min_by_key(|d| d.components().count())
        {
            Some(dir) => *self.folders.entry(dir.clone()).or_default() += 1,
            None => self.file(Why::Looked, path),
        }
        Ok(())
    }

    /// a file the shell pre hook could not read, so no copy of it was kept.
    pub fn unread_before(&mut self, path: &Path) {
        self.file(Why::ReadBefore, path);
    }

    fn file(&mut self, why: Why, path: &Path) {
        self.files.entry(why).or_default().push(path.to_path_buf());
    }

    /// the sentences for the command's note, none when everything was seen.
    pub fn notes(&self) -> Vec<String> {
        let mut out = Vec::new();
        for (dir, n) in self.folders.iter().take(NAMED_FILES) {
            out.push(format!(
                "{} could not be entered, so changes to {n} file(s) inside it were not recorded",
                dir.display()
            ));
        }
        if self.folders.len() > NAMED_FILES {
            let rest: Vec<_> = self.folders.values().skip(NAMED_FILES).collect();
            out.push(format!(
                "{} more folder(s) could not be entered, so changes to {} file(s) inside them \
                 were not recorded",
                rest.len(),
                rest.into_iter().sum::<usize>()
            ));
        }
        for (why, paths) in &self.files {
            for p in paths.iter().take(NAMED_FILES) {
                out.push(format!("{} {}", p.display(), why.one()));
            }
            if paths.len() > NAMED_FILES {
                out.push(format!(
                    "{} more file(s) {}",
                    paths.len() - NAMED_FILES,
                    why.many()
                ));
            }
        }
        out
    }
}

/// what a failed look at a path means. Only a missing name or a missing folder on the way
/// means nothing is there. Any other failure is an error that names the path: taking it as
/// absent would let a hook record a file that is there as created (so an undo would delete
/// it) and let an undo report it as gone.
fn failed_look(path: &Path, err: std::io::Error) -> Result<Image> {
    use std::io::ErrorKind;
    if matches!(err.kind(), ErrorKind::NotFound | ErrorKind::NotADirectory) {
        return Ok(Image::default());
    }
    Err(LookFailed {
        path: path.to_path_buf(),
        err,
    }
    .into())
}

fn capture_inner(store: &Store, path: &Path, cache: Option<&mut Vec<CacheEntry>>) -> Result<Image> {
    for _ in 0..CAPTURE_TRIES {
        // the first look never opens anything, so a folder, FIFO or device is reported
        // without being touched
        let md = match fs::symlink_metadata(path) {
            Ok(md) => md,
            Err(e) => return failed_look(path, e),
        };
        if let Some(img) = not_a_file(path, &md) {
            return Ok(img);
        }
        hit(Stage::Looked);
        let e = match crate::platform::open_nofollow(path) {
            Ok(f) => return read_open(store, path, f, cache),
            Err(e) => e,
        };
        hit(Stage::OpenFailed);
        // the open failed, so what is there now is reported instead
        match fs::symlink_metadata(path) {
            Err(e) => return failed_look(path, e),
            Ok(md) => {
                if let Some(img) = not_a_file(path, &md) {
                    return Ok(img);
                }
            }
        }
        if !path_moved(&e) {
            return Err(ReadFailed {
                path: path.to_path_buf(),
                err: e,
            }
            .into());
        }
        // a regular file both before and after an open that found none means the path is
        // being changed right now, so it is looked at again from the start
    }
    Err(changed_while_read(path))
}

/// the rest of a capture, from a file opened without following a link: everything comes from
/// the open handle, which cannot be swapped any more.
fn read_open(
    store: &Store,
    path: &Path,
    f: fs::File,
    cache: Option<&mut Vec<CacheEntry>>,
) -> Result<Image> {
    let md = f.metadata()?;
    if !md.is_file() {
        return Ok(special_image(md.is_dir()));
    }
    let meta = Meta::of(path, &md);
    let mut img = Image {
        exists: true,
        size: Some(meta.size as i64),
        mode: meta.mode,
        ..Default::default()
    };
    if meta.size > max_file_bytes() {
        too_large(&mut img);
        return Ok(img);
    }
    let key = path.to_string_lossy().into_owned();
    let now_ns = chrono::Utc::now().timestamp_nanos_opt().unwrap_or(i64::MAX);
    // without a change time a same-size rewrite that keeps the mtime would look unchanged.
    // FAT and exFAT on Windows give a file index but no change time
    let settled = meta.ctime_ns != 0 && now_ns.saturating_sub(meta.mtime_ns) > CACHE_MIN_AGE_NS;
    if settled
        && cache.is_some()
        && let Some(h) = store.cache_get(meta.cache_key(&key))?
    {
        img.hash = Some(h);
        return Ok(img);
    }
    hit(Stage::Opened);
    let Some(bytes) = read_limited(f, max_file_bytes())? else {
        too_large(&mut img);
        return Ok(img);
    };
    let h = store.blobs.put(&bytes)?;
    // a cache entry is only trusted when the bytes read are exactly the size in its key;
    // otherwise the file changed during the read and the key describes other contents
    if let Some(entries) = cache
        && settled
        && bytes.len() as u64 == meta.size
    {
        entries.push((key, meta, h.clone()));
    }
    img.size = Some(bytes.len() as i64);
    img.hash = Some(h);
    Ok(img)
}

/// the image of a file that is already open, hashed from that very handle and not stored.
/// An undo uses it so the bytes it checks belong to the descriptor whose identity it compares.
pub fn image_of_open(f: &fs::File) -> Result<Image> {
    let md = f.metadata()?;
    if !md.is_file() {
        return Ok(special_image(md.is_dir()));
    }
    let mut img = Image {
        exists: true,
        size: Some(md.len() as i64),
        mode: mode_of(&md),
        ..Default::default()
    };
    if md.len() > max_file_bytes() {
        too_large(&mut img);
        return Ok(img);
    }
    let Some(bytes) = read_limited(f, max_file_bytes())? else {
        too_large(&mut img);
        return Ok(img);
    };
    img.size = Some(bytes.len() as i64);
    img.hash = Some(crate::blob::hash_bytes(&bytes));
    Ok(img)
}

/// [`capture`] for one name inside a folder opened through [`crate::platform::at::Parent`],
/// without following a symlink anywhere. Nothing is stored: the hash is computed from the
/// bytes read, which is all an undo needs to see whether the file is still what it examined.
#[cfg(unix)]
pub fn capture_at(parent: &crate::platform::at::Parent, name: &std::ffi::OsStr) -> Result<Image> {
    use crate::platform::at::EntryKind;
    let look = |parent: &crate::platform::at::Parent| -> Result<Option<Image>> {
        Ok(match parent.stat(name)? {
            None => Some(Image::default()),
            Some(e) => match e.kind {
                EntryKind::Link => Some(link_image(parent.read_link(name).unwrap_or_default())),
                EntryKind::Dir => Some(special_image(true)),
                EntryKind::Other => Some(special_image(false)),
                EntryKind::File => None,
            },
        })
    };
    if let Some(img) = look(parent)? {
        return Ok(img);
    }
    let f = match parent.open_read(name) {
        Ok(f) => f,
        Err(e) => {
            return match look(parent)? {
                Some(img) => Ok(img),
                None if path_moved(&e) => Err(changed_while_read(&parent.path().join(name))),
                None => Err(e.into()),
            };
        }
    };
    image_of_open(&f)
}

/// a stored list of every file under a directory, used to find what a command changed. Hashes
/// are present for a Bash hook manifest and absent for a run, whose pre-images are staged
/// copies instead.
#[derive(Debug, Default, Serialize, Deserialize)]
pub struct Manifest {
    pub root: PathBuf,
    pub truncated: bool,
    pub files: BTreeMap<PathBuf, ManifestEntry>,
    #[serde(default)]
    pub opaque: BTreeSet<PathBuf>,
    #[serde(default)]
    pub links: BTreeMap<PathBuf, PathBuf>,
    /// files a shell pre hook could not read. Each stays in `files` with no hash, so a change
    /// to it is still seen but never offered as reversible
    #[serde(default, skip_serializing_if = "BTreeSet::is_empty")]
    pub unread: BTreeSet<PathBuf>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub meta: Meta,
    /// none when the file was too large to store or was staged instead
    pub hash: Option<String>,
}

impl Manifest {
    pub fn from_walk(root: &Path, w: &Walk) -> Manifest {
        Manifest {
            root: root.to_path_buf(),
            truncated: w.truncated,
            files: w
                .files
                .iter()
                .map(|(p, m)| {
                    (
                        p.clone(),
                        ManifestEntry {
                            meta: *m,
                            hash: None,
                        },
                    )
                })
                .collect(),
            opaque: w.opaque.clone(),
            links: w.links.clone(),
            unread: BTreeSet::new(),
        }
    }

    pub fn metas(&self) -> BTreeMap<PathBuf, Meta> {
        self.files
            .iter()
            .map(|(p, e)| (p.clone(), e.meta))
            .collect()
    }
}

/// builds the manifest a Bash hook compares against afterwards. Cache writes are collected and
/// committed in one short transaction at the end, so parallel hooks are not kept waiting on the
/// database lock while files are read.
pub fn build_manifest(store: &Store, root: &Path, exclude: &[PathBuf]) -> Result<Manifest> {
    let w = walk(root, exclude, max_files())?;
    let mut m = Manifest::from_walk(root, &w);
    if m.truncated {
        // a partial manifest would report files beyond the limit as deleted, so none is kept
        m.files.clear();
        return Ok(m);
    }
    let budget = snapshot_budget();
    let deadline = std::time::Instant::now() + snapshot_time_budget();
    let mut fresh: u64 = 0;
    let mut entries = Vec::new();
    for (path, meta) in &w.files {
        if std::time::Instant::now() > deadline {
            m.truncated = true;
            break;
        }
        let key = path.to_string_lossy();
        let cached = store.cache_get(meta.cache_key(&key))?;
        if cached.is_none() && meta.size <= max_file_bytes() {
            fresh += meta.size;
            if fresh > budget {
                m.truncated = true;
                break;
            }
        }
        let img = match capture_inner(store, path, Some(&mut entries)) {
            Ok(img) => img,
            // one file that cannot be read must not cost every other file its pre-image
            Err(e) if unseen(&e) => {
                m.unread.insert(path.clone());
                continue;
            }
            Err(e) => return Err(e),
        };
        if let Some(e) = m.files.get_mut(path) {
            e.hash = img.hash;
        }
    }
    if m.truncated {
        m.files.clear();
    }
    // the cache is kept even when the budget ran out, so a later call gets further
    store.batch(|store| {
        for (k, meta, h) in &entries {
            store.cache_put(meta.cache_key(k), h)?;
        }
        Ok(())
    })?;
    Ok(m)
}

const DEFAULT_SNAPSHOT_BUDGET: u64 = 256 * 1024 * 1024;
const DEFAULT_SNAPSHOT_SECONDS: u64 = 10;

/// cold reads can be far slower than the byte budget suggests, so a hook snapshot also stops
/// after this long. The command hook timeout is 600 seconds by default, but an agent waits on
/// every hook call, so the budget is kept far below it.
pub fn snapshot_time_budget() -> std::time::Duration {
    std::time::Duration::from_secs(
        env_number("FOOTPRINTS_SNAPSHOT_SECONDS").unwrap_or(DEFAULT_SNAPSHOT_SECONDS),
    )
}

/// the most new bytes one shell hook snapshot reads, so a first call in a large project cannot
/// stall the agent.
pub fn snapshot_budget() -> u64 {
    env_number("FOOTPRINTS_SNAPSHOT_BUDGET_BYTES").unwrap_or(DEFAULT_SNAPSHOT_BUDGET)
}

/// true when a directory that was not looked inside appeared, disappeared or became readable,
/// since files that seem new may then be moved existing data.
pub fn opaque_changed(before: &BTreeSet<PathBuf>, after: &BTreeSet<PathBuf>) -> bool {
    before != after
}

pub const OPAQUE_NOTE: &str = "a skipped or unreadable directory (.git, target, node_modules or \
     one without read access) changed during this command, so this new file may be moved \
     existing data. It is not deleted on undo";

/// paths that may differ between two walks: files added, removed or with different metadata
/// plus symlinks added, removed or repointed. Callers confirm file changes by hash, since a
/// touched file may be unchanged.
pub fn candidates(
    before: &BTreeMap<PathBuf, Meta>,
    before_links: &BTreeMap<PathBuf, PathBuf>,
    after: &Walk,
) -> Vec<PathBuf> {
    let mut out: BTreeSet<PathBuf> = BTreeSet::new();
    for (p, m) in before {
        match after.files.get(p) {
            Some(n) if n == m => {}
            _ => {
                out.insert(p.clone());
            }
        }
    }
    for p in after.files.keys() {
        if !before.contains_key(p) {
            out.insert(p.clone());
        }
    }
    for (p, t) in before_links {
        if after.links.get(p) != Some(t) {
            out.insert(p.clone());
        }
    }
    for (p, t) in &after.links {
        if before_links.get(p) != Some(t) {
            out.insert(p.clone());
        }
    }
    out.into_iter().collect()
}

/// what was at a path before a command ran.
pub enum Before {
    Absent,
    /// a regular file; `stored` is the blob hash of its contents when they could be kept
    File {
        meta: Meta,
        stored: Option<String>,
    },
    Link(PathBuf),
}

/// builds the ledger entry for one path a command may have changed. None means the path is in
/// fact unchanged. Anything footprints cannot put back exactly is marked not reversible
/// with the reason in its note.
pub fn change_action(
    store: &Store,
    parent: &Action,
    path: &Path,
    before: Before,
    opaque_moved: bool,
) -> Result<Option<Action>> {
    let img = capture(store, path)?;
    change_action_from(parent, path, before, opaque_moved, img)
}

/// [`change_action`] with an image the caller already captured, so the post-image recorded is
/// exactly the one the caller saw.
pub fn change_action_from(
    parent: &Action,
    path: &Path,
    before: Before,
    opaque_moved: bool,
    img: Image,
) -> Result<Option<Action>> {
    let unchanged = match &before {
        Before::Absent => !img.exists,
        Before::File {
            stored: Some(h), ..
        } => img.exists && img.link.is_none() && img.hash.as_ref() == Some(h),
        Before::File { stored: None, .. } => false,
        Before::Link(t) => img.link.as_ref() == Some(t),
    };
    if unchanged {
        return Ok(None);
    }
    let existed = !matches!(before, Before::Absent);
    let mut a = Action::new(
        &parent.agent,
        &parent.session,
        Kind::for_file(existed, img.exists),
        &path.to_string_lossy(),
    );
    let mut reasons: Vec<String> = Vec::new();
    match &before {
        Before::Absent => {}
        Before::File { meta, stored } => {
            a.pre_hash = stored.clone();
            a.pre_size = Some(meta.size as i64);
            a.pre_mode = meta.mode;
            if stored.is_none() {
                reasons.push(format!(
                    "the old contents were not stored (larger than {} bytes or unreadable)",
                    max_file_bytes()
                ));
            }
        }
        Before::Link(t) => {
            a.pre_size = Some(0);
            reasons.push(format!(
                "it was a symlink to {} before; symlinks are recorded but not restored",
                t.display()
            ));
        }
    }
    a.post_hash = img.hash.clone();
    a.post_size = if img.exists { img.size } else { None };
    if let Some(t) = &img.link {
        reasons.push(format!(
            "it is now a symlink to {}; symlinks are recorded but not restored",
            t.display()
        ));
    } else if let Some(why) = &img.unstored {
        reasons.push(format!("the new contents were not stored because {why}"));
    }
    if !existed && opaque_moved {
        reasons.push(OPAQUE_NOTE.into());
    }
    a.reversible = reasons.is_empty();
    if !reasons.is_empty() {
        a.note = Some(reasons.join("; "));
    }
    a.tool = parent.tool.clone();
    a.tool_use_id = parent.tool_use_id.clone();
    a.parent_id = Some(parent.id);
    a.cwd = parent.cwd.clone();
    a.intent = parent.intent.clone();
    a.end_time_ms = Some(now_ms());
    Ok(Some(a))
}

/// the data directory must never be watched. Otherwise recording an action would itself look
/// like a change to record.
pub fn exclusions(store: &Store) -> Vec<PathBuf> {
    let home = store.home();
    let mut v = vec![home.to_path_buf()];
    if let Ok(c) = crate::platform::canonical(home) {
        v.push(c);
    }
    v
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn walk_skips_build_and_vcs_dirs() {
        let d = tempfile::tempdir().unwrap();
        for p in [
            "a.txt",
            "src/b.rs",
            ".git/HEAD",
            "target/x",
            "node_modules/y/z.js",
        ] {
            let full = d.path().join(p);
            fs::create_dir_all(full.parent().unwrap()).unwrap();
            fs::write(full, p).unwrap();
        }
        let w = walk(d.path(), &[], 100).unwrap();
        let names: Vec<_> = w
            .files
            .keys()
            .map(|p| {
                p.strip_prefix(d.path())
                    .unwrap()
                    .to_string_lossy()
                    .replace('\\', "/")
            })
            .collect();
        assert_eq!(names, vec!["a.txt", "src/b.rs"]);
        assert!(!w.truncated);
        assert_eq!(w.opaque.len(), 3);
    }

    #[cfg(unix)]
    #[test]
    fn walk_records_symlinks_without_following_them() {
        let d = tempfile::tempdir().unwrap();
        fs::write(d.path().join("real"), "x").unwrap();
        std::os::unix::fs::symlink("real", d.path().join("link")).unwrap();
        let w = walk(d.path(), &[], 100).unwrap();
        assert_eq!(w.files.len(), 1);
        assert_eq!(
            w.links.get(&d.path().join("link")),
            Some(&PathBuf::from("real"))
        );
    }

    #[test]
    fn walk_reports_truncation() {
        let d = tempfile::tempdir().unwrap();
        for i in 0..5 {
            fs::write(d.path().join(format!("f{i}")), "x").unwrap();
        }
        let w = walk(d.path(), &[], 3).unwrap();
        assert_eq!(w.files.len(), 3);
        assert!(w.truncated);
    }

    #[test]
    fn candidates_finds_adds_removes_edits_and_links() {
        let m = |size| Meta {
            size,
            mtime_ns: 1,
            mode: None,
            ino: 1,
            ctime_ns: 1,
        };
        let before: BTreeMap<_, _> = [("a".into(), m(1)), ("b".into(), m(1))].into();
        let links: BTreeMap<PathBuf, PathBuf> = [("l".into(), "x".into())].into();
        let after = Walk {
            files: [("b".into(), m(2)), ("c".into(), m(1))].into(),
            links: [("l".into(), "y".into())].into(),
            ..Default::default()
        };
        let c = candidates(&before, &links, &after);
        assert_eq!(
            c,
            vec![PathBuf::from("a"), "b".into(), "c".into(), "l".into()]
        );
    }

    #[test]
    fn mode_conversions_keep_only_the_read_only_flag() {
        assert_eq!(mode_from_readonly(true), 0o444);
        assert_eq!(mode_from_readonly(false), 0o644);
        assert!(readonly_from_mode(0o444));
        assert!(readonly_from_mode(0o400));
        assert!(readonly_from_mode(0o555));
        assert!(!readonly_from_mode(0o644));
        assert!(!readonly_from_mode(0o600));
        assert!(!readonly_from_mode(0o200));
        assert!(!readonly_from_mode(0o020));
        assert!(!readonly_from_mode(0o002));
        for ro in [true, false] {
            assert_eq!(readonly_from_mode(mode_from_readonly(ro)), ro);
        }
    }

    #[cfg(windows)]
    #[test]
    fn mode_of_reports_the_read_only_attribute() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        fs::write(&f, "x").unwrap();
        assert_eq!(mode_of(&fs::metadata(&f).unwrap()), Some(0o644));
        restore_mode(&f, Some(0o444)).unwrap();
        assert!(fs::metadata(&f).unwrap().permissions().readonly());
        assert_eq!(mode_of(&fs::metadata(&f).unwrap()), Some(0o444));
        restore_mode(&f, Some(0o644)).unwrap();
        assert!(!fs::metadata(&f).unwrap().permissions().readonly());
        restore_mode(&f, None).unwrap();
        assert!(!fs::metadata(&f).unwrap().permissions().readonly());
    }

    fn store_in(d: &tempfile::TempDir) -> Store {
        Store::open(&d.path().join("home")).unwrap()
    }

    /// clears every test hook when a test ends, even when it fails
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            seam::clear();
            seam::LIMIT.with(|l| l.set(None));
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_swapped_in_after_the_first_look_is_never_read() {
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let secret = d.path().join("secret");
        fs::write(&secret, "private key material\n").unwrap();
        let f = d.path().join("f");
        fs::write(&f, "ordinary\n").unwrap();
        let (f2, s2) = (f.clone(), secret.clone());
        seam::set(move |stage| {
            if stage == Stage::Looked {
                fs::remove_file(&f2).unwrap();
                std::os::unix::fs::symlink(&s2, &f2).unwrap();
            }
        });
        let img = capture(&store, &f).unwrap();
        assert_eq!(img.link.as_deref(), Some(secret.as_path()));
        assert_eq!(img.hash, None);
        assert!(
            !store
                .blobs
                .contains(&crate::blob::hash_bytes(b"private key material\n"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_fifo_swapped_in_is_refused_without_waiting() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        fs::write(&f, "ordinary\n").unwrap();
        let home = d.path().join("home");
        let (tx, rx) = std::sync::mpsc::channel();
        let f2 = f.clone();
        std::thread::spawn(move || {
            let _r = Reset;
            let store = Store::open(&home).unwrap();
            let f3 = f2.clone();
            seam::set(move |stage| {
                if stage == Stage::Looked {
                    fs::remove_file(&f3).unwrap();
                    let c = std::ffi::CString::new(f3.as_os_str().as_encoded_bytes()).unwrap();
                    // SAFETY: c is a valid NUL-terminated path for the call
                    assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
                }
            });
            let _ = tx.send(capture(&store, &f2).map_err(|e| e.to_string()));
        });
        let img = rx
            .recv_timeout(std::time::Duration::from_secs(10))
            .expect("capture waited on a FIFO")
            .unwrap();
        assert!(img.exists);
        assert_eq!(img.hash, None);
        assert_eq!(img.unstored.as_deref(), Some("it is not a regular file"));
    }

    #[test]
    fn a_file_over_the_limit_is_recorded_but_not_stored() {
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        seam::LIMIT.with(|l| l.set(Some(8)));
        let f = d.path().join("f");
        fs::write(&f, "123456789").unwrap();
        // a file already known to be too large is never read at all
        let read = std::rc::Rc::new(std::cell::Cell::new(false));
        let r2 = read.clone();
        seam::set(move |stage| {
            if stage == Stage::Opened {
                r2.set(true);
            }
        });
        let img = capture(&store, &f).unwrap();
        assert!(!read.get(), "the bytes were read");
        assert!(img.exists);
        assert_eq!(img.size, Some(9));
        assert_eq!(img.hash, None);
        assert!(img.unstored.unwrap().contains("larger than 8 bytes"));
        assert!(!store.blobs.contains(&crate::blob::hash_bytes(b"123456789")));
    }

    #[test]
    fn a_file_that_grows_past_the_limit_during_the_read_is_not_stored() {
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        seam::LIMIT.with(|l| l.set(Some(8)));
        let f = d.path().join("f");
        fs::write(&f, "1234").unwrap();
        let f2 = f.clone();
        seam::set(move |stage| {
            if stage == Stage::Opened {
                fs::write(&f2, "123456789abc").unwrap();
            }
        });
        let img = capture(&store, &f).unwrap();
        assert_eq!(img.hash, None);
        assert!(img.unstored.unwrap().contains("larger than 8 bytes"));
        assert_eq!(store.blobs.count().unwrap(), 0);
    }

    #[test]
    fn capture_stores_exactly_the_bytes_it_read() {
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let f = d.path().join("f");
        fs::write(&f, "short").unwrap();
        let f2 = f.clone();
        seam::set(move |stage| {
            if stage == Stage::Opened {
                // the file grows after its size was read, within the limit
                fs::write(&f2, "longer text").unwrap();
            }
        });
        let img = capture(&store, &f).unwrap();
        let h = img.hash.clone().unwrap();
        assert_eq!(store.blobs.get(&h).unwrap(), b"longer text");
        assert_eq!(img.size, Some(11), "the size is the number of bytes read");
    }

    #[test]
    fn no_cache_entry_is_written_when_the_bytes_read_differ_from_the_key() {
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let f = d.path().join("f");
        fs::write(&f, "settled").unwrap();
        // old enough that the cache would trust it
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(old)
            .unwrap();
        // the same file read without interference is cached, so the guard below is what
        // keeps the entry out
        let mut entries = Vec::new();
        capture_inner(&store, &f, Some(&mut entries)).unwrap();
        assert_eq!(entries.len(), 1);

        let f2 = f.clone();
        seam::set(move |stage| {
            if stage == Stage::Opened {
                let mut h = fs::OpenOptions::new().append(true).open(&f2).unwrap();
                std::io::Write::write_all(&mut h, b" and more").unwrap();
            }
        });
        let mut entries = Vec::new();
        let img = capture_inner(&store, &f, Some(&mut entries)).unwrap();
        assert_eq!(
            store.blobs.get(img.hash.as_deref().unwrap()).unwrap(),
            b"settled and more"
        );
        assert!(entries.is_empty(), "{entries:?}");
    }

    /// endless zeros that count what they hand out and stop at a hard cap, so a missing read
    /// bound fails the test instead of filling memory
    struct Zeros {
        served: u64,
        cap: u64,
    }

    impl std::io::Read for Zeros {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            let n = (buf.len() as u64).min(self.cap - self.served) as usize;
            buf[..n].fill(0);
            self.served += n as u64;
            Ok(n)
        }
    }

    #[test]
    fn read_limited_never_reads_past_its_bound() {
        let mut z = Zeros {
            served: 0,
            cap: 1 << 20,
        };
        assert!(read_limited(&mut z, 16).unwrap().is_none());
        assert!(z.served <= 17, "{} bytes were read", z.served);
        let mut z = Zeros { served: 0, cap: 8 };
        assert_eq!(read_limited(&mut z, 16).unwrap(), Some(vec![0; 8]));
    }

    #[test]
    fn the_cache_still_avoids_a_second_read() {
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let root = d.path().join("root");
        fs::create_dir(&root).unwrap();
        let f = root.join("f");
        fs::write(&f, "settled").unwrap();
        // old enough that the cache trusts it
        let old = std::time::SystemTime::now() - std::time::Duration::from_secs(3600);
        fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(old)
            .unwrap();
        let reads = std::rc::Rc::new(std::cell::Cell::new(0u32));
        let r2 = reads.clone();
        seam::set(move |stage| {
            if stage == Stage::Opened {
                r2.set(r2.get() + 1);
            }
        });
        let first = build_manifest(&store, &root, &[]).unwrap();
        let second = build_manifest(&store, &root, &[]).unwrap();
        assert_eq!(reads.get(), 1, "the second manifest came from the cache");
        assert!(first.files[&f].hash.is_some());
        assert_eq!(first.files[&f].hash, second.files[&f].hash);
    }

    #[test]
    fn a_path_that_keeps_changing_is_reported_as_changed() {
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let f = d.path().join("f");
        fs::write(&f, "x").unwrap();
        let f2 = f.clone();
        seam::set(move |stage| match stage {
            // gone for every open, back for every look
            Stage::Looked => fs::remove_file(&f2).unwrap(),
            Stage::OpenFailed => fs::write(&f2, "x").unwrap(),
            Stage::Opened => {}
        });
        let err = capture(&store, &f).unwrap_err();
        assert!(err.is::<Changed>(), "{err:#}");
    }

    #[test]
    fn a_path_that_changes_once_is_read_again() {
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let f = d.path().join("f");
        fs::write(&f, "first").unwrap();
        let (f2, looks) = (f.clone(), std::rc::Rc::new(std::cell::Cell::new(0u32)));
        let l2 = looks.clone();
        seam::set(move |stage| match stage {
            Stage::Looked => {
                l2.set(l2.get() + 1);
                if l2.get() == 1 {
                    fs::remove_file(&f2).unwrap();
                }
            }
            Stage::OpenFailed => fs::write(&f2, "back").unwrap(),
            Stage::Opened => {}
        });
        let img = capture(&store, &f).unwrap();
        assert_eq!(looks.get(), 2);
        assert_eq!(
            store.blobs.get(img.hash.as_deref().unwrap()).unwrap(),
            b"back"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_file_that_cannot_be_read_is_an_error_not_a_change() {
        use std::os::unix::fs::PermissionsExt;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let f = d.path().join("f");
        fs::write(&f, "x").unwrap();
        fs::set_permissions(&f, fs::Permissions::from_mode(0o000)).unwrap();
        if fs::File::open(&f).is_ok() {
            // running as root, where permissions do not apply
            return;
        }
        let err = capture(&store, &f).unwrap_err();
        assert!(!err.is::<Changed>(), "{err:#}");
        assert!(format!("{err:#}").contains("reading"), "{err:#}");
    }

    #[cfg(unix)]
    #[test]
    fn a_file_in_a_folder_that_cannot_be_entered_is_an_error_not_absent() {
        use std::os::unix::fs::PermissionsExt;
        /// puts the folder's mode back however the test ends, so it can be cleaned up
        struct Reopen(PathBuf);
        impl Drop for Reopen {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let locked = d.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let f = locked.join("f");
        fs::write(&f, "there all along").unwrap();
        let _reopen = Reopen(locked.clone());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
        if fs::symlink_metadata(&f).is_ok() {
            // running as root, where permissions do not apply
            return;
        }
        let err = capture(&store, &f).unwrap_err();
        let look = err.downcast_ref::<LookFailed>().expect("a failed look");
        assert_eq!(look.path, f);
        assert_eq!(look.err.kind(), std::io::ErrorKind::PermissionDenied);
        let text = format!("{err:#}");
        assert!(text.starts_with("looking at "), "{text}");
        assert!(text.contains(&*f.to_string_lossy()), "{text}");
        assert!(!text.contains("absent"), "{text}");

        // a missing name and a missing folder on the way are still simply absent
        let plain = d.path().join("plain");
        fs::write(&plain, "a file, not a folder").unwrap();
        for gone in [d.path().join("missing"), plain.join("below")] {
            assert_eq!(
                capture(&store, &gone).unwrap(),
                Image::default(),
                "{gone:?}"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_locked_between_the_look_and_the_open_is_an_error_not_absent() {
        use std::os::unix::fs::PermissionsExt;
        struct Reopen(PathBuf);
        impl Drop for Reopen {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let _r = Reset;
        let d = tempfile::tempdir().unwrap();
        let store = store_in(&d);
        let locked = d.path().join("locked");
        fs::create_dir(&locked).unwrap();
        let f = locked.join("f");
        fs::write(&f, "there all along").unwrap();
        let _reopen = Reopen(locked.clone());
        let l2 = locked.clone();
        seam::set(move |stage| {
            if stage == Stage::Looked {
                fs::set_permissions(&l2, fs::Permissions::from_mode(0o600)).unwrap();
            }
        });
        let probe = {
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o600)).unwrap();
            let p = fs::symlink_metadata(&f);
            fs::set_permissions(&locked, fs::Permissions::from_mode(0o755)).unwrap();
            p
        };
        if probe.is_ok() {
            // running as root, where permissions do not apply
            return;
        }
        // the first look sees the file, the open and the second look are refused
        let err = capture(&store, &f).unwrap_err();
        let look = err.downcast_ref::<LookFailed>().expect("a failed look");
        assert_eq!(look.err.kind(), std::io::ErrorKind::PermissionDenied);
    }

    /// the documented limits: 32 MiB per file, 10,000 files per walk and, for one shell hook
    /// snapshot, 256 MiB of new content or 10 seconds
    #[test]
    fn the_default_limits_are_pinned() {
        assert_eq!(DEFAULT_MAX_FILE_BYTES, 33_554_432);
        assert_eq!(DEFAULT_MAX_FILES, 10_000);
        assert_eq!(DEFAULT_SNAPSHOT_BUDGET, 268_435_456);
        assert_eq!(DEFAULT_SNAPSHOT_SECONDS, 10);
    }

    /// a folder the walk cannot list and a name the ledger cannot store as text are both
    /// opaque, so files that later seem to come out of them are never treated as new
    #[cfg(unix)]
    #[test]
    fn walk_marks_non_utf8_names_and_unreadable_dirs_opaque() {
        use std::os::unix::fs::PermissionsExt;
        struct Reopen(PathBuf);
        impl Drop for Reopen {
            fn drop(&mut self) {
                let _ = fs::set_permissions(&self.0, fs::Permissions::from_mode(0o755));
            }
        }
        let d = tempfile::tempdir().unwrap();
        let locked = d.path().join("locked");
        fs::create_dir(&locked).unwrap();
        fs::write(locked.join("inside.txt"), "x").unwrap();
        fs::write(d.path().join("plain.txt"), "x").unwrap();
        let _reopen = Reopen(locked.clone());
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o000)).unwrap();
        // macOS APFS refuses a name that is not UTF-8, so that half runs on Linux only
        #[cfg(target_os = "linux")]
        let odd = {
            use std::os::unix::ffi::OsStrExt;
            let p = d.path().join(std::ffi::OsStr::from_bytes(b"bad\xff.txt"));
            fs::write(&p, "x").unwrap();
            p
        };
        let w = walk(d.path(), &[], 100).unwrap();
        #[cfg(target_os = "linux")]
        assert!(w.opaque.contains(&odd), "{:?}", w.opaque);
        if fs::read_dir(&locked).is_ok() {
            // running as root, where permissions do not apply and the folder is walked
            return;
        }
        assert_eq!(
            w.files.keys().collect::<Vec<_>>(),
            vec![&d.path().join("plain.txt")]
        );
        assert!(w.opaque.contains(&locked), "{:?}", w.opaque);
        #[cfg(target_os = "linux")]
        assert_eq!(w.opaque.len(), 2, "{:?}", w.opaque);
        #[cfg(not(target_os = "linux"))]
        assert_eq!(w.opaque.len(), 1, "{:?}", w.opaque);
    }
}
