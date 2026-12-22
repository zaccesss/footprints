//! the places where macOS, Linux and Windows differ: the data directory, how a path is spelt,
//! file identity, whether a process is alive and how a pre-image copy is made.
//!
//! everything else in the crate goes through these functions, so a platform difference is
//! handled once rather than at every call site.

use anyhow::{Context, Result};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf, Prefix};

/// the data directory is `FOOTPRINTS_HOME` when set. Otherwise it is `~/.local/share/footprints`
/// on macOS and Linux, the same path on both so it is easy to find. On Windows it is
/// `%LOCALAPPDATA%\footprints`, which sits inside the user profile where only that account,
/// SYSTEM and administrators can read it.
pub fn default_home() -> Result<PathBuf> {
    if let Some(h) = std::env::var_os("FOOTPRINTS_HOME").filter(|v| !v.is_empty()) {
        return Ok(PathBuf::from(h));
    }
    #[cfg(windows)]
    {
        let base = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .context("LOCALAPPDATA is not set and FOOTPRINTS_HOME is empty")?;
        Ok(PathBuf::from(base).join("footprints"))
    }
    #[cfg(not(windows))]
    {
        // an empty HOME would put the data folder under the current folder
        let home = std::env::var_os("HOME")
            .filter(|v| !v.is_empty())
            .context("HOME is not set and FOOTPRINTS_HOME is empty")?;
        Ok(PathBuf::from(home).join(".local/share/footprints"))
    }
}

/// the user's home directory, used only to shorten paths for display.
pub fn home_dir() -> Option<PathBuf> {
    let var = if cfg!(windows) { "USERPROFILE" } else { "HOME" };
    std::env::var_os(var)
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// `canonicalize` without the `\\?\` prefix Windows adds. The ledger stores paths the way
/// agents and people write them (`C:\Users\me\f.txt`), so a canonical path with the verbatim
/// prefix would never match the same file named in a hook payload.
pub fn canonical(path: &Path) -> io::Result<PathBuf> {
    let c = fs::canonicalize(path)?;
    Ok(strip_verbatim(&c))
}

/// turns `\\?\C:\x` into `C:\x` and `\\?\UNC\server\share\x` into `\\server\share\x`. Other
/// verbatim forms (device paths, volume GUIDs) are kept, since they have no plain spelling.
pub fn strip_verbatim(path: &Path) -> PathBuf {
    let mut comps = path.components();
    let Some(Component::Prefix(p)) = comps.next() else {
        return path.to_path_buf();
    };
    let rest: PathBuf = comps.collect();
    match p.kind() {
        Prefix::VerbatimDisk(d) => {
            let mut out = PathBuf::from(format!("{}:\\", (d as char).to_ascii_uppercase()));
            for c in rest
                .components()
                .filter(|c| !matches!(c, Component::RootDir))
            {
                out.push(c);
            }
            out
        }
        Prefix::VerbatimUNC(server, share) => {
            let mut out = PathBuf::from(format!(
                "\\\\{}\\{}\\",
                server.to_string_lossy(),
                share.to_string_lossy()
            ));
            for c in rest
                .components()
                .filter(|c| !matches!(c, Component::RootDir))
            {
                out.push(c);
            }
            out
        }
        _ => path.to_path_buf(),
    }
}

/// removes `.` and resolves `..` without touching the disk, so `sub/../../x` is stored as the
/// path it really names and two spellings of one file match. On Windows forward slashes become
/// backslashes, a drive letter is upper-cased and a verbatim prefix is dropped, so
/// `c:/work/a.txt`, `C:\work\.\a.txt` and `\\?\C:\work\a.txt` are the same entry.
pub fn normalise(path: &Path) -> PathBuf {
    let path = strip_verbatim(path);
    let mut out = PathBuf::new();
    let mut rooted = false;
    for c in path.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => {
                // `..` at the root names the root itself, as the kernel resolves it
                if !out.pop() && !rooted {
                    out.push("..");
                } else if out.as_os_str().is_empty() && rooted {
                    out.push(Component::RootDir.as_os_str());
                }
            }
            Component::RootDir => {
                rooted = true;
                out.push(c.as_os_str());
            }
            Component::Prefix(p) => match p.kind() {
                Prefix::Disk(d) => out.push(format!("{}:", (d as char).to_ascii_uppercase())),
                _ => out.push(c.as_os_str()),
            },
            Component::Normal(n) => out.push(trim_windows_name(n)),
        }
    }
    out
}

/// Windows drops trailing dots and spaces from a file name, so `a.txt.` and `a.txt ` open the
/// same file as `a.txt`. A name made only of them is kept, since it cannot be shortened.
#[cfg(windows)]
fn trim_windows_name(n: &std::ffi::OsStr) -> std::ffi::OsString {
    match n.to_str() {
        Some(s) => {
            let t = s.trim_end_matches(['.', ' ']);
            if t.is_empty() {
                n.to_os_string()
            } else {
                t.into()
            }
        }
        None => n.to_os_string(),
    }
}

#[cfg(not(windows))]
fn trim_windows_name(n: &std::ffi::OsStr) -> std::ffi::OsString {
    n.to_os_string()
}

/// the form two paths are compared in. Windows file systems ignore case, so the key is
/// lower-cased there; the path itself is always stored as written.
pub fn path_key(p: &Path) -> String {
    let s = normalise(p).to_string_lossy().into_owned();
    if cfg!(windows) { s.to_lowercase() } else { s }
}

/// true when two paths name the same file by their comparison keys.
pub fn same_key(a: &Path, b: &Path) -> bool {
    path_key(a) == path_key(b)
}

/// `Path::starts_with` by comparison keys, so `C:\Work\a` is under `c:\work` on Windows.
pub fn key_starts_with(p: &Path, root: &Path) -> bool {
    if cfg!(windows) {
        let lower = |x: &Path| PathBuf::from(normalise(x).to_string_lossy().to_lowercase());
        lower(p).starts_with(lower(root))
    } else {
        p.starts_with(root)
    }
}

