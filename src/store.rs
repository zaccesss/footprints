//! the ledger: one SQLite database of actions plus the blob store holding file images.

use crate::blob::BlobStore;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OptionalExtension, Row, params};
use serde::{Deserialize, Serialize};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::time::Duration;

pub(crate) const SCHEMA_VERSION: i64 = 2;

/// a pending action older than this is a call that was denied or never reported back. A post
/// hook never pairs with one. `footprints import` refuses a pending row younger than this.
pub const PAIRING_MAX_AGE_MS: i64 = 24 * 60 * 60 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    FileWrite,
    FileDelete,
    FileCreate,
    Command,
    Network,
}

impl Kind {
    pub fn as_str(self) -> &'static str {
        match self {
            Kind::FileWrite => "file_write",
            Kind::FileDelete => "file_delete",
            Kind::FileCreate => "file_create",
            Kind::Command => "command",
            Kind::Network => "network",
        }
    }

    pub fn is_file(self) -> bool {
        matches!(self, Kind::FileWrite | Kind::FileDelete | Kind::FileCreate)
    }

    /// picks the file kind from whether the file existed before and after.
    pub fn for_file(existed_before: bool, exists_after: bool) -> Kind {
        match (existed_before, exists_after) {
            (false, true) => Kind::FileCreate,
            (true, false) => Kind::FileDelete,
            _ => Kind::FileWrite,
        }
    }
}

impl fmt::Display for Kind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for Kind {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "file_write" => Kind::FileWrite,
            "file_delete" => Kind::FileDelete,
            "file_create" => Kind::FileCreate,
            "command" => Kind::Command,
            "network" => Kind::Network,
            other => bail!(
                "unknown kind {other:?}: expected file_write, file_delete, file_create, command or network"
            ),
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Status {
    /// the pre-image is stored but the tool has not reported back yet
    Pending,
    Recorded,
    Undone,
}

impl Status {
    pub fn as_str(self) -> &'static str {
        match self {
            Status::Pending => "pending",
            Status::Recorded => "recorded",
            Status::Undone => "undone",
        }
    }
}

impl FromStr for Status {
    type Err = anyhow::Error;
    fn from_str(s: &str) -> Result<Self> {
        Ok(match s {
            "pending" => Status::Pending,
            "recorded" => Status::Recorded,
            "undone" => Status::Undone,
            other => bail!("unknown status {other:?}"),
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Action {
    pub id: i64,
    /// milliseconds since the Unix epoch
    pub time_ms: i64,
    pub end_time_ms: Option<i64>,
    pub agent: String,
    pub session: String,
    pub kind: Kind,
    /// a path for file actions, a command line for commands and a URL or query for network calls
    pub target: String,
    pub pre_hash: Option<String>,
    pub post_hash: Option<String>,
    /// set whenever the file existed before, even when its contents could not be stored
    pub pre_size: Option<i64>,
    /// set whenever the file existed after, even when its contents could not be stored
    pub post_size: Option<i64>,
    pub pre_mode: Option<u32>,
    pub intent: Option<String>,
    pub reversible: bool,
    pub status: Status,
    pub tool: Option<String>,
    pub tool_use_id: Option<String>,
    pub parent_id: Option<i64>,
    pub cwd: Option<String>,
    pub note: Option<String>,
    pub undone_by: Option<i64>,
    pub undo_of: Option<i64>,
    #[serde(skip)]
    pub manifest_hash: Option<String>,
    /// for a `footprints run` command that has not finished: where its pre-image copies live,
    /// so a run that was killed can still be recorded later
    #[serde(skip)]
    pub staging: Option<String>,
}

impl Action {
    /// a blank action with the given identity; callers fill in the rest before inserting.
    pub fn new(agent: &str, session: &str, kind: Kind, target: &str) -> Self {
        Action {
            id: 0,
            time_ms: now_ms(),
            end_time_ms: None,
            agent: agent.to_string(),
            session: session.to_string(),
            kind,
            target: target.to_string(),
            pre_hash: None,
            post_hash: None,
            pre_size: None,
            post_size: None,
            pre_mode: None,
            intent: None,
            reversible: false,
            status: Status::Recorded,
            tool: None,
            tool_use_id: None,
            parent_id: None,
            cwd: None,
            note: None,
            undone_by: None,
            undo_of: None,
            manifest_hash: None,
            staging: None,
        }
    }
}

#[derive(Debug, Default, Clone)]
pub struct Filter {
    pub session: Option<String>,
    pub agent: Option<String>,
    pub kind: Option<Kind>,
    /// keep only the most recent N matching actions
    pub limit: Option<usize>,
}

/// identifies one version of a file on disk. The inode and ctime are included because a
/// rewrite can keep the size and put the old mtime back (`touch -r`, `cp -p`), but the kernel
/// always moves ctime forward and a user cannot set it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CacheKey<'a> {
    pub path: &'a str,
    pub size: i64,
    pub mtime_ns: i64,
    pub ino: i64,
    pub ctime_ns: i64,
}

pub struct Store {
    // declared before the lock so the connection is closed before the lock is released
    conn: Connection,
    pub blobs: BlobStore,
    home: PathBuf,
    ledger_lock: std::fs::File,
    /// how the lock is held now. Only a prune ever changes it after the open
    lock_mode: std::cell::Cell<LockMode>,
}

/// how a store holds `locks/ledger.lock`. Every process that reads or writes the ledger holds
/// it shared. A prune holds it shared too while it plans and builds its archive, then
/// exclusively for the short step that deletes rows and blobs, since a running daemon, wrapper
/// or hook may be about to point a new action at one of those blobs.
#[derive(Clone, Copy, PartialEq, Eq)]
enum LockMode {
    Shared,
    Exclusive,
}

/// how long a prune waits to hold the ledger alone for its final step. A hook holds the ledger
/// for a few milliseconds, so this outlasts any hook that happens to be running and still
/// gives up quickly when a wrapper, the daemon or the MCP server has the ledger open.
pub(crate) const ALONE_WAIT: Duration = Duration::from_secs(2);

/// the pause between two tries for the lock while waiting.
const LOCK_POLL: Duration = Duration::from_millis(10);

/// the error for a prune that needs the ledger to itself while another process holds the
/// ledger lock: from `open_exclusive` at its start and from its final step.
#[derive(Debug)]
pub struct Busy;

impl fmt::Display for Busy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(
            "another footprints process is using the ledger: a `footprints run`, the daemon, the \
             MCP server, the menu bar app or a hook. Stop it (or close the agent that runs it) and \
             try again",
        )
    }
}

impl std::error::Error for Busy {}

pub fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

/// the data directory: `FOOTPRINTS_HOME` or the platform default from [`crate::platform`].
pub fn default_home() -> Result<PathBuf> {
    crate::platform::default_home()
}

/// creates a directory that only the owner can read, since it holds copies of whatever files
/// an agent touched, secrets included.
pub fn private_dir(path: &Path) -> Result<()> {
    private_dir_all(path)
}

/// creates a folder and any missing parents with mode 0700 at mkdir, so none of them is ever
/// readable by others whatever the umask. The folder itself is narrowed to 0700 if it already
/// existed wider.
pub fn private_dir_all(path: &Path) -> Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(path)
        .with_context(|| format!("creating directory {}", path.display()))?;
    crate::snapshot::set_mode(path, Some(0o700))
}

