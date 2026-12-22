//! `footprints budget`: an automatic size budget for the data folder.
//!
//! the budget lives in `budget.json` in the data folder. Nothing runs on a timer: after a
//! `run`, `recover`, `daemon`, `log`, `show`, `diff` or `undo` that footprints itself
//! completed, [`auto_check`] looks at the file and at most once a day prunes the oldest actions
//! that finished more than 24 hours ago until the folder fits. A `run` counts whatever the
//! exit status of the command it wrapped. Pruned actions go to the Trash as one archive,
//! exactly as with `footprints prune --yes`, so `footprints import` brings them back.
//!
//! the check never changes the exit status of the command that ran it. When another process
//! has the ledger open the check is skipped and tried again an hour later. While it plans and
//! builds its archive it holds the ledger as any command does, so hooks keep recording. It
//! takes the ledger alone only for the final delete, waits at most two seconds for that and
//! skips when it cannot have it. It is not offered over MCP.
//!
//! the budget is read before the data folder is walked, which can take a while, so a check
//! reads it again whenever it has just had the ledger to itself: once before it plans and once
//! in the final step of its prune. It stops when the budget is gone, was set again or has a
//! new import to leave alone.
//!
//! every change to `budget.json` (a check recording its outcome, `budget <size>`, `budget off`
//! and the note an import leaves) holds `locks/budget.lock` from its read to its write, so none
//! of them can undo another. The one rule between the two locks: nothing waits for the ledger
//! lock while it holds the budget lock. Taking the budget lock while holding the ledger lock
//! is safe for that reason, which is what an import does to leave its note before it lets the
//! ledger go.

use crate::output::{format_time, sanitise};
use crate::prune::{self, Disposal, Plan, Selectors, human, trash_word};
use crate::store::{Busy, Store, now_ms};
use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};

/// the file in the data folder that holds the budget and what the last check did.
pub const FILE: &str = "budget.json";

const HOUR_MS: i64 = 60 * 60 * 1000;
const DAY_MS: i64 = 24 * HOUR_MS;

/// a completed check waits this long before the next one.
const CHECK_EVERY_MS: i64 = DAY_MS;

/// a skipped check is tried again sooner, since the reason it was skipped is usually brief.
const RETRY_SKIPPED_MS: i64 = HOUR_MS;

/// only actions that finished longer ago than this are pruned, so an agent's recent work stays
/// undoable whatever the budget.
const FLOOR_MS: i64 = DAY_MS;

/// an import is left alone this long, so restored actions are not pruned straight back out.
const IMPORT_HOLD_MS: i64 = DAY_MS;

/// a pending action younger than this means an agent is in the middle of a tool call.
const PENDING_HOLD_MS: i64 = 10 * 60 * 1000;

/// the lock file in the data folder's `locks` folder that every change to `budget.json` holds.
const LOCK_FILE: &str = "budget.lock";

/// what `budget.json` holds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Budget {
    /// the size the data folder is kept within, in bytes
    pub max_bytes: u64,
    /// when the budget was set, in milliseconds since the epoch
    pub set_ms: i64,
    /// when an archive was last imported while the budget was set
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub import_ms: Option<i64>,
    /// what the last check did
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<Check>,
}

/// how a check ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Done {
    /// the data folder already fitted
    Within,
    /// actions were pruned
    Pruned,
    /// the folder is over the budget but nothing could be pruned; `reason` says why
    Nothing,
    /// the check did not look at the ledger; `reason` says why. Tried again after an hour
    Skipped,
}

/// one check's outcome, as recorded in `budget.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Check {
    pub time_ms: i64,
    pub done: Done,
    pub size_before: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size_after: Option<u64>,
    #[serde(default)]
    pub actions: usize,
    #[serde(default)]
    pub sessions: usize,
    /// the archive's name in the Trash or its full path in `FOOTPRINTS_TRASH_DIR`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub archive: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
}

impl Check {
    fn new(time_ms: i64, done: Done, size_before: u64) -> Check {
        Check {
            time_ms,
            done,
            size_before,
            size_after: None,
            actions: 0,
            sessions: 0,
            archive: None,
            reason: None,
        }
    }

    fn because(mut self, reason: impl Into<String>) -> Check {
        self.reason = Some(reason.into());
        self
    }
}

/// what `footprints budget` was asked to do with its argument.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Setting {
    Off,
    Size(u64),
}

/// `off` or a size as `prune --max-size` reads it. Zero is refused, since it would prune
/// everything older than a day.
pub fn parse_setting(s: &str) -> std::result::Result<Setting, String> {
    if s.trim().eq_ignore_ascii_case("off") {
        return Ok(Setting::Off);
    }
    match prune::parse_size(s)? {
        0 => Err(
            "a budget of 0 would prune every action older than a day; to stop the \
                  automatic check use `footprints budget off`"
                .into(),
        ),
        n => Ok(Setting::Size(n)),
    }
}

fn path(home: &Path) -> PathBuf {
    home.join(FILE)
}