/// a path with its parent directory resolved through any symlinks, as the file system names
/// it. Two spellings of one file from different agents then become one ledger entry. When the
/// parent does not exist yet (a file written into a new folder) the nearest folder that does
/// exist is resolved and the rest appended, so a symlink higher up (macOS `/tmp` and `/var`)
/// never stays in the stored path, where undo would take it as a sign the tree was swapped.
/// When nothing resolves the normalised path is returned.
pub fn resolve_parent(p: &Path) -> PathBuf {
    let p = normalise(p);
    let (Some(dir), Some(name)) = (p.parent(), p.file_name()) else {
        return p;
    };
    let mut rest = vec![name.to_os_string()];
    let mut cur = dir;
    loop {
        if cur.as_os_str().is_empty() {
            return p;
        }
        if let Ok(c) = canonical(cur) {
            let mut out = c;
            for r in rest.iter().rev() {
                out.push(r);
            }
            return out;
        }
        match (cur.parent(), cur.file_name()) {
            (Some(up), Some(n)) => {
                rest.push(n.to_os_string());
                cur = up;
            }
            _ => return p,
        }
    }
}

/// a pair that changes whenever the file's contents could have changed, beyond its size and
/// mtime: the inode and change time on Unix, the file index and change time on Windows. A
/// rewrite can keep the size and put the old mtime back (`touch -r`, `cp -p`), but the change
/// time moves forward. `(0, 0)` means neither could be read. Callers then never trust a
/// cached hash for the file.
#[cfg(unix)]
pub fn file_identity(_path: &Path, md: &fs::Metadata) -> (u64, i64) {
    use std::os::unix::fs::MetadataExt;
    (
        md.ino(),
        md.ctime().saturating_mul(1_000_000_000) + md.ctime_nsec(),
    )
}

#[cfg(windows)]
pub fn file_identity(path: &Path, _md: &fs::Metadata) -> (u64, i64) {
    win::file_identity(path).unwrap_or((0, 0))
}

#[cfg(not(any(unix, windows)))]
pub fn file_identity(_path: &Path, _md: &fs::Metadata) -> (u64, i64) {
    (0, 0)
}

/// true while a process with this id exists. Used to tell a running wrapper from one that was
/// killed and left its staging area behind.
#[cfg(unix)]
pub fn process_alive(pid: u32) -> bool {
    let Ok(pid) = libc::pid_t::try_from(pid) else {
        return false;
    };
    // SAFETY: signal 0 only checks that the process exists and sends nothing
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

#[cfg(windows)]
pub fn process_alive(pid: u32) -> bool {
    win::process_alive(pid)
}

#[cfg(not(any(unix, windows)))]
pub fn process_alive(_pid: u32) -> bool {
    true
}

/// from `sys/clonefile.h`; the libc crate does not export it.
#[cfg(target_os = "macos")]
const CLONE_NOFOLLOW: u32 = 0x0001;

/// copies a file for a pre-image as cheaply as the file system allows. APFS `clonefile` on
/// macOS and a `FICLONE` reflink on Linux (Btrfs, XFS, bcachefs) share blocks with the original,
/// so the copy costs almost nothing until the file changes. Everything else, Windows included,
/// gets a plain copy.
#[cfg(target_os = "macos")]
pub fn clone_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;
    let s = CString::new(src.as_os_str().as_bytes())?;
    let d = CString::new(dst.as_os_str().as_bytes())?;
    // SAFETY: both pointers are valid NUL-terminated strings that outlive the call
    let rc = unsafe { libc::clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) };
    if rc == 0 {
        return Ok(());
    }
    // clonefile fails across volumes and on non-APFS disks, where a real copy still works
    fs::copy(src, dst).map(|_| ())
}

#[cfg(target_os = "linux")]
pub fn clone_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    let from = fs::File::open(src)?;
    let to = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst)?;
    // SAFETY: both descriptors are valid for the duration of the call
    let rc = unsafe { libc::ioctl(to.as_raw_fd(), libc::FICLONE, from.as_raw_fd()) };
    if rc == 0 {
        if let Ok(md) = from.metadata() {
            let _ = to.set_permissions(md.permissions());
        }
        return Ok(());
    }
    // ext4, tmpfs and copies across file systems cannot share blocks
    drop(to);
    fs::remove_file(dst)?;
    fs::copy(src, dst).map(|_| ())
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
pub fn clone_or_copy(src: &Path, dst: &Path) -> io::Result<()> {
    // ReFS block cloning needs cluster-aligned extents and a pre-sized sparse target, which is
    // more machinery than a pre-image is worth for now, so Windows always copies
    fs::copy(src, dst)?;
    // a copy keeps the read-only attribute. The staged copy is only ever read and then
    // deleted with its folder, so it is made writable at once and the clean-up never meets it
    #[cfg(windows)]
    if let Ok(md) = fs::symlink_metadata(dst)
        && md.permissions().readonly()
    {
        let _ = set_writable(dst, md.permissions());
    }
    Ok(())
}

/// clears the read-only attribute, keeping the rest of the permissions as they were.
#[cfg(windows)]
// clearing the flag is the point here: the file is about to be replaced or deleted by
// footprints itself. The attribute is put back on any failure
#[allow(clippy::permissions_set_readonly_false)]
fn set_writable(path: &Path, mut perms: fs::Permissions) -> io::Result<()> {
    perms.set_readonly(false);
    fs::set_permissions(path, perms)
}

/// the permissions of `path` when it is a regular file with the read-only attribute set.
#[cfg(windows)]
fn readonly_file(path: &Path) -> Option<fs::Permissions> {
    let md = fs::symlink_metadata(path).ok()?;
    (md.is_file() && md.permissions().readonly()).then(|| md.permissions())
}

/// replaces `to` with `from` in one step. std's rename is `rename(2)` on Unix and
/// `MoveFileExW` with `MOVEFILE_REPLACE_EXISTING` (or the POSIX-semantics rename where the
/// file system supports it) on Windows, so the target is never half-written. Windows refuses
/// when another process holds the target open without delete sharing. That error is
/// returned as is.
///
/// Windows also refuses to replace a file with the read-only attribute. That one case clears
/// the flag on the old file and tries once more; if the second try fails too the flag is put
/// back, so a failed undo never leaves a protected file writable.
pub fn replace(from: &Path, to: &Path) -> io::Result<()> {
    match fs::rename(from, to) {
        #[cfg(windows)]
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let Some(perms) = readonly_file(to) else {
                return Err(e);
            };
            set_writable(to, perms.clone())?;
            fs::rename(from, to).inspect_err(|_| {
                let _ = fs::set_permissions(to, perms);
            })
        }
        r => r,
    }
}