/// open options that create a file with mode 0600 from the start, so a new file is never
/// readable by others even for a moment. The mode only applies when the file is created.
pub fn private_options() -> std::fs::OpenOptions {
    #[allow(unused_mut)]
    let mut o = std::fs::OpenOptions::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o
}

/// opens a file under the data directory with `opts` (normally from [`private_options`]) and
/// narrows it to 0600 when an earlier version of footprints left it readable by others. The
/// narrowing is best effort: a file owned by another account is still opened.
pub fn open_private(opts: &std::fs::OpenOptions, path: &Path) -> std::io::Result<std::fs::File> {
    let f = opts.open(path)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        if let Ok(md) = f.metadata()
            && md.is_file()
            && md.permissions().mode() & 0o077 != 0
        {
            let _ = f.set_permissions(std::fs::Permissions::from_mode(0o600));
        }
    }
    Ok(f)
}

/// writes a whole file, creating it with mode 0600. An existing file is truncated and keeps
/// the mode its owner gave it.
pub fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut f = private_options()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    f.write_all(bytes)
}

/// makes sure an SQLite database file exists with mode 0600 before SQLite opens it. SQLite
/// gives the -wal and -shm files it creates beside it the same mode, so the whole ledger stays
/// private whatever the umask.
pub fn private_database(path: &Path) -> Result<()> {
    open_private(private_options().read(true).write(true).create(true), path)
        .with_context(|| format!("creating {}", path.display()))?;
    Ok(())
}

/// the file creation mask the process started with, before [`tighten_umask`] changed it.
/// `u32::MAX` means it was never changed.
#[cfg(unix)]
static INHERITED_UMASK: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(u32::MAX);

/// sets the process umask to 077 as a second line of defence behind the explicit modes, and
/// remembers the old mask so `footprints run` can give it back to the command it starts.
pub fn tighten_umask() {
    #[cfg(unix)]
    {
        // SAFETY: umask only changes this process's file creation mask and cannot fail
        let old = unsafe { libc::umask(0o077) };
        INHERITED_UMASK.store(old as u32, std::sync::atomic::Ordering::SeqCst);
    }
}

/// the umask the process inherited. None when [`tighten_umask`] has not run or on Windows,
/// which has no umask.
pub fn inherited_umask() -> Option<u32> {
    #[cfg(unix)]
    {
        let m = INHERITED_UMASK.load(std::sync::atomic::Ordering::SeqCst);
        if m != u32::MAX {
            return Some(m);
        }
    }
    None
}

pub(crate) const COLUMNS: &str = "id, time_ms, end_time_ms, agent, session, kind, target, pre_hash, post_hash, \
     pre_size, post_size, pre_mode, intent, reversible, status, tool, tool_use_id, parent_id, cwd, \
     note, undone_by, undo_of, manifest_hash, staging";

pub(crate) const SCHEMA: &str = "CREATE TABLE IF NOT EXISTS actions (
        id INTEGER PRIMARY KEY AUTOINCREMENT,
        time_ms INTEGER NOT NULL,
        end_time_ms INTEGER,
        agent TEXT NOT NULL,
        session TEXT NOT NULL,
        kind TEXT NOT NULL,
        target TEXT NOT NULL,
        pre_hash TEXT,
        post_hash TEXT,
        pre_size INTEGER,
        post_size INTEGER,
        pre_mode INTEGER,
        intent TEXT,
        reversible INTEGER NOT NULL,
        status TEXT NOT NULL,
        tool TEXT,
        tool_use_id TEXT,
        parent_id INTEGER REFERENCES actions(id),
        cwd TEXT,
        note TEXT,
        undone_by INTEGER,
        undo_of INTEGER,
        manifest_hash TEXT,
        staging TEXT
    );
    CREATE INDEX IF NOT EXISTS actions_session ON actions(session);
    CREATE INDEX IF NOT EXISTS actions_agent ON actions(agent);
    CREATE INDEX IF NOT EXISTS actions_tool_use ON actions(tool_use_id);
    CREATE TABLE IF NOT EXISTS file_cache (
        path TEXT PRIMARY KEY,
        size INTEGER NOT NULL,
        mtime_ns INTEGER NOT NULL,
        ino INTEGER NOT NULL,
        ctime_ns INTEGER NOT NULL,
        hash TEXT NOT NULL
    );";

impl Store {
    pub fn open_default() -> Result<Self> {
        Self::open(&default_home()?)
    }

    pub fn open(home: &Path) -> Result<Self> {
        Self::open_with(home, LockMode::Shared)
    }

    /// opens the ledger as its only user, failing with [`Busy`] when any other footprints
    /// process has it open. Other processes that start meanwhile wait until this store is
    /// dropped or a prune steps it down to a shared hold.
    pub fn open_exclusive(home: &Path) -> Result<Self> {
        Self::open_with(home, LockMode::Exclusive)
    }