/// the budget. `None` means none is set. A file that cannot be read or parsed is an error,
/// and is left as it is.
pub fn load(home: &Path) -> Result<Option<Budget>> {
    let p = path(home);
    // opened like every other file in the data folder, so one left readable by others (edited
    // by hand or put back from a backup) is narrowed to its owner again
    let read = crate::store::open_private(crate::store::private_options().read(true), &p).and_then(
        |mut f| {
            let mut bytes = Vec::new();
            f.read_to_end(&mut bytes).map(|_| bytes)
        },
    );
    let bytes = match read {
        Ok(b) => b,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e).with_context(|| format!("reading {}", p.display())),
    };
    let b: Budget =
        serde_json::from_slice(&bytes).with_context(|| format!("reading {}", p.display()))?;
    if b.max_bytes == 0 {
        // the command refuses 0 too: it would prune every action older than a day
        return Err(anyhow::anyhow!(
            "max_bytes is 0, which would prune every action older than a day"
        ))
        .with_context(|| format!("reading {}", p.display()));
    }
    Ok(Some(b))
}

/// opens a file to write anew that only the owner can read, whatever the umask. The budget
/// names no secrets, but every file in the data folder is kept private alike, through the
/// same helpers the ledger uses.
pub fn open_private(p: &Path) -> std::io::Result<fs::File> {
    crate::store::open_private(
        crate::store::private_options()
            .write(true)
            .create(true)
            .truncate(true),
        p,
    )
}

/// held from the read of `budget.json` to its write or removal. Dropping it unlocks.
struct BudgetLock {
    _file: fs::File,
}

/// the error for a `locks/budget.lock` that cannot be opened: a folder in its place or a file
/// this account may not write. Its text names the path and the fix, with the path escaped.
#[derive(Debug)]
struct LockUnusable(String);

impl std::fmt::Display for LockUnusable {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for LockUnusable {}

/// opens `locks/budget.lock`, making it when it is not there yet.
fn open_lock(home: &Path) -> Result<fs::File> {
    let dir = home.join("locks");
    crate::store::private_dir(&dir)?;
    let p = dir.join(LOCK_FILE);
    crate::store::open_private(
        crate::store::private_options()
            .create(true)
            .truncate(false)
            .write(true),
        &p,
    )
    .map_err(|e| {
        let file = shown(&p.to_string_lossy());
        let what = if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
            format!(
                "{file} is a folder, not the size budget's lock file, so the budget is neither \
                 checked nor changed. Remove that folder yourself; footprints then makes the \
                 file again"
            )
        } else {
            format!(
                "the size budget's lock file {file} cannot be opened ({}), so the budget is \
                 neither checked nor changed. Remove that file yourself; footprints then makes \
                 it again",
                sanitise(&e.to_string())
            )
        };
        LockUnusable(what).into()
    })
}

/// waits for `locks/budget.lock`. Nothing that holds it ever waits for the ledger lock, so a
/// process may take it while its own store is open. The holders only read and write one small
/// file, so the wait is a few milliseconds.
fn lock_budget(home: &Path) -> Result<BudgetLock> {
    let file = open_lock(home)?;
    file.lock().with_context(|| {
        format!(
            "could not lock {}",
            home.join("locks").join(LOCK_FILE).display()
        )
    })?;
    Ok(BudgetLock { _file: file })
}

/// a lock file that cannot be opened is a refusal for `budget off` and `budget <size>`, which
/// then exit 3 as they do for a `budget.json` that is a folder.
fn lock_is_refusal(e: anyhow::Error) -> anyhow::Error {
    match e.downcast::<LockUnusable>() {
        Ok(l) => crate::undo::Refused(l.0).into(),
        Err(e) => e,
    }
}

/// writes the whole file through a temporary file and a rename, so a reader never sees half
/// of it. The caller holds the budget lock, which also keeps the temporary name to one writer.
fn save(_held: &BudgetLock, home: &Path, b: &Budget) -> Result<()> {
    let p = path(home);
    let tmp = home.join(format!("{FILE}.{}.tmp", std::process::id()));
    let written = (|| -> Result<()> {
        let mut f = open_private(&tmp)?;
        serde_json::to_writer_pretty(&mut f, b)?;
        f.write_all(b"\n")?;
        f.sync_all()?;
        Ok(())
    })()
    .and_then(|()| fs::rename(&tmp, &p).map_err(Into::into));
    if written.is_err() {
        let _ = fs::remove_file(&tmp);
    }
    written.with_context(|| format!("writing {}", p.display()))
}

/// saves a check's outcome, re-reading the file under the budget lock. A budget turned off
/// stays off and a budget just changed keeps its new value. When another check saved its
/// record meanwhile, a prune replaces a record that pruned nothing. Of two prunes, only the
/// one from the check that started later is recorded in `budget.json`; each prune is still
/// reported on the stderr of its own command.
fn record(home: &Path, loaded: &Budget, check: Check) -> Result<bool> {
    let held = lock_budget(home)?;
    let Some(mut now) = load(home)? else {
        return Ok(false);
    };
    if now.max_bytes != loaded.max_bytes || now.set_ms != loaded.set_ms {
        return Ok(false);
    }
    if now.last != loaded.last {
        let keep_theirs = match &now.last {
            Some(l) if l.done == Done::Pruned => {
                check.done != Done::Pruned || l.time_ms >= check.time_ms
            }
            _ => check.done != Done::Pruned,
        };
        if keep_theirs {
            return Ok(false);
        }
    }
    now.last = Some(check);
    save(&held, home, &now)?;
    Ok(true)
}

/// changes the budget file as it is now, read under the budget lock. A file that is gone stays
/// gone. Returns the budget as saved.
fn update(home: &Path, change: impl FnOnce(&mut Budget)) -> Result<Option<Budget>> {
    let held = lock_budget(home)?;
    let Some(mut b) = load(home)? else {
        return Ok(None);
    };
    change(&mut b);
    save(&held, home, &b)?;
    Ok(Some(b))
}