/// deletes a file. std removes a read-only file on Windows by itself since Rust 1.86, so the
/// retry below is a safety net for file systems where that route is refused: it clears the
/// attribute, tries once more and puts the attribute back if the file is still there.
pub fn remove_file(path: &Path) -> io::Result<()> {
    match fs::remove_file(path) {
        #[cfg(windows)]
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let Some(perms) = readonly_file(path) else {
                return Err(e);
            };
            set_writable(path, perms.clone())?;
            fs::remove_file(path).inspect_err(|_| {
                let _ = fs::set_permissions(path, perms);
            })
        }
        r => r,
    }
}

/// opens a file for reading without following a symlink at its last component and without
/// waiting on a FIFO or device. On Unix that is `O_NOFOLLOW | O_NONBLOCK`; once fstat shows a
/// regular file the non-blocking flag is cleared again so reads behave normally. `O_NOCTTY`
/// keeps a terminal swapped in from becoming the controlling terminal of a process that has
/// none, such as the daemon. A caller checks the handle's own metadata before reading, since
/// the path may have changed since it was last looked at.
#[cfg(unix)]
pub fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    use std::os::unix::fs::OpenOptionsExt;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY)
        .open(path)?;
    clear_nonblock_if_regular(&f)?;
    Ok(f)
}

#[cfg(unix)]
fn clear_nonblock_if_regular(f: &fs::File) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    if !f.metadata()?.is_file() {
        return Ok(());
    }
    let fd = f.as_raw_fd();
    // SAFETY: fd is a valid open descriptor borrowed from `f` for the duration of both calls
    unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        if flags < 0 || libc::fcntl(fd, libc::F_SETFL, flags & !libc::O_NONBLOCK) < 0 {
            return Err(io::Error::last_os_error());
        }
    }
    Ok(())
}

/// Windows has no `O_NOFOLLOW`: the file is opened with `FILE_FLAG_OPEN_REPARSE_POINT` and
/// the handle's reparse tag decides. A symlink or junction (a name-surrogate tag) is refused,
/// so the caller reports it as a symlink. Any other reparse point (a OneDrive online-only
/// placeholder, a deduplicated file) is reopened the normal way and read as before.
#[cfg(windows)]
pub fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_FLAG_OPEN_REPARSE_POINT;
    let f = fs::OpenOptions::new()
        .read(true)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(path)?;
    match win::reparse_tag(&f)? {
        None => Ok(f),
        Some(tag) if win::is_name_surrogate(tag) => Err(io::Error::other(
            "the path is a symlink or junction and is not followed",
        )),
        Some(_) => {
            drop(f);
            fs::File::open(path)
        }
    }
}

#[cfg(not(any(unix, windows)))]
pub fn open_nofollow(path: &Path) -> io::Result<fs::File> {
    fs::File::open(path)
}

/// the name of a running process, for notes from the whole-machine daemon.
#[cfg(target_os = "linux")]
pub fn process_name(pid: u32) -> Option<String> {
    fs::read_to_string(format!("/proc/{pid}/comm"))
        .ok()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
}