    fn open_with(home: &Path, lock: LockMode) -> Result<Self> {
        let db = home.join("ledger.db");
        let first_use = !db.exists();
        {
            let mut b = std::fs::DirBuilder::new();
            b.recursive(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::DirBuilderExt;
                b.mode(0o700);
            }
            b.create(home)
                .with_context(|| format!("creating data directory {}", home.display()))?;
        }
        if first_use {
            // narrowed when the ledger is first made there; a directory already in use is left
            // as its owner set it
            crate::snapshot::set_mode(home, Some(0o700))?;
        }
        let ledger_lock = take_ledger_lock(home, lock)?;
        private_database(&db)?;
        let conn = Connection::open(&db)?;
        // hooks for parallel tool calls can write at the same moment, so wait rather than fail
        conn.busy_timeout(Duration::from_secs(10))?;
        // journal_mode is persistent, so it is only written once and later hooks open without
        // taking a write lock
        let mode: String = conn.pragma_query_value(None, "journal_mode", |r| r.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            conn.pragma_update(None, "journal_mode", "WAL")?;
        }
        // NORMAL is durable against application crashes in WAL mode and avoids an fsync per write
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        let version: i64 = conn.pragma_query_value(None, "user_version", |r| r.get(0))?;
        if version > SCHEMA_VERSION {
            bail!(
                "the ledger at {} was written by a newer footprints (schema {version}); upgrade to read it",
                home.display()
            );
        }
        if version != SCHEMA_VERSION {
            if version == 1 {
                // the cache is only an optimisation, so it is rebuilt with the new key rather
                // than migrated
                conn.execute_batch(
                    "ALTER TABLE actions ADD COLUMN staging TEXT;
                     DROP TABLE IF EXISTS file_cache;",
                )?;
            }
            conn.execute_batch(SCHEMA)?;
            conn.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        }
        let blobs = BlobStore::open(home.join("blobs"))?;
        Ok(Store {
            conn,
            blobs,
            home: home.to_path_buf(),
            ledger_lock,
            lock_mode: std::cell::Cell::new(lock),
        })
    }

    pub fn home(&self) -> &Path {
        &self.home
    }

    fn lock_path(&self) -> PathBuf {
        self.home.join("locks").join("ledger.lock")
    }

    /// steps an exclusive hold on the ledger down to the shared one every other process takes,
    /// so they can open the ledger and record again. A file is never locked while it already
    /// holds a lock: the standard library leaves that unspecified and on Windows the second
    /// lock would conflict with the first. So the lock is given up and taken again on the same
    /// handle. Another process can get in between the two, which is why a prune checks its
    /// rows again once it holds the ledger alone.
    pub(crate) fn share_ledger(&self) -> Result<()> {
        if self.lock_mode.get() == LockMode::Shared {
            return Ok(());
        }
        let path = self.lock_path();
        self.ledger_lock
            .unlock()
            .with_context(|| format!("could not unlock {}", path.display()))?;
        // waits like any other open does. Only another prune's short exclusive step is ever
        // in the way
        self.ledger_lock
            .lock_shared()
            .with_context(|| format!("could not lock {}", path.display()))?;
        self.lock_mode.set(LockMode::Shared);
        Ok(())
    }

    /// steps the shared hold up to an exclusive one, trying for at most `wait`. Fails with
    /// [`Busy`] when another process still has the ledger open by then. The shared hold is
    /// taken back first, so the store is never left without the lock. The lock is given up
    /// before it is asked for again, as in [`Store::share_ledger`].
    pub(crate) fn take_ledger_alone(&self, wait: Duration) -> Result<()> {
        if self.lock_mode.get() == LockMode::Exclusive {
            return Ok(());
        }
        let path = self.lock_path();
        self.ledger_lock
            .unlock()
            .with_context(|| format!("could not unlock {}", path.display()))?;
        let deadline = std::time::Instant::now() + wait;
        let failed = loop {
            match self.ledger_lock.try_lock() {
                Ok(()) => {
                    self.lock_mode.set(LockMode::Exclusive);
                    return Ok(());
                }
                Err(std::fs::TryLockError::WouldBlock) => {
                    if std::time::Instant::now() >= deadline {
                        break anyhow::Error::from(Busy);
                    }
                    std::thread::sleep(LOCK_POLL);
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    break anyhow::Error::from(e)
                        .context(format!("could not lock {}", path.display()));
                }
            }
        };
        self.ledger_lock
            .lock_shared()
            .with_context(|| format!("could not lock {}", path.display()))?;
        Err(failed)
    }

    pub(crate) fn conn(&self) -> &Connection {
        &self.conn
    }