/// refuses to touch a `budget.json` that is a folder, which neither a new budget nor `off` can
/// replace. A link to a folder is only a link, so it is replaced or removed like a file.
fn refuse_folder(home: &Path, fix: &str) -> Result<()> {
    let p = path(home);
    if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
        return Err(crate::undo::Refused(format!(
            "{} is a folder, not a budget file, so it was left alone. {fix}",
            p.display()
        ))
        .into());
    }
    Ok(())
}

/// when an import holds the check back until, if it does at `now`.
fn held_until(b: &Budget, now: i64) -> Option<i64> {
    // an import time in the future comes from a clock that moved, so it holds nothing back
    b.import_ms
        .filter(|t| *t <= now && now < t + IMPORT_HOLD_MS)
        .map(|t| t + IMPORT_HOLD_MS)
}

/// the earliest time the next check can run, ignoring an import hold.
fn next_check_ms(b: &Budget) -> Option<i64> {
    let last = b.last.as_ref()?;
    let wait = if last.done == Done::Skipped {
        RETRY_SKIPPED_MS
    } else {
        CHECK_EVERY_MS
    };
    Some(last.time_ms + wait)
}

fn due(b: &Budget, now: i64) -> bool {
    match (&b.last, next_check_ms(b)) {
        // a last check in the future comes from a clock that moved back, so it counts as due
        (Some(last), Some(next)) => last.time_ms > now || now >= next,
        _ => true,
    }
}

/// text from `budget.json` made safe to print, since the file can be edited by hand.
fn shown(s: &str) -> String {
    sanitise(s).into_owned()
}

/// what a check at this moment would do, worked out without changing anything.
enum Decision {
    Nothing(String),
    Prune(Plan),
}

fn selectors(max_bytes: u64) -> Selectors {
    Selectors {
        older_than_ms: Some(FLOOR_MS),
        max_size: Some(max_bytes),
        ..Default::default()
    }
}

/// where a folder resolves to, through any symlinks, even when it does not exist yet.
fn resolved(p: &Path) -> PathBuf {
    crate::platform::canonical(p).unwrap_or_else(|_| crate::platform::resolve_parent(p))
}

fn decide(store: &Store, max_bytes: u64, disposal: &Disposal) -> Result<Decision> {
    let home = store.home();
    if let Disposal::Folder(dir) = disposal
        && crate::platform::key_starts_with(&resolved(dir), &resolved(home))
    {
        // `prune --yes` would move the archive into the data folder itself, which frees nothing
        return Ok(Decision::Nothing(format!(
            "{} is inside the data folder, so an archive kept there would not make it any \
             smaller. Point it at a folder outside {}",
            prune::TRASH_DIR_VAR,
            home.display()
        )));
    }
    let count: i64 = store
        .conn()
        .query_row("SELECT COUNT(*) FROM actions", [], |r| r.get(0))?;
    if count == 0 {
        return Ok(Decision::Nothing(
            "the ledger has no actions and an empty ledger cannot be made smaller, so set a \
             larger budget or turn it off"
                .into(),
        ));
    }
    let plan = prune::plan(store, &selectors(max_bytes))?;
    if !plan.is_empty() {
        return Ok(Decision::Prune(plan));
    }
    let mut why = "no action finished more than 24 hours ago".to_string();
    if !plan.live_sessions.is_empty() {
        why.push_str(&format!(
            " outside the {} session(s) still being recorded",
            plan.live_sessions.len()
        ));
    }
    if plan.kept_with_command > 0 {
        why.push_str(&format!(
            ". {} older action(s) stay with a command that finished more recently",
            plan.kept_with_command
        ));
    }
    Ok(Decision::Nothing(why))
}

/// why a check stopped: `budget.json` no longer says what the check started from.
#[derive(Debug)]
struct Stopped(&'static str);

impl std::fmt::Display for Stopped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Stopped {}

/// reads `budget.json` again and stops the check with [`Stopped`] when the budget it started
/// from is gone, was set again or has a new import noted. Only asked when the check has just
/// had the ledger to itself. An import leaves its note before it lets the ledger go, so by
/// then every import that restored anything has its note in the file.
fn still_stands(home: &Path, started_from: &Budget) -> Result<()> {
    let Some(now) = load(home)? else {
        return Err(Stopped("the size budget was turned off while the check ran").into());
    };
    if now.max_bytes != started_from.max_bytes || now.set_ms != started_from.set_ms {
        return Err(Stopped("the size budget was set again while the check ran").into());
    }
    // compared, not asked whether it holds the check back at the time the check began: a note
    // left since then is dated after that time
    if now.import_ms != started_from.import_ms {
        return Err(Stopped("an archive was imported while the check ran").into());
    }
    Ok(())
}

/// where a test steps into a check, each time standing in for another process at one moment.
#[doc(hidden)]
#[derive(Default)]
pub struct Seams<'a> {
    /// after the budget was read and the data folder walked, before the ledger is asked for
    pub walked: Option<&'a mut dyn FnMut()>,
    /// once a prune's archive is complete, before the ledger is taken alone
    pub built: Option<&'a mut dyn FnMut()>,
    /// after the check, before its outcome is saved
    pub between: Option<&'a mut dyn FnMut()>,
}

fn step(seam: &mut Option<&mut dyn FnMut()>) {
    if let Some(f) = seam {
        f();
    }
}