/// work inside one folder through a directory handle, so a path that is swapped for a symlink
/// half way through an undo can never redirect a write or a delete somewhere else.
///
/// the recorded target of an undo is a canonical path, so a symlink met anywhere in it at undo
/// time means the tree changed since. [`at::Parent::open`] walks the recorded parent one
/// component at a time from the root with `openat(O_DIRECTORY | O_NOFOLLOW)` and every later
/// read, write, rename and delete is relative to the handle it ends on.
#[cfg(unix)]
pub mod at {
    use std::ffi::{CStr, CString, OsStr};
    use std::fs::File;
    use std::io;
    use std::os::fd::{AsFd, AsRawFd, BorrowedFd, FromRawFd, OwnedFd};
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Component, Path, PathBuf};

    /// the permission bits for a folder undo has to recreate, when Footprints saved the umask
    /// it was started with: the ones the shell that started it would give the folder. The CLI
    /// runs with a 077 umask for its own private files, so the umask it inherited is used
    /// instead. None for a library caller that never tightened its umask, such as the menu bar
    /// app. There the process umask is the real one and already shaped the folder when it was
    /// made, so its mode is left as it is.
    pub fn recreated_dir_mode() -> Option<u32> {
        crate::store::inherited_umask().map(dir_mode_under)
    }

    /// the permission bits of a folder made under `umask`. The owner always keeps write and
    /// search, as `mkdir -p` gives the folders it makes on the way. Otherwise a umask that
    /// takes those bits would lock the walk out of the folder it has just made.
    fn dir_mode_under(umask: u32) -> u32 {
        (0o777 & !umask) | 0o300
    }

    /// the mode to set on a folder just made with mode `now` so that it gets the permission
    /// bits `want`. The set-group-ID and sticky bits it already has are kept. On Linux a
    /// folder made inside a set-group-ID folder inherits that bit. Setting the permission
    /// bits alone would clear it, which a shell `mkdir` never does.
    fn keeping_inherited_bits(now: u32, want: u32) -> u32 {
        (now & 0o3000) | (want & 0o777)
    }

    /// why the recorded parent could not be opened: `at` is the first path that failed.
    #[derive(Debug)]
    pub struct WalkError {
        pub at: PathBuf,
        pub err: io::Error,
        /// true when the folder the walk had reached was no longer at its path once the step
        /// failed (or a folder the walk made was swapped), so the tree changed underneath it
        pub changed: bool,
        /// true when `at` was missing and could not be made, so the cause lies in the folder
        /// above it (no write permission, a read-only or full disk), not in `at` itself
        pub making: bool,
    }

    /// one failed step of the walk, telling a missing folder that could not be made from a
    /// folder that could not be opened.
    struct Step {
        err: io::Error,
        making: bool,
    }

    impl From<io::Error> for Step {
        fn from(err: io::Error) -> Step {
            Step { err, making: false }
        }
    }

    /// what is at a name inside the folder, read without following a symlink.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum EntryKind {
        File,
        Dir,
        Link,
        Other,
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct Entry {
        pub kind: EntryKind,
        pub dev: u64,
        pub ino: u64,
    }

    /// a folder the walk made, kept so a refusal can remove it again. `id` is the device and
    /// inode seen right after `mkdirat`, so only that folder is ever removed, never another
    /// one that took its name since.
    #[derive(Debug)]
    struct Created {
        holder: OwnedFd,
        name: CString,
        id: Option<(u64, u64)>,
    }

    /// an open handle on the folder that holds an undo target.
    #[derive(Debug)]
    pub struct Parent {
        fd: OwnedFd,
        path: PathBuf,
        /// how each folder on the walk was opened, reused when the walk is repeated
        flags: libc::c_int,
        created: Vec<Created>,
    }

    /// marks a folder the walk made that was replaced before the walk could open it.
    #[derive(Debug)]
    struct Replaced;

    impl std::fmt::Display for Replaced {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("a folder the undo made was replaced before it could be opened")
        }
    }

    impl std::error::Error for Replaced {}

    #[cfg(test)]
    use seam::{Stage, hit};

    #[cfg(not(test))]
    #[derive(Clone, Copy)]
    enum Stage {
        Made,
        Entered,
    }

    #[cfg(not(test))]
    #[inline(always)]
    fn hit(_stage: Stage, _path: &Path) {}

    pub fn cstr(name: &OsStr) -> io::Result<CString> {
        CString::new(name.as_bytes())
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "a name holds a NUL byte"))
    }

    fn check(rc: libc::c_int) -> io::Result<libc::c_int> {
        if rc < 0 {
            Err(io::Error::last_os_error())
        } else {
            Ok(rc)
        }
    }

    fn owned(fd: libc::c_int) -> io::Result<OwnedFd> {
        let fd = check(fd)?;
        // SAFETY: fd was just returned by the kernel and nothing else owns it
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// a walk only needs to search each folder, not list it, so a folder the user can enter
    /// but not read (0o311, a drop folder) still works. macOS has O_SEARCH and Linux has
    /// O_PATH; anything else falls back to read access.
    #[cfg(target_vendor = "apple")]
    const SEARCH: libc::c_int = libc::O_SEARCH;
    #[cfg(any(target_os = "linux", target_os = "android"))]
    const SEARCH: libc::c_int = libc::O_PATH;
    #[cfg(not(any(target_vendor = "apple", target_os = "linux", target_os = "android")))]
    const SEARCH: libc::c_int = libc::O_RDONLY;

    fn dir_flags(flags: libc::c_int) -> libc::c_int {
        flags | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC
    }

    /// opens the root and says which flags the rest of the walk uses. A kernel too old for
    /// O_SEARCH rejects it with EINVAL, so the walk falls back to read access there.
    fn open_root() -> io::Result<(OwnedFd, libc::c_int)> {
        let root = c"/";
        let open = |flags: libc::c_int| {
            // SAFETY: root is a NUL-terminated string alive for the call
            owned(unsafe { libc::open(root.as_ptr(), dir_flags(flags)) })
        };
        match open(SEARCH) {
            Ok(fd) => Ok((fd, SEARCH)),
            Err(e) if SEARCH != libc::O_RDONLY && e.raw_os_error() == Some(libc::EINVAL) => {
                Ok((open(libc::O_RDONLY)?, libc::O_RDONLY))
            }
            Err(e) => Err(e),
        }
    }

    fn open_dir_at(dir: BorrowedFd<'_>, name: &CStr, flags: libc::c_int) -> io::Result<OwnedFd> {
        // SAFETY: dir is a valid descriptor and name a NUL-terminated string, both alive for
        // the call
        let fd = owned(unsafe { libc::openat(dir.as_raw_fd(), name.as_ptr(), dir_flags(flags)) })?;
        // O_DIRECTORY with O_NOFOLLOW already refuses a link; this makes sure no flag
        // combination ever hands back a handle on anything but a folder
        if entry_of(&searchable(fd.as_fd())?).kind != EntryKind::Dir {
            return Err(io::Error::from_raw_os_error(libc::ENOTDIR));
        }
        Ok(fd)
    }

    /// a folder's own details, looked up through "." inside it. Unlike fstat, that lookup
    /// needs permission to search the folder. An O_PATH handle on Linux (or a read-only one)
    /// opens even a folder that cannot be entered, so this is where EACCES shows up for it,
    /// just as it does at the open itself with O_SEARCH on macOS.
    fn searchable(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
        // SAFETY: a zeroed stat is valid plain data and fstatat writes at most its size
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor, the string and the out pointer are valid for the call
        check(unsafe {
            libc::fstatat(
                fd.as_raw_fd(),
                c".".as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        })?;
        Ok(st)
    }

    /// mode_t is 16 bits on macOS and 32 on Linux; every mode used here fits in 16.
    #[allow(clippy::unnecessary_cast)]
    fn mode_t(mode: u32) -> libc::mode_t {
        (mode & 0o7777) as libc::mode_t
    }

    /// sets a file's mode through its handle, never through a path.
    pub fn fchmod(f: &impl AsFd, mode: u32) -> io::Result<()> {
        // SAFETY: the descriptor is valid for the duration of the call
        check(unsafe { libc::fchmod(f.as_fd().as_raw_fd(), mode_t(mode)) }).map(|_| ())
    }

    /// sets a folder's mode through its handle. An O_PATH handle cannot change a mode, so on
    /// Linux the folder is reopened through "." first, which names the very same folder.
    fn chmod_dir(fd: BorrowedFd<'_>, mode: u32) -> io::Result<()> {
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            // SAFETY: fd is a valid descriptor and "." a NUL-terminated string
            let rw = owned(unsafe {
                libc::openat(
                    fd.as_raw_fd(),
                    c".".as_ptr(),
                    libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC,
                )
            })?;
            fchmod(&rw, mode)
        }
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        {
            fchmod(&fd, mode)
        }
    }

    fn stat_fd(fd: BorrowedFd<'_>) -> io::Result<libc::stat> {
        // SAFETY: a zeroed stat is valid plain data and fstat writes at most its size
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor and the out pointer are valid for the call
        check(unsafe { libc::fstat(fd.as_raw_fd(), &mut st) })?;
        Ok(st)
    }

    fn stat_at(dir: BorrowedFd<'_>, name: &CStr) -> io::Result<Option<libc::stat>> {
        // SAFETY: a zeroed stat is valid plain data and fstatat writes at most its size
        let mut st: libc::stat = unsafe { std::mem::zeroed() };
        // SAFETY: the descriptor, the string and the out pointer are valid for the call
        let rc = unsafe {
            libc::fstatat(
                dir.as_raw_fd(),
                name.as_ptr(),
                &mut st,
                libc::AT_SYMLINK_NOFOLLOW,
            )
        };
        match check(rc) {
            Ok(_) => Ok(Some(st)),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(None),
            Err(e) => Err(e),
        }
    }

    // st_dev is signed on macOS and unsigned on Linux; both only ever compare for equality
    #[allow(clippy::unnecessary_cast)]
    fn entry_of(st: &libc::stat) -> Entry {
        let kind = match st.st_mode & libc::S_IFMT {
            libc::S_IFREG => EntryKind::File,
            libc::S_IFDIR => EntryKind::Dir,
            libc::S_IFLNK => EntryKind::Link,
            _ => EntryKind::Other,
        };
        Entry {
            kind,
            dev: st.st_dev as u64,
            ino: st.st_ino as u64,
        }
    }

    fn identity(fd: BorrowedFd<'_>) -> io::Result<(u64, u64)> {
        let e = entry_of(&stat_fd(fd)?);
        Ok((e.dev, e.ino))
    }

    /// the identity of a folder at `name` now, if a folder is there.
    fn folder_at(dir: BorrowedFd<'_>, name: &CStr) -> Option<(u64, u64)> {
        let e = entry_of(&stat_at(dir, name).ok()??);
        (e.kind == EntryKind::Dir).then_some((e.dev, e.ino))
    }

    fn remove_created(created: &mut Vec<Created>) {
        while let Some(c) = created.pop() {
            // only the folder this walk made is removed and only while it is empty. A folder
            // that took its name since is left alone. So is anything put inside it
            let ours = c.id.is_some() && folder_at(c.holder.as_fd(), &c.name) == c.id;
            if ours {
                // SAFETY: holder is a valid descriptor and name a NUL-terminated string
                unsafe {
                    libc::unlinkat(c.holder.as_raw_fd(), c.name.as_ptr(), libc::AT_REMOVEDIR);
                }
            }
        }
    }

    /// walks `dir` without creating anything, as [`Parent::open`] does.
    fn walk_plain(dir: &Path, flags: libc::c_int) -> io::Result<OwnedFd> {
        let mut comps = dir.components();
        if comps.next() != Some(Component::RootDir) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "the path is not absolute",
            ));
        }
        let (mut fd, _) = open_root()?;
        for c in comps {
            let Component::Normal(name) = c else {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "the path is not in canonical form",
                ));
            };
            fd = open_dir_at(fd.as_fd(), &cstr(name)?, flags)?;
        }
        Ok(fd)
    }

    /// true when walking to `dir` again still ends on the folder `fd` names.
    fn folder_still_at(fd: BorrowedFd<'_>, dir: &Path, flags: libc::c_int) -> bool {
        match (walk_plain(dir, flags), identity(fd)) {
            (Ok(again), Ok(want)) => identity(again.as_fd()).is_ok_and(|got| got == want),
            _ => false,
        }
    }

    /// makes the missing folder `name` inside `fd` and opens it. The holder handle is cloned
    /// before `mkdirat`, so a folder that exists is always listed for clean-up. Its identity
    /// is read straight after `mkdirat` and the opened handle must match it, so a folder
    /// swapped in before the open is never given a mode or used.
    fn make_dir(
        fd: BorrowedFd<'_>,
        name: &CString,
        flags: libc::c_int,
        created: &mut Vec<Created>,
        here: &Path,
    ) -> Result<OwnedFd, Step> {
        let holder = fd.try_clone_to_owned()?;
        // SAFETY: fd is a valid descriptor and name a NUL-terminated string
        let made = check(unsafe { libc::mkdirat(fd.as_raw_fd(), name.as_ptr(), mode_t(0o777)) });
        match made {
            Ok(_) => {}
            // another process made it first, which is fine as long as it opens as a folder
            Err(e) if e.raw_os_error() == Some(libc::EEXIST) => {
                return Ok(open_dir_at(fd, name, flags)?);
            }
            Err(err) => return Err(Step { err, making: true }),
        }
        let id = folder_at(fd, name);
        created.push(Created {
            holder,
            name: name.clone(),
            id,
        });
        hit(Stage::Made, here);
        let next = open_dir_at(fd, name, flags)?;
        if id.is_none() || identity(next.as_fd()).ok() != id {
            return Err(io::Error::other(Replaced).into());
        }
        if let Some(want) = recreated_dir_mode() {
            // st_mode is 16 bits on macOS and 32 on Linux
            #[allow(clippy::unnecessary_cast)]
            let now = stat_fd(next.as_fd())?.st_mode as u32;
            chmod_dir(next.as_fd(), keeping_inherited_bits(now, want))?;
        }
        hit(Stage::Entered, here);
        Ok(next)
    }

    impl Parent {
        /// opens `dir`, which must be absolute and free of `.` and `..`. With `create` a
        /// missing folder is made with `mkdirat` and opened the same way. A symlink or a
        /// non-folder at any component fails with ELOOP or ENOTDIR at that component. When a
        /// step fails the walk checks whether the folder it had reached is still in place, so
        /// a failure caused by the tree changing is told apart from any other error.
        pub fn open(dir: &Path, create: bool) -> Result<Parent, WalkError> {
            let fail = |at: &Path, err: io::Error, changed: bool| WalkError {
                at: at.to_path_buf(),
                err,
                changed,
                making: false,
            };
            let mut comps = dir.components();
            if comps.next() != Some(Component::RootDir) {
                return Err(fail(
                    dir,
                    io::Error::new(io::ErrorKind::InvalidInput, "the path is not absolute"),
                    false,
                ));
            }
            let (mut fd, flags) = open_root().map_err(|e| fail(Path::new("/"), e, false))?;
            let mut here = PathBuf::from("/");
            let mut created: Vec<Created> = Vec::new();
            for c in comps {
                let Component::Normal(name) = c else {
                    remove_created(&mut created);
                    return Err(fail(
                        dir,
                        io::Error::new(
                            io::ErrorKind::InvalidInput,
                            "the path is not in canonical form",
                        ),
                        false,
                    ));
                };
                let above = here.clone();
                here.push(name);
                let step = cstr(name).map_err(Step::from).and_then(|n| {
                    match open_dir_at(fd.as_fd(), &n, flags) {
                        Err(e) if create && e.raw_os_error() == Some(libc::ENOENT) => {
                            make_dir(fd.as_fd(), &n, flags, &mut created, &here)
                        }
                        other => other.map_err(Step::from),
                    }
                });
                match step {
                    Ok(next) => fd = next,
                    Err(Step { err, making }) => {
                        let replaced = err.get_ref().is_some_and(|x| x.is::<Replaced>());
                        let changed = replaced || !folder_still_at(fd.as_fd(), &above, flags);
                        remove_created(&mut created);
                        return Err(WalkError {
                            making,
                            ..fail(&here, err, changed)
                        });
                    }
                }
            }
            Ok(Parent {
                fd,
                path: dir.to_path_buf(),
                flags,
                created,
            })
        }

        pub fn path(&self) -> &Path {
            &self.path
        }

        /// true when walking the recorded path again, without creating anything, ends on
        /// this same folder. A folder moved away or swapped since the walk gives false.
        pub fn still_at(&self) -> io::Result<bool> {
            Ok(folder_still_at(self.fd.as_fd(), &self.path, self.flags))
        }

        /// keeps the folders this walk created; without it they are removed when the handle
        /// is dropped, as long as they are still empty and still the folders it made.
        pub fn keep(&mut self) {
            self.created.clear();
        }

        /// what is at `name` now, without following a symlink. None when nothing is there.
        pub fn stat(&self, name: &OsStr) -> io::Result<Option<Entry>> {
            Ok(stat_at(self.fd.as_fd(), &cstr(name)?)?.map(|st| entry_of(&st)))
        }

        pub fn read_link(&self, name: &OsStr) -> io::Result<PathBuf> {
            use std::os::unix::ffi::OsStringExt;
            let n = cstr(name)?;
            let mut buf = vec![0u8; 256];
            loop {
                // SAFETY: the buffer is valid for writes of its full length
                let len = unsafe {
                    libc::readlinkat(
                        self.fd.as_raw_fd(),
                        n.as_ptr(),
                        buf.as_mut_ptr().cast(),
                        buf.len(),
                    )
                };
                if len < 0 {
                    return Err(io::Error::last_os_error());
                }
                let len = len as usize;
                if len < buf.len() {
                    buf.truncate(len);
                    return Ok(PathBuf::from(std::ffi::OsString::from_vec(buf)));
                }
                buf.resize(buf.len() * 2, 0);
            }
        }

        /// opens `name` for reading without following a symlink, without waiting on a FIFO
        /// and without ever making a terminal the controlling terminal.
        pub fn open_read(&self, name: &OsStr) -> io::Result<File> {
            let n = cstr(name)?;
            // SAFETY: the descriptor and the string are valid for the call
            let fd = owned(unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    n.as_ptr(),
                    libc::O_RDONLY
                        | libc::O_NOFOLLOW
                        | libc::O_NONBLOCK
                        | libc::O_NOCTTY
                        | libc::O_CLOEXEC,
                )
            })?;
            let f = File::from(fd);
            super::clear_nonblock_if_regular(&f)?;
            Ok(f)
        }

        /// creates a new file that did not exist, never following or reusing anything there.
        pub fn create_new(&self, name: &OsStr, mode: u32) -> io::Result<File> {
            let n = cstr(name)?;
            // SAFETY: the descriptor and the string are valid for the call; the mode is passed
            // as the variadic argument O_CREAT expects
            let fd = owned(unsafe {
                libc::openat(
                    self.fd.as_raw_fd(),
                    n.as_ptr(),
                    libc::O_WRONLY
                        | libc::O_CREAT
                        | libc::O_EXCL
                        | libc::O_NOFOLLOW
                        | libc::O_NOCTTY
                        | libc::O_CLOEXEC,
                    libc::c_uint::from(mode_t(mode)),
                )
            })?;
            Ok(File::from(fd))
        }

        pub fn rename(&self, from: &OsStr, to: &OsStr) -> io::Result<()> {
            let (f, t) = (cstr(from)?, cstr(to)?);
            let fd = self.fd.as_raw_fd();
            // SAFETY: the descriptor and both strings are valid for the call
            check(unsafe { libc::renameat(fd, f.as_ptr(), fd, t.as_ptr()) }).map(|_| ())
        }

        pub fn unlink(&self, name: &OsStr) -> io::Result<()> {
            let n = cstr(name)?;
            // SAFETY: the descriptor and the string are valid for the call
            check(unsafe { libc::unlinkat(self.fd.as_raw_fd(), n.as_ptr(), 0) }).map(|_| ())
        }
    }

    impl Drop for Parent {
        fn drop(&mut self) {
            remove_created(&mut self.created);
        }
    }

    /// points inside the walk where a test can change the disk.
    #[cfg(test)]
    pub(crate) mod seam {
        use std::cell::RefCell;
        use std::path::Path;

        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Stage {
            /// a missing folder was made and its identity read, before it is opened
            Made,
            /// a folder the walk made was opened and given its mode, before the next step
            Entered,
        }

        type Hook = Box<dyn FnMut(Stage, &Path)>;

        thread_local! {
            static HOOK: RefCell<Option<Hook>> = RefCell::new(None);
        }

        pub fn set(f: impl FnMut(Stage, &Path) + 'static) {
            HOOK.with(|h| *h.borrow_mut() = Some(Box::new(f)));
        }

        pub fn clear() {
            HOOK.with(|h| *h.borrow_mut() = None);
        }

        pub(super) fn hit(stage: Stage, path: &Path) {
            HOOK.with(|h| {
                if let Some(f) = h.borrow_mut().as_mut() {
                    f(stage, path);
                }
            });
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use std::os::unix::fs::PermissionsExt;

        /// puts the folder's mode back however the test ends, so it can be cleaned up
        struct Reopen<'a>(&'a Path);

        impl Drop for Reopen<'_> {
            fn drop(&mut self) {
                let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(0o755));
            }
        }

        #[test]
        fn a_recreated_folder_follows_the_umask_but_always_lets_its_owner_in() {
            assert_eq!(dir_mode_under(0o022), 0o755);
            assert_eq!(dir_mode_under(0o077), 0o700);
            assert_eq!(dir_mode_under(0o002), 0o775);
            assert_eq!(dir_mode_under(0o027), 0o750);
            assert_eq!(dir_mode_under(0), 0o777);
            // a umask that takes the owner's own bits still leaves the walk a way in
            assert_eq!(dir_mode_under(0o777), 0o300);
            assert_eq!(dir_mode_under(0o277), 0o700);
            assert_eq!(dir_mode_under(0o322), 0o755);
            // bits above the permission bits in a umask mean nothing
            assert_eq!(dir_mode_under(0o7022), 0o755);
        }

        #[test]
        fn a_mode_change_keeps_the_set_group_id_and_sticky_bits_a_folder_has() {
            assert_eq!(keeping_inherited_bits(0o2700, 0o755), 0o2755);
            assert_eq!(keeping_inherited_bits(0o1700, 0o750), 0o1750);
            assert_eq!(keeping_inherited_bits(0o3700, 0o700), 0o3700);
            assert_eq!(keeping_inherited_bits(0o700, 0o755), 0o755);
            // the file type bits of a real st_mode are dropped
            assert_eq!(keeping_inherited_bits(0o042700, 0o755), 0o2755);
            // set-user-ID means nothing on a folder and is never carried over
            assert_eq!(keeping_inherited_bits(0o4700, 0o755), 0o755);
            // nothing but permission bits is taken from the wanted mode
            assert_eq!(keeping_inherited_bits(0o700, 0o7755), 0o755);
        }

        #[test]
        fn a_folder_that_cannot_be_searched_fails_where_the_walk_opens_it() {
            let d = tempfile::tempdir().unwrap();
            let locked = d.path().join("locked");
            std::fs::create_dir(&locked).unwrap();
            let _reopen = Reopen(&locked);
            // read without search: a read-only open and an O_PATH open both succeed here
            std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o600)).unwrap();
            let probe = std::fs::symlink_metadata(locked.join("x"));
            if probe.err().map(|e| e.kind()) != Some(io::ErrorKind::PermissionDenied) {
                // running as root, where permissions do not apply
                return;
            }
            let top = File::open(d.path()).unwrap();
            let name = cstr(OsStr::new("locked")).unwrap();
            for flags in [SEARCH, libc::O_RDONLY] {
                let err = open_dir_at(top.as_fd(), &name, flags).unwrap_err();
                assert_eq!(err.raw_os_error(), Some(libc::EACCES), "flags {flags:#x}");
            }
        }
    }
}