    pub fn insert(&self, a: &Action) -> Result<i64> {
        self.conn.execute(
            "INSERT INTO actions (time_ms, end_time_ms, agent, session, kind, target, pre_hash,
                post_hash, pre_size, post_size, pre_mode, intent, reversible, status, tool,
                tool_use_id, parent_id, cwd, note, undone_by, undo_of, manifest_hash, staging)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17,
                ?18, ?19, ?20, ?21, ?22, ?23)",
            params![
                a.time_ms,
                a.end_time_ms,
                a.agent,
                a.session,
                a.kind.as_str(),
                a.target,
                a.pre_hash,
                a.post_hash,
                a.pre_size,
                a.post_size,
                a.pre_mode,
                a.intent,
                a.reversible,
                a.status.as_str(),
                a.tool,
                a.tool_use_id,
                a.parent_id,
                a.cwd,
                a.note,
                a.undone_by,
                a.undo_of,
                a.manifest_hash,
                a.staging,
            ],
        )?;
        Ok(self.conn.last_insert_rowid())
    }

    /// inserts an action under its own id, for restoring a pruned archive. Ids are never
    /// reused (the table is AUTOINCREMENT), so a pruned id is still free unless the archive was
    /// already restored.
    pub(crate) fn insert_with_id(&self, a: &Action) -> Result<()> {
        self.conn.execute(
            &format!(
                "INSERT INTO actions ({COLUMNS}) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
                    ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20, ?21, ?22, ?23, ?24)"
            ),
            params![
                a.id,
                a.time_ms,
                a.end_time_ms,
                a.agent,
                a.session,
                a.kind.as_str(),
                a.target,
                a.pre_hash,
                a.post_hash,
                a.pre_size,
                a.post_size,
                a.pre_mode,
                a.intent,
                a.reversible,
                a.status.as_str(),
                a.tool,
                a.tool_use_id,
                a.parent_id,
                a.cwd,
                a.note,
                a.undone_by,
                a.undo_of,
                a.manifest_hash,
                a.staging,
            ],
        )?;
        Ok(())
    }

    /// writes every mutable field of an existing action back to the ledger.
    pub fn save(&self, a: &Action) -> Result<()> {
        let n = self.conn.execute(
            "UPDATE actions SET end_time_ms = ?2, kind = ?3, target = ?4, pre_hash = ?5,
                post_hash = ?6, pre_size = ?7, post_size = ?8, pre_mode = ?9, intent = ?10,
                reversible = ?11, status = ?12, note = ?13, undone_by = ?14, manifest_hash = ?15,
                staging = ?16
             WHERE id = ?1",
            params![
                a.id,
                a.end_time_ms,
                a.kind.as_str(),
                a.target,
                a.pre_hash,
                a.post_hash,
                a.pre_size,
                a.post_size,
                a.pre_mode,
                a.intent,
                a.reversible,
                a.status.as_str(),
                a.note,
                a.undone_by,
                a.manifest_hash,
                a.staging,
            ],
        )?;
        if n == 0 {
            bail!("no action with id {}", a.id);
        }
        Ok(())
    }

    pub fn delete(&self, id: i64) -> Result<()> {
        self.conn
            .execute("DELETE FROM actions WHERE id = ?1", params![id])?;
        Ok(())
    }

    pub fn get(&self, id: i64) -> Result<Option<Action>> {
        let sql = format!("SELECT {COLUMNS} FROM actions WHERE id = ?1");
        Ok(self
            .conn
            .query_row(&sql, params![id], row_to_action)
            .optional()?)
    }

    pub fn require(&self, id: i64) -> Result<Action> {
        self.get(id)?
            .with_context(|| format!("no action with id {id}; run `footprints log` to list them"))
    }

    /// matching actions in time order, oldest first. A row that cannot be read is skipped with
    /// a warning naming its id, so one damaged entry never hides the rest of the timeline.
    pub fn list(&self, f: &Filter) -> Result<Vec<Action>> {
        let mut sql = format!("SELECT {COLUMNS} FROM actions WHERE 1 = 1");
        let mut args: Vec<String> = Vec::new();
        if let Some(s) = &f.session {
            args.push(s.clone());
            sql.push_str(&format!(" AND session = ?{}", args.len()));
        }
        if let Some(a) = &f.agent {
            args.push(a.clone());
            sql.push_str(&format!(" AND agent = ?{}", args.len()));
        }
        if let Some(k) = f.kind {
            args.push(k.as_str().to_string());
            sql.push_str(&format!(" AND kind = ?{}", args.len()));
        }
        sql.push_str(" ORDER BY id DESC");
        if let Some(n) = f.limit {
            sql.push_str(&format!(" LIMIT {n}"));
        }
        let mut out = self.query_lenient(&sql, rusqlite::params_from_iter(args.iter()))?;
        out.reverse();
        Ok(out)
    }

    pub fn children(&self, parent: i64) -> Result<Vec<Action>> {
        let sql = format!("SELECT {COLUMNS} FROM actions WHERE parent_id = ?1 ORDER BY id");
        self.query_lenient(&sql, params![parent])
    }

    /// `footprints run` commands that never finished and still have a staging area.
    pub fn unfinished_runs(&self) -> Result<Vec<Action>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM actions WHERE status = 'pending' AND staging IS NOT NULL
             ORDER BY id"
        );
        self.query_lenient(&sql, [])
    }

    /// actions that finished at or after `since_ms`, plus pending ones that are recent or
    /// belong to a running wrapper. The daemon uses these to tell whether a change it saw was
    /// already recorded by a hook, the wrapper or an undo.
    pub fn recent(&self, since_ms: i64, pending_since_ms: i64) -> Result<Vec<Action>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM actions WHERE COALESCE(end_time_ms, time_ms) >= ?1
             OR (status = 'pending' AND (time_ms >= ?2 OR staging IS NOT NULL)) ORDER BY id"
        );
        self.query_lenient(&sql, params![since_ms, pending_since_ms])
    }

    /// daemon sessions left pending by a daemon that stopped without shutting down cleanly.
    pub fn pending_daemons(&self) -> Result<Vec<Action>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM actions WHERE status = 'pending' AND tool = 'daemon'
             AND parent_id IS NULL ORDER BY id"
        );
        self.query_lenient(&sql, [])
    }

    fn query_lenient(&self, sql: &str, args: impl rusqlite::Params) -> Result<Vec<Action>> {
        let mut stmt = self.conn.prepare(sql)?;
        let rows = stmt.query_map(args, |r| {
            Ok(match row_to_action(r) {
                Ok(a) => Some(a),
                Err(e) => {
                    let id: i64 = r.get(0).unwrap_or(-1);
                    eprintln!("footprints: warning: skipping unreadable action #{id}: {e}");
                    None
                }
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            if let Some(a) = r? {
                out.push(a);
            }
        }
        Ok(out)
    }

    /// finds the pending action a post hook belongs to. A row older than a day is never
    /// paired: no tool call runs that long. A row restored by `footprints import` is
    /// always at least that old, so an archive cannot plant a pre-image for a later call.
    /// With a tool use id the tool and target must match too, so a reused or forged id cannot
    /// attach a post-image to another file. A
    /// row with a different tool use id belongs to another call, often a denied one. It is never
    /// adopted, since its old pre-image would let an undo erase later edits.
    pub fn find_pending(
        &self,
        session: Option<&str>,
        tool_use_id: Option<&str>,
        tool: &str,
        target: Option<&str>,
    ) -> Result<Option<Action>> {
        let since = now_ms() - PAIRING_MAX_AGE_MS;
        let sql = format!(
            "SELECT {COLUMNS} FROM actions WHERE status = 'pending' AND parent_id IS NULL
             AND tool = ?1 AND (?2 IS NULL OR {t2}) AND (?3 IS NULL OR session = ?3)
             AND ((?4 IS NOT NULL AND tool_use_id = ?4) OR (?4 IS NULL AND tool_use_id IS NULL))
             AND time_ms >= ?5 ORDER BY id DESC LIMIT 1",
            t2 = target_eq(2)
        );
        let found = self
            .conn
            .query_row(
                &sql,
                params![tool, target, session, tool_use_id, since],
                row_to_action,
            )
            .optional()?;
        if found.is_some() || tool_use_id.is_none() {
            return Ok(found);
        }
        // a pre hook without an id paired with a post hook that has one
        let sql = format!(
            "SELECT {COLUMNS} FROM actions WHERE status = 'pending' AND parent_id IS NULL
             AND tool = ?1 AND (?2 IS NULL OR {t2}) AND (?3 IS NULL OR session = ?3)
             AND tool_use_id IS NULL AND time_ms >= ?4 ORDER BY id DESC LIMIT 1",
            t2 = target_eq(2)
        );
        Ok(self
            .conn
            .query_row(&sql, params![tool, target, session, since], row_to_action)
            .optional()?)
    }

    /// the newest action of any kind that names this target.
    pub fn latest_for_target(&self, target: &str) -> Result<Option<Action>> {
        let sql = format!(
            "SELECT {COLUMNS} FROM actions WHERE {} ORDER BY id DESC LIMIT 1",
            target_eq(1)
        );
        Ok(self
            .conn
            .query_row(&sql, params![target], row_to_action)
            .optional()?)
    }

    /// true when any action newer than `id` names the same target.
    pub fn newer_for_target(&self, target: &str, id: i64) -> Result<bool> {
        let n: i64 = self.conn.query_row(
            &format!(
                "SELECT COUNT(*) FROM actions WHERE {} AND id > ?2",
                target_eq(1)
            ),
            params![target, id],
            |r| r.get(0),
        )?;
        Ok(n > 0)
    }

    pub fn cache_get(&self, k: CacheKey<'_>) -> Result<Option<String>> {
        let hash: Option<String> = self
            .conn
            .query_row(
                "SELECT hash FROM file_cache WHERE path = ?1 AND size = ?2 AND mtime_ns = ?3
                 AND ino = ?4 AND ctime_ns = ?5",
                params![k.path, k.size, k.mtime_ns, k.ino, k.ctime_ns],
                |r| r.get(0),
            )
            .optional()?;
        // a cache entry is only useful while its blob is still on disk
        Ok(hash.filter(|h| self.blobs.contains(h)))
    }

    pub fn cache_put(&self, k: CacheKey<'_>, hash: &str) -> Result<()> {
        self.conn.execute(
            "INSERT INTO file_cache (path, size, mtime_ns, ino, ctime_ns, hash)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)
             ON CONFLICT(path) DO UPDATE SET size = ?2, mtime_ns = ?3, ino = ?4, ctime_ns = ?5,
                hash = ?6",
            params![k.path, k.size, k.mtime_ns, k.ino, k.ctime_ns, hash],
        )?;
        Ok(())
    }

    /// runs `f` inside one transaction, which turns thousands of cache writes into one commit.
    pub fn batch<T>(&self, f: impl FnOnce(&Store) -> Result<T>) -> Result<T> {
        self.conn.execute_batch("BEGIN IMMEDIATE")?;
        match f(self) {
            Ok(v) => {
                self.conn.execute_batch("COMMIT")?;
                Ok(v)
            }
            Err(e) => {
                let _ = self.conn.execute_batch("ROLLBACK");
                Err(e)
            }
        }
    }

    /// for tests that need a damaged row.
    #[doc(hidden)]
    pub fn execute_raw(&self, sql: &str) -> Result<()> {
        self.conn.execute_batch(sql)?;
        Ok(())
    }
}

/// `File::lock_shared` and `File::try_lock` are `flock` on Unix and `LockFileEx` on Windows,
/// so the lock goes with the process: one that is killed never leaves the ledger locked.
fn take_ledger_lock(home: &Path, mode: LockMode) -> Result<std::fs::File> {
    let dir = home.join("locks");
    private_dir(&dir)?;
    let path = dir.join("ledger.lock");
    let file = open_private(
        private_options().create(true).truncate(false).write(true),
        &path,
    )
    .with_context(|| format!("opening {}", path.display()))?;
    match mode {
        LockMode::Shared => file
            .lock_shared()
            .with_context(|| format!("could not lock {}", path.display()))?,
        LockMode::Exclusive => match file.try_lock() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Err(Busy.into()),
            Err(std::fs::TryLockError::Error(e)) => {
                return Err(e).with_context(|| format!("could not lock {}", path.display()));
            }
        },
    }
    Ok(file)
}

/// an SQL test that the `target` column names the same path as parameter `n`. Windows file
/// systems ignore case, so there the comparison folds ASCII case; the stored target keeps its
/// spelling.
fn target_eq(n: usize) -> String {
    if cfg!(windows) {
        format!("lower(target) = lower(?{n})")
    } else {
        format!("target = ?{n}")
    }
}

pub(crate) fn row_to_action(r: &Row<'_>) -> rusqlite::Result<Action> {
    let kind: String = r.get(5)?;
    let status: String = r.get(14)?;
    let conv = |e: anyhow::Error| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, e.into())
    };
    Ok(Action {
        id: r.get(0)?,
        time_ms: r.get(1)?,
        end_time_ms: r.get(2)?,
        agent: r.get(3)?,
        session: r.get(4)?,
        kind: kind.parse().map_err(conv)?,
        target: r.get(6)?,
        pre_hash: r.get(7)?,
        post_hash: r.get(8)?,
        pre_size: r.get(9)?,
        post_size: r.get(10)?,
        pre_mode: r.get(11)?,
        intent: r.get(12)?,
        reversible: r.get(13)?,
        status: status.parse().map_err(conv)?,
        tool: r.get(15)?,
        tool_use_id: r.get(16)?,
        parent_id: r.get(17)?,
        cwd: r.get(18)?,
        note: r.get(19)?,
        undone_by: r.get(20)?,
        undo_of: r.get(21)?,
        manifest_hash: r.get(22)?,
        staging: r.get(23)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_store() -> (tempfile::TempDir, Store) {
        let dir = tempfile::tempdir().unwrap();
        let store = Store::open(&dir.path().join("home")).unwrap();
        (dir, store)
    }

    fn key(path: &str, mtime_ns: i64, ctime_ns: i64) -> CacheKey<'_> {
        CacheKey {
            path,
            size: 1,
            mtime_ns,
            ino: 7,
            ctime_ns,
        }
    }

    #[test]
    fn insert_get_and_save() {
        let (_d, store) = temp_store();
        let mut a = Action::new("tester", "s1", Kind::FileWrite, "/tmp/x");
        a.pre_hash = Some(store.blobs.put(b"before").unwrap());
        a.reversible = true;
        a.status = Status::Pending;
        let id = store.insert(&a).unwrap();
        let mut got = store.require(id).unwrap();
        assert_eq!(got.agent, "tester");
        assert_eq!(got.status, Status::Pending);
        got.post_hash = Some(store.blobs.put(b"after").unwrap());
        got.status = Status::Recorded;
        store.save(&got).unwrap();
        let again = store.require(id).unwrap();
        assert_eq!(again.status, Status::Recorded);
        assert_eq!(again.post_hash, got.post_hash);
    }

    #[test]
    fn list_filters_and_limits() {
        let (_d, store) = temp_store();
        for (agent, session) in [("a", "s1"), ("b", "s1"), ("a", "s2"), ("a", "s2")] {
            store
                .insert(&Action::new(agent, session, Kind::Command, "echo hi"))
                .unwrap();
        }
        let all = store.list(&Filter::default()).unwrap();
        assert_eq!(all.len(), 4);
        assert!(all[0].id < all[3].id, "oldest first");
        let s2 = store
            .list(&Filter {
                session: Some("s2".into()),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(s2.len(), 2);
        let a = store
            .list(&Filter {
                agent: Some("a".into()),
                limit: Some(2),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(a.len(), 2);
        assert_eq!(a[1].id, all[3].id, "limit keeps the newest");
    }

    #[test]
    fn a_damaged_row_is_skipped_not_fatal() {
        let (_d, store) = temp_store();
        store
            .insert(&Action::new("a", "s", Kind::Command, "one"))
            .unwrap();
        let bad = store
            .insert(&Action::new("a", "s", Kind::Command, "two"))
            .unwrap();
        store
            .insert(&Action::new("a", "s", Kind::Command, "three"))
            .unwrap();
        store
            .execute_raw(&format!(
                "UPDATE actions SET kind = 'garbage' WHERE id = {bad}"
            ))
            .unwrap();
        let all = store.list(&Filter::default()).unwrap();
        let targets: Vec<_> = all.iter().map(|a| a.target.as_str()).collect();
        assert_eq!(targets, ["one", "three"]);
    }

    #[test]
    fn same_content_in_many_actions_is_stored_once() {
        let (_d, store) = temp_store();
        for i in 0..5 {
            let mut a = Action::new("t", "s", Kind::FileWrite, &format!("/f{i}"));
            a.pre_hash = Some(store.blobs.put(b"shared content").unwrap());
            store.insert(&a).unwrap();
        }
        assert_eq!(store.blobs.count().unwrap(), 1);
    }

    #[test]
    fn find_pending_needs_id_tool_and_target_to_agree() {
        let (_d, store) = temp_store();
        let mut a = Action::new("t", "s", Kind::FileWrite, "/f");
        a.status = Status::Pending;
        a.tool = Some("Write".into());
        a.tool_use_id = Some("tu_1".into());
        let first = store.insert(&a).unwrap();
        a.tool_use_id = Some("tu_2".into());
        store.insert(&a).unwrap();
        let found = store
            .find_pending(Some("s"), Some("tu_1"), "Write", Some("/f"))
            .unwrap()
            .unwrap();
        assert_eq!(found.id, first);
        // the same id on another file is not the same call
        assert!(
            store
                .find_pending(Some("s"), Some("tu_1"), "Write", Some("/other"))
                .unwrap()
                .is_none()
        );
        // nor is a different session
        assert!(
            store
                .find_pending(Some("s9"), Some("tu_1"), "Write", Some("/f"))
                .unwrap()
                .is_none()
        );
        // and a row with another id is never adopted
        assert!(
            store
                .find_pending(Some("s"), Some("tu_3"), "Write", Some("/f"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn a_pending_row_older_than_a_day_is_never_paired() {
        let (_d, store) = temp_store();
        for id in [Some("tu_old"), None] {
            let mut a = Action::new("t", "s", Kind::FileWrite, "/f");
            a.status = Status::Pending;
            a.tool = Some("Write".into());
            a.tool_use_id = id.map(str::to_string);
            a.time_ms = now_ms() - PAIRING_MAX_AGE_MS - 60_000;
            store.insert(&a).unwrap();
        }
        // a restored row cannot lend its pre-image to a call, with a call id or without one
        for id in [Some("tu_old"), None, Some("tu_new")] {
            assert!(
                store
                    .find_pending(Some("s"), id, "Write", Some("/f"))
                    .unwrap()
                    .is_none(),
                "{id:?}"
            );
        }
    }

    #[test]
    fn file_cache_needs_the_whole_key() {
        let (_d, store) = temp_store();
        let h = store.blobs.put(b"x").unwrap();
        store.cache_put(key("/p", 42, 100), &h).unwrap();
        assert_eq!(store.cache_get(key("/p", 42, 100)).unwrap(), Some(h));
        assert_eq!(store.cache_get(key("/p", 43, 100)).unwrap(), None);
        // same size and mtime but a newer ctime is a different file version
        assert_eq!(store.cache_get(key("/p", 42, 101)).unwrap(), None);
    }

    #[cfg(unix)]
    #[test]
    fn data_directory_and_ledger_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let (d, store) = temp_store();
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(store.home()), 0o700);
        assert_eq!(mode(&d.path().join("home/blobs")), 0o700);
        assert_eq!(mode(&d.path().join("home/ledger.db")), 0o600);
    }

    /// another handle on the ledger lock, as another process would hold one.
    fn other_handle(home: &Path) -> std::fs::File {
        std::fs::File::options()
            .write(true)
            .open(home.join("locks").join("ledger.lock"))
            .unwrap()
    }

    fn would_block(r: std::result::Result<(), std::fs::TryLockError>) -> bool {
        matches!(r, Err(std::fs::TryLockError::WouldBlock))
    }

    #[test]
    fn the_ledger_hold_steps_down_and_up_on_one_handle() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = Store::open_exclusive(&home).unwrap();
        let other = other_handle(&home);
        assert!(would_block(other.try_lock_shared()), "held alone at first");
        store.share_ledger().unwrap();
        other
            .try_lock_shared()
            .expect("another process can open the ledger once it is shared");
        // while the other process keeps the ledger it cannot be taken alone
        let err = store
            .take_ledger_alone(Duration::from_millis(50))
            .unwrap_err();
        assert!(err.is::<Busy>(), "{err:#}");
        // and the shared hold was taken back, so nobody else can have it alone either
        other.unlock().unwrap();
        assert!(
            would_block(other.try_lock()),
            "the store kept a shared hold"
        );
        store.take_ledger_alone(Duration::from_millis(50)).unwrap();
        assert!(would_block(other.try_lock_shared()), "held alone again");
        drop(store);
        other.try_lock().expect("a dropped store holds nothing");
    }

    #[test]
    fn taking_the_ledger_alone_waits_for_a_holder_that_is_about_to_leave() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = Store::open(&home).unwrap();
        let other = other_handle(&home);
        other.lock_shared().unwrap();
        // a hook that finishes a moment later. Dropping the handle gives its hold up
        let hook = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(100));
            drop(other);
        });
        store.take_ledger_alone(Duration::from_secs(60)).unwrap();
        hook.join().unwrap();
        assert!(would_block(other_handle(&home).try_lock_shared()));
    }

    #[test]
    fn shared_holders_coexist_and_exclusive_is_busy() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let one = Store::open(&home).unwrap();
        let two = Store::open(&home).unwrap();
        // both shared holders can read and write side by side
        one.insert(&Action::new("a", "s", Kind::Command, "one"))
            .unwrap();
        two.insert(&Action::new("a", "s", Kind::Command, "two"))
            .unwrap();
        assert_eq!(one.list(&Filter::default()).unwrap().len(), 2);
        let err = Store::open_exclusive(&home).err().expect("busy");
        assert!(err.is::<Busy>(), "{err:#}");
        drop(one);
        let err = Store::open_exclusive(&home).err().expect("still busy");
        assert!(err.is::<Busy>(), "{err:#}");
        drop(two);
        let alone = Store::open_exclusive(&home).unwrap();
        assert!(would_block(other_handle(&home).try_lock_shared()));
        // a second exclusive open is refused too, never left waiting
        let err = Store::open_exclusive(&home).err().expect("busy");
        assert!(err.is::<Busy>(), "{err:#}");
        drop(alone);
        Store::open_exclusive(&home).unwrap();
    }

    #[test]
    fn a_shared_open_waits_for_an_exclusive_holder() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let alone = Store::open_exclusive(&home).unwrap();
        let released = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let (tx, rx) = std::sync::mpsc::channel();
        let opener = {
            let home = home.clone();
            let released = released.clone();
            std::thread::spawn(move || {
                let store = Store::open(&home).unwrap();
                // the open only returns once the exclusive holder has gone
                tx.send(released.load(std::sync::atomic::Ordering::SeqCst))
                    .unwrap();
                drop(store);
            })
        };
        // the waiting open has not returned while the holder stays
        assert!(
            rx.recv_timeout(Duration::from_millis(300)).is_err(),
            "a shared open went ahead beside an exclusive holder"
        );
        released.store(true, std::sync::atomic::Ordering::SeqCst);
        drop(alone);
        let saw_release = rx.recv_timeout(Duration::from_secs(10)).unwrap();
        assert!(saw_release);
        opener.join().unwrap();
    }

    /// the bytes of a ledger with no connection open, so nothing is still in its WAL.
    fn ledger_bytes(home: &Path) -> Vec<u8> {
        std::fs::read(home.join("ledger.db")).unwrap()
    }

    #[test]
    fn a_newer_schema_is_refused_with_the_file_unchanged() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = Store::open(&home).unwrap();
        store
            .insert(&Action::new("a", "s", Kind::Command, "kept"))
            .unwrap();
        drop(store);
        {
            let c = Connection::open(home.join("ledger.db")).unwrap();
            c.pragma_update(None, "user_version", SCHEMA_VERSION + 1)
                .unwrap();
        }
        let before = ledger_bytes(&home);
        let err = Store::open(&home).err().expect("a newer schema is refused");
        let msg = format!("{err:#}");
        assert!(
            msg.contains(&format!(
                "was written by a newer footprints (schema {}); upgrade to read it",
                SCHEMA_VERSION + 1
            )),
            "{msg}"
        );
        assert_eq!(ledger_bytes(&home), before, "the ledger is not rewritten");
        let c = Connection::open(home.join("ledger.db")).unwrap();
        let v: i64 = c
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION + 1);
        let n: i64 = c
            .query_row("SELECT COUNT(*) FROM actions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
    }

    #[test]
    fn a_version_1_ledger_is_migrated() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        private_dir_all(&home).unwrap();
        {
            // the first schema had no staging column
            let v1 = SCHEMA.replace(",\n        staging TEXT", "");
            assert!(!v1.contains("staging"), "the old table is built without it");
            let c = Connection::open(home.join("ledger.db")).unwrap();
            c.execute_batch(&v1).unwrap();
            c.execute(
                "INSERT INTO actions (time_ms, agent, session, kind, target, reversible, status)
                 VALUES (?1, 'old', 'v1', 'command', 'echo old', 0, 'recorded')",
                params![now_ms()],
            )
            .unwrap();
            c.execute(
                "INSERT INTO file_cache (path, size, mtime_ns, ino, ctime_ns, hash)
                 VALUES ('/p', 1, 2, 3, 4, 'x')",
                [],
            )
            .unwrap();
            c.pragma_update(None, "user_version", 1).unwrap();
        }
        let store = Store::open(&home).unwrap();
        let old = store.list(&Filter::default()).unwrap();
        assert_eq!(old.len(), 1);
        assert_eq!(old[0].target, "echo old");
        assert_eq!(old[0].staging, None);
        let mut a = Action::new("new", "v2", Kind::Command, "echo new");
        a.status = Status::Pending;
        a.staging = Some("/staged".into());
        let id = store.insert(&a).unwrap();
        assert_eq!(
            store.require(id).unwrap().staging.as_deref(),
            Some("/staged")
        );
        let v: i64 = store
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))
            .unwrap();
        assert_eq!(v, SCHEMA_VERSION);
        // the old cache is dropped and rebuilt empty rather than migrated
        let cached: i64 = store
            .conn
            .query_row("SELECT COUNT(*) FROM file_cache", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cached, 0);
        drop(store);
        // and a second open finds nothing left to migrate
        assert_eq!(
            Store::open(&home)
                .unwrap()
                .list(&Filter::default())
                .unwrap()
                .len(),
            2
        );
    }

    fn pending(store: &Store, target: &str, tool_use_id: Option<&str>) -> i64 {
        let mut a = Action::new("t", "s", Kind::FileWrite, target);
        a.status = Status::Pending;
        a.tool = Some("Write".into());
        a.tool_use_id = tool_use_id.map(str::to_string);
        store.insert(&a).unwrap()
    }

    #[test]
    fn find_pending_falls_back_to_a_pre_hook_without_an_id() {
        let (_d, store) = temp_store();
        let bare = pending(&store, "/f", None);
        // a post hook with an id pairs with the pre hook that had none
        let found = store
            .find_pending(Some("s"), Some("tu_late"), "Write", Some("/f"))
            .unwrap()
            .unwrap();
        assert_eq!(found.id, bare);
        // a row with its own id wins over the bare one
        let with_id = pending(&store, "/f", Some("tu_late"));
        let found = store
            .find_pending(Some("s"), Some("tu_late"), "Write", Some("/f"))
            .unwrap()
            .unwrap();
        assert_eq!(found.id, with_id);
        // the fallback still needs the tool and target to agree
        assert!(
            store
                .find_pending(Some("s"), Some("tu_x"), "Edit", Some("/f"))
                .unwrap()
                .is_none()
        );
        assert!(
            store
                .find_pending(Some("s"), Some("tu_x"), "Write", Some("/g"))
                .unwrap()
                .is_none()
        );
        // and a post hook without an id never takes a row that has one
        let (_d2, other) = temp_store();
        pending(&other, "/f", Some("tu_1"));
        assert!(
            other
                .find_pending(Some("s"), None, "Write", Some("/f"))
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn latest_and_newer_for_target_look_at_that_target_only() {
        let (_d, store) = temp_store();
        assert!(store.latest_for_target("/f").unwrap().is_none());
        let first = store
            .insert(&Action::new("a", "s", Kind::FileWrite, "/f"))
            .unwrap();
        let other = store
            .insert(&Action::new("a", "s", Kind::FileWrite, "/g"))
            .unwrap();
        assert_eq!(store.latest_for_target("/f").unwrap().unwrap().id, first);
        assert!(!store.newer_for_target("/f", first).unwrap());
        // any kind of action counts
        let delete = store
            .insert(&Action::new("b", "s2", Kind::FileDelete, "/f"))
            .unwrap();
        assert_eq!(store.latest_for_target("/f").unwrap().unwrap().id, delete);
        assert!(store.newer_for_target("/f", first).unwrap());
        assert!(!store.newer_for_target("/f", delete).unwrap());
        assert!(!store.newer_for_target("/g", other).unwrap());
        assert_eq!(store.latest_for_target("/g").unwrap().unwrap().id, other);
    }

    #[test]
    fn targets_fold_case_only_on_windows() {
        let (_d, store) = temp_store();
        let id = store
            .insert(&Action::new("a", "s", Kind::FileWrite, "C:/Dir/F.txt"))
            .unwrap();
        let p = pending(&store, "C:/Dir/F.txt", Some("tu_1"));
        let latest = store.latest_for_target("c:/dir/f.TXT").unwrap();
        let newer = store.newer_for_target("c:/dir/f.TXT", id).unwrap();
        let paired = store
            .find_pending(Some("s"), Some("tu_1"), "Write", Some("c:/dir/f.TXT"))
            .unwrap();
        if cfg!(windows) {
            assert_eq!(latest.unwrap().id, p);
            assert!(newer);
            let paired = paired.unwrap();
            assert_eq!(paired.id, p);
            // the stored target keeps its own spelling
            assert_eq!(paired.target, "C:/Dir/F.txt");
        } else {
            assert!(latest.is_none());
            assert!(!newer);
            assert!(paired.is_none());
        }
    }

    #[test]
    fn kind_parsing() {
        for k in [
            Kind::FileWrite,
            Kind::FileDelete,
            Kind::FileCreate,
            Kind::Command,
            Kind::Network,
        ] {
            assert_eq!(k.as_str().parse::<Kind>().unwrap(), k);
        }
        assert!("nope".parse::<Kind>().is_err());
    }
}