/// one check against the budget it started from. It only goes on when no other process has
/// the ledger open. Returns the check and whether it stopped because `budget.json` changed
/// under it. Errors are left to the caller.
fn check_once(
    home: &Path,
    b: &Budget,
    now: i64,
    disposal: &Disposal,
    seams: &mut Seams<'_>,
) -> Result<(Check, bool)> {
    let max_bytes = b.max_bytes;
    let size = prune::data_size(home);
    if size <= max_bytes {
        return Ok((Check::new(now, Done::Within, size), false));
    }
    step(&mut seams.walked);
    let skipped = |why: &str| Check::new(now, Done::Skipped, size).because(why);
    let in_use = || (skipped("ledger in use"), false);
    let store = match prune::open(home) {
        Ok(s) => s,
        Err(e) if e.is::<Busy>() => return Ok(in_use()),
        Err(e) => return Err(e),
    };
    prune::clear_stale_build(&store)?;
    // the budget was read before the folder was walked, so it is read again here. An import
    // that is still running can note itself later: the final step reads the file once more
    // with the ledger held alone, so a late note still stops the prune
    if let Err(e) = still_stands(home, b) {
        return match e.downcast_ref::<Stopped>() {
            Some(s) => Ok((skipped(s.0), true)),
            None => Err(e),
        };
    }
    let young: i64 = store.conn().query_row(
        "SELECT COUNT(*) FROM actions WHERE status = 'pending' AND time_ms >= ?1",
        [now - PENDING_HOLD_MS],
        |r| r.get(0),
    )?;
    if young > 0 {
        return Ok((
            skipped("an agent started an action under 10 minutes ago"),
            false,
        ));
    }
    let plan = match decide(&store, max_bytes, disposal)? {
        Decision::Nothing(why) => {
            return Ok((Check::new(now, Done::Nothing, size).because(why), false));
        }
        Decision::Prune(plan) => plan,
    };
    // an automatic prune must never suggest deleting without an archive
    let advice = prune::PermanentAdvice::Withhold;
    let mut built = || step(&mut seams.built);
    // asked again in the final step: the archive took a while to build and a budget turned
    // off, set again or followed by an import meanwhile calls the prune off
    let mut still_wanted = || still_stands(home, b);
    let pruned = prune::apply_checked(
        &store,
        &plan,
        disposal,
        advice,
        &mut built,
        &mut still_wanted,
    );
    let out = match pruned {
        Ok(out) => out,
        // another process opened the ledger meanwhile and kept it. Nothing was pruned
        Err(e) if e.is::<Busy>() => return Ok(in_use()),
        Err(e) => {
            if let Some(c) = e.downcast_ref::<prune::Changed>() {
                return Ok((skipped(&c.reason()), false));
            }
            return match e.downcast_ref::<Stopped>() {
                Some(s) => Ok((skipped(s.0), true)),
                None => Err(e),
            };
        }
    };
    // measured with the ledger closed, like the size before
    drop(store);
    let after = prune::data_size(home);
    let mut c = Check::new(now, Done::Pruned, size);
    c.size_after = Some(after);
    c.actions = plan.actions.len();
    c.sessions = plan.sessions.len();
    c.archive = match (&out.archive_path, &out.archive_name) {
        (Some(p), _) => Some(p.display().to_string()),
        (None, Some(n)) => Some(n.clone()),
        _ => None,
    };
    if after > max_bytes {
        c.reason = Some(
            "still over the budget, since only actions that finished more than 24 hours ago \
             are pruned"
                .into(),
        );
    }
    Ok((c, false))
}

/// one check that ran: what it did, the budget it ran against and whether its outcome was
/// saved in `budget.json`.
#[derive(Debug, Clone)]
pub struct Ran {
    pub check: Check,
    pub max_bytes: u64,
    pub saved: bool,
    /// a warning to print after the report, when a prune could not be recorded
    pub warning: Option<String>,
}

/// the check behind [`auto_check`], with the time, where archives go and a seam that runs
/// between reading the budget and saving the outcome. Returns the check when its outcome was
/// saved and always when it pruned, so a prune is reported even when the budget was turned
/// off or changed meanwhile. A check that stopped because the budget changed under it is
/// returned as well, saved or not.
#[doc(hidden)]
pub fn check_with(
    home: &Path,
    now: i64,
    disposal: &Disposal,
    between: &mut dyn FnMut(),
) -> Result<Option<Ran>> {
    let seams = Seams {
        between: Some(between),
        ..Default::default()
    };
    check_seamed(home, now, disposal, seams)
}

/// [`check_with`] with every seam a check has.
#[doc(hidden)]
pub fn check_seamed(
    home: &Path,
    now: i64,
    disposal: &Disposal,
    mut seams: Seams<'_>,
) -> Result<Option<Ran>> {
    let Some(b) = load(home)? else {
        return Ok(None);
    };
    if held_until(&b, now).is_some() || !due(&b, now) {
        return Ok(None);
    }
    // opened before anything is pruned. A check that pruned and then could not open the lock
    // to record it would prune again after every later command
    drop(open_lock(home)?);
    let (check, stopped, failed) = match check_once(home, &b, now, disposal, &mut seams) {
        Ok((c, stopped)) => (c, stopped, None),
        // a failed check is recorded as skipped, so it is retried in an hour and does not
        // warn after every command meanwhile
        Err(e) => (
            Check::new(now, Done::Skipped, prune::data_size(home))
                .because(format!("failed: {e:#}")),
            false,
            Some(e),
        ),
    };
    step(&mut seams.between);
    let saved = record(home, &b, check.clone());
    if let Some(e) = failed {
        return Err(e);
    }
    let pruned = check.done == Done::Pruned;
    let (saved, warning) = match saved {
        Ok(s) => (s, None),
        // the prune itself happened, so it is still reported; the save failure is a warning
        Err(e) if pruned => (
            false,
            Some(format!(
                "footprints: warning: could not record the size budget check: {}",
                sanitise(&format!("{e:#}"))
            )),
        ),
        Err(e) => return Err(e),
    };
    Ok((saved || pruned || stopped).then_some(Ran {
        check,
        max_bytes: b.max_bytes,
        saved,
        warning,
    }))
}