#[cfg(windows)]
pub(crate) mod win {
    //! the few Win32 calls std does not wrap.

    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use std::path::Path;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, GetLastError, HANDLE, STILL_ACTIVE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        BY_HANDLE_FILE_INFORMATION, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
        FILE_BASIC_INFO, FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT,
        FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
        FileAttributeTagInfo, FileBasicInfo, GetFileInformationByHandle,
        GetFileInformationByHandleEx,
    };
    use windows_sys::Win32::System::Threading::{
        GetExitCodeProcess, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
    };

    pub fn file_identity(path: &Path) -> std::io::Result<(u64, i64)> {
        // attribute access with every share flag, so reading the identity never gets in the
        // way of another program that has the file open
        let f = std::fs::OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(path)?;
        let h = f.as_raw_handle() as HANDLE;
        // SAFETY: zeroed plain-data structs are valid and both calls write at most their size
        unsafe {
            let mut info: BY_HANDLE_FILE_INFORMATION = std::mem::zeroed();
            if GetFileInformationByHandle(h, &mut info) == 0 {
                return Err(std::io::Error::last_os_error());
            }
            let mut basic: FILE_BASIC_INFO = std::mem::zeroed();
            if GetFileInformationByHandleEx(
                h,
                FileBasicInfo,
                (&raw mut basic).cast(),
                std::mem::size_of::<FILE_BASIC_INFO>() as u32,
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            let index = (u64::from(info.nFileIndexHigh) << 32) | u64::from(info.nFileIndexLow);
            // ChangeTime counts 100 ns ticks; it is only ever compared for equality
            Ok((index, basic.ChangeTime))
        }
    }

    /// the reparse tag of an open file. None means it is not a reparse point.
    pub fn reparse_tag(f: &std::fs::File) -> std::io::Result<Option<u32>> {
        let h = f.as_raw_handle() as HANDLE;
        // SAFETY: a zeroed plain-data struct is valid and the call writes at most its size
        unsafe {
            let mut info: FILE_ATTRIBUTE_TAG_INFO = std::mem::zeroed();
            if GetFileInformationByHandleEx(
                h,
                FileAttributeTagInfo,
                (&raw mut info).cast(),
                std::mem::size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32,
            ) == 0
            {
                return Err(std::io::Error::last_os_error());
            }
            Ok(
                (info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0)
                    .then_some(info.ReparseTag),
            )
        }
    }

    /// symlinks and junctions carry the name-surrogate bit (`IsReparseTagNameSurrogate`), so
    /// following them would name another file. Cloud placeholders and deduplicated files do
    /// not.
    pub fn is_name_surrogate(tag: u32) -> bool {
        tag & 0x2000_0000 != 0
    }

    pub fn process_alive(pid: u32) -> bool {
        // SAFETY: the handle is checked before use and closed exactly once
        unsafe {
            let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
            if h.is_null() {
                // a process that exists but belongs to someone else cannot be opened
                return GetLastError() == ERROR_ACCESS_DENIED;
            }
            let mut code = 0u32;
            let ok = GetExitCodeProcess(h, &mut code);
            CloseHandle(h);
            ok != 0 && code == STILL_ACTIVE as u32
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn normalise_resolves_dot_dot() {
        let p = |s: &str| PathBuf::from(s);
        if cfg!(windows) {
            assert_eq!(
                normalise(Path::new(r"C:\a\sub\..\..\escape.txt")),
                p(r"C:\escape.txt")
            );
            assert_eq!(normalise(Path::new(r"C:\a\.\b")), p(r"C:\a\b"));
        } else {
            assert_eq!(
                normalise(Path::new("/a/sub/../../escape.txt")),
                p("/escape.txt")
            );
            assert_eq!(normalise(Path::new("/a/./b")), p("/a/b"));
        }
    }

    #[cfg(unix)]
    #[test]
    fn dot_dot_at_the_root_stays_at_the_root() {
        assert_eq!(normalise(Path::new("/../x")), PathBuf::from("/x"));
        assert_eq!(normalise(Path::new("a/../../x")), PathBuf::from("../x"));
    }

    #[cfg(windows)]
    #[test]
    fn windows_spellings_of_one_path_agree() {
        let want = PathBuf::from(r"C:\work\a.txt");
        for s in [
            r"C:\work\a.txt",
            "c:/work/a.txt",
            r"c:\work\.\sub\..\a.txt",
            r"\\?\C:\work\a.txt",
            r"C:\..\work\a.txt",
        ] {
            assert_eq!(normalise(Path::new(s)), want, "{s}");
        }
        assert_eq!(
            normalise(Path::new(r"\\?\UNC\server\share\x\..\y.txt")),
            PathBuf::from(r"\\server\share\y.txt")
        );
        assert_eq!(
            normalise(Path::new("//server/share/d/e.txt")),
            PathBuf::from(r"\\server\share\d\e.txt")
        );
    }

    #[cfg(windows)]
    #[test]
    fn trailing_dots_and_spaces_and_case_are_one_key() {
        assert_eq!(
            normalise(Path::new(r"C:\work\a.txt. ")),
            PathBuf::from(r"C:\work\a.txt")
        );
        assert!(same_key(
            Path::new(r"c:\Work\A.TXT"),
            Path::new(r"C:\work\a.txt.")
        ));
        assert!(key_starts_with(
            Path::new(r"C:\WORK\sub\f"),
            Path::new(r"c:\work")
        ));
        // the stored spelling is kept
        assert_eq!(
            normalise(Path::new(r"C:\Work\A.TXT")),
            PathBuf::from(r"C:\Work\A.TXT")
        );
    }

    #[cfg(unix)]
    #[test]
    fn unix_keys_keep_case() {
        assert!(!same_key(Path::new("/a/B"), Path::new("/a/b")));
        assert!(!key_starts_with(Path::new("/A/b"), Path::new("/a")));
    }

    #[test]
    fn resolve_parent_follows_a_symlinked_directory() {
        let d = tempfile::tempdir().unwrap();
        let real = canonical(d.path()).unwrap();
        let p = resolve_parent(&d.path().join("f.txt"));
        assert_eq!(p, real.join("f.txt"));
        let missing = d.path().join("no/such/f.txt");
        assert_eq!(resolve_parent(&missing), real.join("no/such/f.txt"));
    }

    #[cfg(windows)]
    #[test]
    fn canonical_has_no_verbatim_prefix() {
        let d = tempfile::tempdir().unwrap();
        let c = canonical(d.path()).unwrap();
        assert!(!c.to_string_lossy().starts_with(r"\\?\"), "{}", c.display());
        assert!(c.is_absolute());
    }

    #[cfg(windows)]
    #[test]
    fn file_identity_changes_on_rewrite() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        fs::write(&f, "one").unwrap();
        let before = win::file_identity(&f).unwrap();
        assert_ne!(before.0, 0);
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&f, "two").unwrap();
        let after = win::file_identity(&f).unwrap();
        assert_eq!(before.0, after.0, "same file, same index");
        assert_ne!(before.1, after.1, "a write moves the change time");
    }

    #[test]
    fn this_process_is_alive() {
        assert!(process_alive(std::process::id()));
    }

    #[test]
    fn a_finished_process_is_not_alive() {
        #[cfg(windows)]
        let mut c = std::process::Command::new("cmd")
            .args(["/C", "exit 0"])
            .spawn()
            .unwrap();
        #[cfg(not(windows))]
        let mut c = std::process::Command::new("true").spawn().unwrap();
        let pid = c.id();
        assert!(c.wait().unwrap().success());
        assert!(!process_alive(pid), "pid {pid} was reaped");
        // no real process has this id; on Unix it does not even fit a pid_t
        assert!(!process_alive(u32::MAX));
    }

    #[test]
    fn strip_verbatim_leaves_plain_paths_alone() {
        let mut plain = vec!["relative/f.txt", "f.txt", ""];
        if cfg!(windows) {
            plain.extend([r"C:\work\f.txt", r"\\server\share\f.txt", r"\\.\pipe\x"]);
        } else {
            // a verbatim spelling means nothing on Unix, where it is an ordinary name
            plain.extend(["/work/f.txt", "/", r"\\?\C:\x"]);
        }
        for s in plain {
            assert_eq!(strip_verbatim(Path::new(s)), PathBuf::from(s), "{s}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn file_identity_changes_on_a_same_size_rewrite_that_keeps_the_mtime() {
        let d = tempfile::tempdir().unwrap();
        let f = d.path().join("f");
        fs::write(&f, "one").unwrap();
        let md = fs::metadata(&f).unwrap();
        let before = file_identity(&f, &md);
        // the change time comes from a coarse clock on some file systems, so the rewrite
        // waits out one tick; nothing else is being waited for here
        std::thread::sleep(std::time::Duration::from_millis(20));
        fs::write(&f, "two").unwrap();
        fs::File::options()
            .write(true)
            .open(&f)
            .unwrap()
            .set_modified(md.modified().unwrap())
            .unwrap();
        let md2 = fs::metadata(&f).unwrap();
        assert_eq!(md2.len(), md.len());
        assert_eq!(md2.modified().unwrap(), md.modified().unwrap());
        let after = file_identity(&f, &md2);
        assert_eq!(before.0, after.0, "the same inode");
        assert_ne!(before.1, after.1, "the change time moved");
    }

    #[test]
    fn clone_or_copy_copies_bytes_and_leaves_the_source_alone() {
        // on Linux this reaches the FICLONE call, which only succeeds on Btrfs, XFS or
        // bcachefs. CI runners use ext4, so there the plain copy fallback is what runs and
        // the reflink success path is not covered by any test
        let d = tempfile::tempdir().unwrap();
        let src = d.path().join("src.bin");
        let bytes: Vec<u8> = (0..=255u8).cycle().take(70_000).collect();
        fs::write(&src, &bytes).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&src, fs::Permissions::from_mode(0o640)).unwrap();
        }
        let dst = d.path().join("dst.bin");
        clone_or_copy(&src, &dst).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), bytes);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&dst).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o640, "{mode:o}");
        }
        // a clone shares blocks until written, so a write to the copy must not reach the source
        fs::write(&dst, b"changed").unwrap();
        assert_eq!(fs::read(&src).unwrap(), bytes);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn clone_or_copy_does_not_follow_a_symlink_source() {
        let d = tempfile::tempdir().unwrap();
        let real = d.path().join("real.txt");
        fs::write(&real, "target\n").unwrap();
        let link = d.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let dst = d.path().join("dst");
        clone_or_copy(&link, &dst).unwrap();
        let md = fs::symlink_metadata(&dst).unwrap();
        assert!(
            md.file_type().is_symlink(),
            "CLONE_NOFOLLOW clones the link"
        );
        assert_eq!(fs::read_link(&dst).unwrap(), real);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn process_name_names_a_live_process_only() {
        let me = process_name(std::process::id()).unwrap();
        assert!(!me.is_empty());
        assert!(!me.contains('\n'), "{me:?}");
        assert_eq!(process_name(u32::MAX), None);
    }
}