/// the line a check prints on stderr, if it has anything to say.
fn report(c: &Check, max_bytes: u64) -> Option<String> {
    let budget = human(max_bytes);
    match c.done {
        Done::Within | Done::Skipped => None,
        Done::Nothing => Some(format!(
            "footprints: size budget {budget}: the data folder is {} but nothing was pruned: {}",
            human(c.size_before),
            shown(c.reason.as_deref().unwrap_or("no reason recorded"))
        )),
        Done::Pruned => {
            let mut s = format!(
                "footprints: size budget {budget}: pruned {} action(s) from {} session(s), oldest \
                 actions first. Data folder {} before, {} now.",
                c.actions,
                c.sessions,
                human(c.size_before),
                c.size_after.map(human).unwrap_or_else(|| "unknown".into())
            );
            if let Some(a) = &c.archive {
                s.push_str(&format!(
                    " The archive {} is in the {}; `footprints import` restores it.",
                    shown(a),
                    if Path::new(a).is_absolute() {
                        "folder named by FOOTPRINTS_TRASH_DIR"
                    } else {
                        trash_word()
                    }
                ));
            }
            if let Some(r) = &c.reason {
                s.push_str(&format!(" Note: {}.", shown(r)));
            }
            Some(s)
        }
    }
}

/// the automatic check run after a command that footprints itself completed, which includes a
/// `run` whose wrapped command failed. With no budget it does nothing. It never fails and
/// never panics: anything that goes wrong is one warning on stderr, so the command's own
/// output and exit status are unchanged.
pub fn auto_check(home: &Path) {
    let lines = auto_check_lines(home, || {
        check_with(home, now_ms(), &Disposal::from_env(false), &mut || {})
    });
    for l in lines {
        eprintln!("{l}");
    }
}

/// the lines [`auto_check`] prints on stderr for a check run by `check`. A panic inside it is
/// caught and becomes one warning.
#[doc(hidden)]
pub fn auto_check_lines(home: &Path, check: impl FnOnce() -> Result<Option<Ran>>) -> Vec<String> {
    // the default hook would print the panic as well as the warning below
    let hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(check));
    std::panic::set_hook(hook);
    let warn = |what: String| {
        format!(
            "footprints: warning: the size budget check failed: {}",
            sanitise(&what)
        )
    };
    match res {
        Ok(Ok(Some(r))) => report(&r.check, r.max_bytes)
            .into_iter()
            .chain(r.warning)
            .collect(),
        Ok(Ok(None)) => Vec::new(),
        Ok(Err(e)) if is_read_error(&e) => vec![unreadable(home, &e)],
        // its own text already names the path and the fix
        Ok(Err(e)) if e.is::<LockUnusable>() => vec![format!("footprints: warning: {e}")],
        Ok(Err(e)) => vec![warn(format!("{e:#}"))],
        Err(_) => vec![warn("internal panic".into())],
    }
}

/// the warning for a budget file that cannot be read.
fn unreadable(home: &Path, e: &anyhow::Error) -> String {
    format!("footprints: warning: {}", unreadable_text(home, e))
}

/// what is wrong with a budget file that cannot be read and the fix that works, naming the file
/// once. A folder can only be removed by hand, since `budget off` and `budget <size>` both
/// refuse to replace one.
fn unreadable_text(home: &Path, e: &anyhow::Error) -> String {
    let p = path(home);
    // the data folder's name is the user's choice and this line is printed as it is after
    // every command, so the path is escaped like any other text
    let file = shown(&p.to_string_lossy());
    if fs::symlink_metadata(&p).is_ok_and(|m| m.is_dir()) {
        return format!(
            "{file} is a folder, not a size budget file, so no budget applies. Remove that \
             folder yourself; `footprints budget <size>` can then set a budget again"
        );
    }
    format!(
        "the size budget in {file} cannot be read ({}). Set it again with `footprints budget \
         <size>` or remove it with `footprints budget off`",
        sanitise(&format!("{:#}", e.root_cause()))
    )
}

/// true when the error came from reading `budget.json` itself.
fn is_read_error(e: &anyhow::Error) -> bool {
    e.chain()
        .next()
        .is_some_and(|m| m.to_string().starts_with("reading ") && m.to_string().contains(FILE))
}

/// called after a successful import with the store the import used. When a budget is set, the
/// check leaves the ledger alone for 24 hours, so the restored actions are not pruned straight
/// back out. One line on stderr says so.
pub fn note_import(store: Store) {
    if let Some(line) = note_import_then(store, now_ms(), &mut || {}) {
        eprintln!("{line}");
    }
}

/// [`note_import`] with the time and a seam that runs once the note is saved, returning the
/// line it would print.
///
/// the note is saved while the import still holds the ledger and the store is only closed
/// afterwards. A check that gets the ledger to itself therefore always finds the note of
/// every import that came before it. Taking the budget lock with the store open is safe,
/// since nothing that holds the budget lock ever waits for the ledger.
#[doc(hidden)]
pub fn note_import_then(store: Store, now: i64, saved: &mut dyn FnMut()) -> Option<String> {
    let home = store.home().to_path_buf();
    let line = note_import_with(&home, now, &mut || {});
    saved();
    drop(store);
    line
}

/// [`note_import`] with the time and a seam between the first read and the update, returning
/// the line it would print.
#[doc(hidden)]
pub fn note_import_with(home: &Path, now: i64, between: &mut dyn FnMut()) -> Option<String> {
    match load(home) {
        Ok(Some(_)) => {}
        Ok(None) => return None,
        Err(e) => return Some(unreadable(home, &e)),
    }
    between();
    // re-read so a budget turned off stays off and a check's record is kept
    let b = match update(home, |b| b.import_ms = Some(now)) {
        Ok(Some(b)) => b,
        Ok(None) => return None,
        Err(e) => {
            return Some(format!(
                "footprints: warning: could not note the import in the size budget: {}",
                sanitise(&format!("{e:#}"))
            ));
        }
    };
    Some(format!(
        "footprints: the size budget of {} is still set. The automatic check can prune these \
         actions again from {}. `footprints budget off` or a larger budget keeps them",
        human(b.max_bytes),
        format_time(now + IMPORT_HOLD_MS)
    ))
}

/// what an empty ledger takes on disk between commands, since the budget can never be smaller
/// than that. Worked out on an in-memory database with the ledger's schema, so nothing is
/// written anywhere; the lock file and the empty blob folder add no bytes.
fn empty_ledger_size() -> Option<u64> {
    let c = rusqlite::Connection::open_in_memory().ok()?;
    c.execute_batch(crate::store::SCHEMA).ok()?;
    let pages: i64 = c.query_row("PRAGMA page_count", [], |r| r.get(0)).ok()?;
    let size: i64 = c.query_row("PRAGMA page_size", [], |r| r.get(0)).ok()?;
    u64::try_from(pages * size).ok()
}

const HOW_IT_RUNS: &str = "The check runs at most once a day, after a run, recover, daemon, log, \
show, diff or undo that footprints itself completed. A run counts whatever the exit status of the \
command it wrapped. The check prunes the oldest actions first and only those that finished more \
than 24 hours ago. It skips while another footprints process has the ledger open.";

/// `footprints budget`, `footprints budget <size>` and `footprints budget off`, as text and as
/// JSON.
pub fn command(home: &Path, setting: Option<Setting>) -> Result<(String, Value)> {
    match setting {
        None => show(home),
        Some(Setting::Off) => {
            // with no data folder there is nothing to remove; nothing is created either
            let removed = home.is_dir() && {
                let _held = lock_budget(home).map_err(lock_is_refusal)?;
                refuse_folder(home, "Remove it yourself to turn the budget off")?;
                let p = path(home);
                match fs::remove_file(&p) {
                    Ok(()) => true,
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
                    Err(e) => {
                        return Err(e).with_context(|| format!("removing {}", p.display()));
                    }
                }
            };
            let text = if removed {
                "Size budget turned off. Nothing will be pruned automatically.\n"
            } else {
                "No size budget was set.\n"
            };
            Ok((text.into(), json!({ "removed": removed })))
        }
        Some(Setting::Size(max_bytes)) => set(home, max_bytes),
    }
}

fn set(home: &Path, max_bytes: u64) -> Result<(String, Value)> {
    // opened shared, which works while an agent is running, to make the data folder and its
    // ledger. It is closed again before the budget lock is taken and before measuring, as the
    // ledger is between commands
    drop(Store::open(home)?);
    let b = {
        let held = lock_budget(home).map_err(lock_is_refusal)?;
        refuse_folder(home, "Remove it yourself, then set the budget again")?;
        let old = load(home).ok().flatten();
        let b = Budget {
            max_bytes,
            set_ms: now_ms(),
            import_ms: old.and_then(|o| o.import_ms),
            last: None,
        };
        save(&held, home, &b)?;
        b
    };
    let size = prune::data_size(home);
    let empty = empty_ledger_size();
    let mut s = format!(
        "Size budget set to {}. The data folder is {}.\n",
        human(max_bytes),
        human(size)
    );
    if let Some(e) = empty.filter(|e| max_bytes < *e) {
        s.push_str(&format!(
            "That is below the {} an empty ledger already takes, so the folder can never fit \
             in it.\n",
            human(e)
        ));
    }
    let next = if size <= max_bytes {
        s.push_str("It fits, so the next check would prune nothing.\n");
        json!({ "prune": false, "reason": "within budget" })
    } else {
        let store = Store::open(home)?;
        let next = match decide(&store, max_bytes, &Disposal::from_env(false)) {
            // the budget is already saved, so a prune that would refuse is what the next
            // check would do and not a reason for this command to fail
            Err(e) => match e.downcast_ref::<crate::undo::Refused>() {
                Some(r) => Decision::Nothing(r.0.trim_end_matches('.').to_string()),
                None => return Err(e),
            },
            Ok(d) => d,
        };
        match next {
            Decision::Nothing(why) => {
                s.push_str(&format!(
                    "The next check would prune nothing: {}.\n",
                    shown(&why)
                ));
                json!({ "prune": false, "reason": why })
            }
            Decision::Prune(p) => {
                s.push_str(&format!(
                    "The next check would prune {} action(s) from {} session(s), oldest actions \
                     first, leaving about {}.\n",
                    p.actions.len(),
                    p.sessions.len(),
                    human(p.size_before.saturating_sub(p.bytes_freed()))
                ));
                json!({
                    "prune": true,
                    "actions": p.actions.len(),
                    "sessions": p.sessions.len(),
                    "size_after_estimate": p.size_before.saturating_sub(p.bytes_freed()),
                })
            }
        }
    };
    s.push_str(&format!(
        "Nothing was pruned now. {HOW_IT_RUNS} Pruned actions go to the {} as one archive that \
         `footprints import` restores.\n",
        trash_word()
    ));
    let v = json!({
        "budget": b,
        "data_size": size,
        "empty_ledger_size": empty,
        "next_check": next,
    });
    Ok((s, v))
}

fn describe(c: &Check) -> String {
    let when = format_time(c.time_ms);
    let reason = c.reason.as_deref().map(shown);
    match c.done {
        Done::Within => format!(
            "{when}, the data folder was {}, within the budget",
            human(c.size_before)
        ),
        Done::Pruned => {
            let mut s = format!(
                "{when}, pruned {} action(s) from {} session(s), oldest actions first ({} before, \
                 {} after)",
                c.actions,
                c.sessions,
                human(c.size_before),
                c.size_after.map(human).unwrap_or_else(|| "unknown".into())
            );
            if let Some(a) = &c.archive {
                s.push_str(&format!(", archived as {}", shown(a)));
            }
            if let Some(r) = reason {
                s.push_str(&format!(". {r}"));
            }
            s
        }
        Done::Nothing => format!(
            "{when}, nothing pruned: {}",
            reason.unwrap_or_else(|| "no reason recorded".into())
        ),
        Done::Skipped => format!(
            "{when}, skipped: {}",
            reason.unwrap_or_else(|| "no reason recorded".into())
        ),
    }
}

fn show(home: &Path) -> Result<(String, Value)> {
    let size = prune::data_size(home);
    let b = load(home).map_err(|e| anyhow::Error::msg(unreadable_text(home, &e)))?;
    let Some(b) = b else {
        return Ok((
            format!(
                "No size budget is set. The data folder is {}. Set one with `footprints budget \
                 2GB`.\n",
                human(size)
            ),
            json!({ "budget": null, "data_size": size }),
        ));
    };
    let now = now_ms();
    let held = held_until(&b, now);
    let next = next_check_ms(&b);
    let mut s = format!(
        "Size budget: {}, set {}.\nData folder: {}{}.\n",
        human(b.max_bytes),
        format_time(b.set_ms),
        human(size),
        if size > b.max_bytes {
            ", over the budget"
        } else {
            ""
        }
    );
    match &b.last {
        Some(c) => s.push_str(&format!("Last check: {}.\n", describe(c))),
        None => s.push_str("Last check: none yet.\n"),
    }
    match (held, next) {
        (Some(h), _) => s.push_str(&format!(
            "Next check: held back until {} after an import.\n",
            format_time(h)
        )),
        (None, Some(n)) if due(&b, now) || n <= now => s.push_str(
            "Next check: after the next run, recover, daemon, log, show, diff or undo.\n",
        ),
        (None, Some(n)) => s.push_str(&format!("Next check: from {}.\n", format_time(n))),
        (None, None) => s.push_str(
            "Next check: after the next run, recover, daemon, log, show, diff or undo.\n",
        ),
    }
    s.push_str(HOW_IT_RUNS);
    s.push('\n');
    let v = json!({
        "budget": b,
        "data_size": size,
        "held_until_ms": held,
        "next_check_ms": if held.is_some() { held } else { next },
    });
    Ok((s, v))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_budget_file_is_created_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        let b = Budget {
            max_bytes: 1000,
            set_ms: 1,
            import_ms: None,
            last: None,
        };
        let held = lock_budget(dir.path()).unwrap();
        save(&held, dir.path(), &b).unwrap();
        drop(held);
        assert_eq!(load(dir.path()).unwrap(), Some(b));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(dir.path().join(FILE))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
            let f = dir.path().join("other");
            drop(open_private(&f).unwrap());
            let mode = fs::metadata(&f).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        // no temporary file is left behind: only the budget, the locks folder and `other`
        assert_eq!(
            fs::read_dir(dir.path()).unwrap().count(),
            if cfg!(unix) { 3 } else { 2 }
        );
    }

    #[test]
    fn the_budget_lock_file_is_owner_only() {
        let dir = tempfile::tempdir().unwrap();
        drop(lock_budget(dir.path()).unwrap());
        let lock = dir.path().join("locks").join(LOCK_FILE);
        assert!(lock.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&lock).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
            let dir_mode = fs::metadata(dir.path().join("locks"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(dir_mode & 0o777, 0o700);
        }
    }

    #[cfg(unix)]
    #[test]
    fn budget_files_left_readable_by_others_are_narrowed_when_opened() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        let loosen = |p: &Path| {
            fs::set_permissions(p, fs::Permissions::from_mode(0o644)).unwrap();
        };
        // a budget written by hand, as an editor under a loose umask leaves it
        let file = home.join(FILE);
        fs::write(&file, br#"{"max_bytes":1000,"set_ms":1}"#).unwrap();
        loosen(&file);
        assert_eq!(load(home).unwrap().unwrap().max_bytes, 1000);
        assert_eq!(mode(&file), 0o600, "reading the budget narrows it");
        // the lock file
        drop(lock_budget(home).unwrap());
        let lock = home.join("locks").join(LOCK_FILE);
        loosen(&lock);
        drop(lock_budget(home).unwrap());
        assert_eq!(mode(&lock), 0o600, "taking the lock narrows its file");
        // a temporary file left behind under this process id, which the next save writes over
        let tmp = home.join(format!("{FILE}.{}.tmp", std::process::id()));
        fs::write(&tmp, "left behind").unwrap();
        loosen(&tmp);
        let held = lock_budget(home).unwrap();
        let b = Budget {
            max_bytes: 5,
            set_ms: 2,
            import_ms: None,
            last: None,
        };
        save(&held, home, &b).unwrap();
        assert_eq!(load(home).unwrap(), Some(b));
        assert_eq!(mode(&file), 0o600, "the file that replaces the budget");
        assert!(!tmp.exists());
    }

    #[test]
    fn settings() {
        assert_eq!(parse_setting("off").unwrap(), Setting::Off);
        assert_eq!(parse_setting("2GB").unwrap(), Setting::Size(2_000_000_000));
        assert!(parse_setting("0").unwrap_err().contains("budget off"));
        assert!(parse_setting("lots").is_err());
    }

    #[test]
    fn when_a_check_is_due() {
        let mut b = Budget {
            max_bytes: 1,
            set_ms: 0,
            import_ms: None,
            last: None,
        };
        let now = 100 * DAY_MS;
        assert!(due(&b, now));
        b.last = Some(Check::new(now - HOUR_MS, Done::Within, 0));
        assert!(!due(&b, now));
        b.last = Some(Check::new(now - DAY_MS, Done::Within, 0));
        assert!(due(&b, now));
        b.last = Some(Check::new(now - HOUR_MS + 1, Done::Skipped, 0));
        assert!(!due(&b, now));
        b.last = Some(Check::new(now - HOUR_MS, Done::Skipped, 0));
        assert!(due(&b, now));
        b.last = Some(Check::new(now + HOUR_MS, Done::Within, 0));
        assert!(due(&b, now), "a check in the future counts as due");
        b.import_ms = Some(now - HOUR_MS);
        assert_eq!(held_until(&b, now), Some(now - HOUR_MS + DAY_MS));
        b.import_ms = Some(now - DAY_MS);
        assert_eq!(held_until(&b, now), None);
        b.import_ms = Some(now + HOUR_MS);
        assert_eq!(held_until(&b, now), None);
    }

    #[test]
    fn the_empty_ledger_size_matches_a_real_one() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        drop(Store::open(&home).unwrap());
        assert_eq!(empty_ledger_size(), Some(prune::data_size(&home)));
    }

    #[test]
    fn shown_escapes_control_characters() {
        assert_eq!(shown("a\x1b[2Jb\nc"), "a\\x1b[2Jb\\nc");
    }

    #[test]
    fn a_trash_failure_never_suggests_permanent_deletion() {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        {
            // one action old enough to prune, in a folder over a budget of 1 KB
            let store = Store::open(&home).unwrap();
            let mut a = crate::store::Action::new(
                "demo",
                "old",
                crate::store::Kind::FileWrite,
                "/demo/old",
            );
            a.time_ms = now_ms() - 3 * DAY_MS;
            a.end_time_ms = Some(a.time_ms);
            a.pre_hash = Some(store.blobs.put(b"before\n").unwrap());
            a.pre_size = Some(7);
            store.insert(&a).unwrap();
        }
        let held = lock_budget(&home).unwrap();
        let b = Budget {
            max_bytes: 1000,
            set_ms: 1,
            import_ms: None,
            last: None,
        };
        save(&held, &home, &b).unwrap();
        drop(held);
        // a unit test has no Trash, so the move fails before the real one is ever touched
        let lines = auto_check_lines(&home, || {
            check_with(&home, now_ms(), &Disposal::Trash, &mut || {})
        });
        assert_eq!(lines.len(), 1, "{lines:?}");
        let warning = &lines[0];
        assert!(
            warning.starts_with(
                "footprints: warning: the size budget check failed: the archive could not be \
                 moved to the"
            ),
            "{warning}"
        );
        assert!(warning.contains("Nothing was pruned"), "{warning}");
        assert!(warning.contains(prune::TRASH_DIR_VAR), "{warning}");
        assert!(!warning.contains("permanent"), "{warning}");
        let last = load(&home).unwrap().unwrap().last.expect("a record");
        assert_eq!(last.done, Done::Skipped);
        let reason = last.reason.expect("a reason");
        assert!(
            reason.starts_with("failed: the archive could not be moved to the"),
            "{reason}"
        );
        assert!(!reason.contains("permanent"), "{reason}");
        // what `footprints budget` then shows carries no such advice either
        let (text, _) = show(&home).unwrap();
        assert!(text.contains("skipped: failed: the archive"), "{text}");
        assert!(!text.contains("permanent"), "{text}");
        // nothing was pruned and no half-built archive is left
        let store = Store::open(&home).unwrap();
        let n: i64 = store
            .conn()
            .query_row("SELECT COUNT(*) FROM actions", [], |r| r.get(0))
            .unwrap();
        assert_eq!(n, 1);
        assert!(!home.join("pruning").exists());
    }
}
