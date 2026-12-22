//! `footprints prune` and `footprints import`: removing old history and bringing it back.
//!
//! a prune changes nothing unless it is confirmed. By default the pruned rows and every blob
//! they refer to are first written as an archive folder laid out like a data directory. That
//! folder is moved to the system Trash. `footprints import` puts an archive back.
//! `FOOTPRINTS_HOME=<archive> footprints log` reads one in place.
//!
//! neither command is offered over MCP: an agent must never be able to erase its own trail.
//!
//! a prune holds the ledger the way every other command does while it plans and builds its
//! archive, so hooks keep recording meanwhile. It holds the ledger alone only for the last
//! step, which checks that the rows it archived are still what the ledger holds and then
//! deletes them. [`apply`] has the order and why each step is where it is.

use crate::blob::MAX_BLOB_BYTES_VAR;
use crate::output::{format_time, sanitise};
use crate::snapshot::Manifest;
use crate::store::{self, Action, Busy, Store, now_ms};
use crate::undo::Refused;
use anyhow::{Context, Result, bail};
use rusqlite::{Connection, OpenFlags, params};
use serde::Serialize;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// when set, archives are moved into this folder instead of the system Trash. Tests use it so
/// the real Trash is never touched. It also gives a machine without a Trash a recoverable option.
pub const TRASH_DIR_VAR: &str = "FOOTPRINTS_TRASH_DIR";

/// a pending action younger than this may still get its post hook, so its session is treated
/// as still being recorded. An older one is a call that was denied or never reported back.
const LIVE_PENDING_MS: i64 = 24 * 60 * 60 * 1000;

/// where an archive is assembled before it is moved out. It sits inside the data directory so
/// the move to the Trash stays on one file system.
const BUILD_DIR: &str = "pruning";

/// the lock file in the data folder's `locks` folder that one prune holds from the start of
/// its archive to its last delete. Two prunes at once would each take the other's build folder
/// for one a killed prune left behind. Hooks never take this lock.
const PRUNE_LOCK: &str = "prune.lock";

/// the sessions shown in the plan before the rest are summarised in one line.
const MAX_SESSION_LINES: usize = 20;

/// which actions to prune. Every selector that is set must match (they combine with AND).
#[derive(Debug, Default, Clone)]
pub struct Selectors {
    pub older_than_ms: Option<i64>,
    pub before_ms: Option<i64>,
    pub session: Option<String>,
    pub agent: Option<String>,
    pub all: bool,
    /// prune the oldest matching sessions until the data directory fits in this many bytes
    pub max_size: Option<u64>,
}

impl Selectors {
    pub fn is_empty(&self) -> bool {
        self.older_than_ms.is_none()
            && self.before_ms.is_none()
            && self.session.is_none()
            && self.agent.is_none()
            && !self.all
            && self.max_size.is_none()
    }
}

/// what happens to the pruned data.
#[derive(Debug, Clone)]
pub enum Disposal {
    /// the archive goes to the system Trash or Recycle Bin
    Trash,
    /// the archive is moved into this folder
    Folder(PathBuf),
    /// no archive is written
    Permanent,
}

impl Disposal {
    /// the system Trash unless `FOOTPRINTS_TRASH_DIR` names a folder.
    pub fn from_env(permanent: bool) -> Disposal {
        if permanent {
            return Disposal::Permanent;
        }
        match std::env::var_os(TRASH_DIR_VAR).filter(|v| !v.is_empty()) {
            Some(d) => Disposal::Folder(PathBuf::from(d)),
            None => Disposal::Trash,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct SessionSummary {
    pub session: String,
    pub agents: Vec<String>,
    pub actions: usize,
    pub first_ms: i64,
    pub last_ms: i64,
}

#[derive(Debug, Clone, Serialize)]
pub struct Plan {
    /// ids of the actions to remove, oldest first
    pub actions: Vec<i64>,
    pub sessions: Vec<SessionSummary>,
    /// blobs that only the pruned actions use, deleted from the store
    pub freed_blobs: Vec<String>,
    /// every stored blob the pruned actions use, copied into the archive
    pub archived_blobs: Vec<String>,
    /// blobs the pruned actions use that stay because a remaining action uses them too
    pub shared_blobs: usize,
    pub blob_bytes: u64,
    /// an estimate: the ledger's share of the pruned rows, reclaimed by VACUUM
    pub ledger_bytes: u64,
    pub size_before: u64,
    pub budget: Option<u64>,
    /// sessions left alone because they are still being recorded
    pub live_sessions: Vec<String>,
    /// matching actions kept because the command they belong to (or a change under it) stays
    pub kept_with_command: usize,
    /// what every manifest the plan read lists, so the last step of a prune need not read
    /// them again while it holds the ledger alone
    #[serde(skip)]
    manifests: Arc<Manifests>,
}

impl Plan {
    pub fn is_empty(&self) -> bool {
        self.actions.is_empty()
    }

    pub fn bytes_freed(&self) -> u64 {
        self.blob_bytes + self.ledger_bytes
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Outcome {
    pub plan: Plan,
    /// false for a dry run
    pub pruned: bool,
    /// `trash`, `folder` or `none`
    pub archive_kept_in: &'static str,
    pub archive_name: Option<String>,
    /// the archive's full path when it was moved into a folder
    pub archive_path: Option<PathBuf>,
    pub size_after: Option<u64>,
    /// set on a dry run when another process has the ledger open, since `--yes` would refuse
    pub busy: bool,
}

/// one row of the ledger as prune sees it, with every blob it refers to.
struct Row {
    id: i64,
    time_ms: i64,
    last_ms: i64,
    agent: String,
    session: String,
    parent_id: Option<i64>,
    live: bool,
    refs: Vec<String>,
    /// the manifest the row names, which is also one of its `refs`
    manifest: Option<String>,
    /// an estimate of the row's share of the ledger file
    bytes: u64,
}

/// the integers, status and record header a row stores beside its text, roughly.
const ROW_OVERHEAD: u64 = 100;

fn load_rows(store: &Store, manifests: &mut Manifests) -> Result<Vec<Row>> {
    let now = now_ms();
    let mut stmt = store.conn().prepare(
        "SELECT id, time_ms, COALESCE(end_time_ms, time_ms), agent, session, parent_id, status,
            staging, pre_hash, post_hash, manifest_hash,
            LENGTH(agent) + LENGTH(session) + LENGTH(target) + COALESCE(LENGTH(intent), 0)
            + COALESCE(LENGTH(note), 0) + COALESCE(LENGTH(cwd), 0) + COALESCE(LENGTH(tool), 0)
            + COALESCE(LENGTH(tool_use_id), 0) + COALESCE(LENGTH(pre_hash), 0)
            + COALESCE(LENGTH(post_hash), 0) + COALESCE(LENGTH(manifest_hash), 0)
            FROM actions ORDER BY id",
    )?;
    let mut rows = Vec::new();
    let mut q = stmt.query([])?;
    while let Some(r) = q.next()? {
        let time_ms: i64 = r.get(1)?;
        let status: String = r.get(6)?;
        let staging: Option<String> = r.get(7)?;
        let mut refs = Vec::new();
        for i in [8, 9] {
            if let Some(h) = r.get::<_, Option<String>>(i)? {
                refs.push(h);
            }
        }
        let manifest: Option<String> = r.get(10)?;
        if let Some(m) = &manifest {
            if let Listing::Files(files) = manifests.read(store, r.get(0)?, m)? {
                refs.extend(files.iter().cloned());
            }
            refs.push(m.clone());
        }
        refs.sort();
        refs.dedup();
        rows.push(Row {
            id: r.get(0)?,
            time_ms,
            last_ms: r.get(2)?,
            agent: r.get(3)?,
            session: r.get(4)?,
            parent_id: r.get(5)?,
            // a killed run can still be recorded by `footprints recover`, however old it is
            live: status == "pending" && (staging.is_some() || time_ms >= now - LIVE_PENDING_MS),
            refs,
            manifest,
            bytes: r.get::<_, i64>(11)?.max(0) as u64 + ROW_OVERHEAD,
        });
    }
    Ok(rows)
}

/// what a shell command's manifest lists, as far as it could be read.
#[derive(Debug, Clone)]
enum Listing {
    /// the file copies it names, which count as in use
    Files(Vec<String>),
    /// the manifest is not in the store. Nothing can be reached through it: no undo, diff or
    /// recover can read a copy it named and an archive of its row could not carry one either
    Missing,
    /// the manifest is in the store but cannot be read: damaged bytes or a layout this version
    /// does not know. It may still name any stored copy. The text says why
    Unreadable(String),
}

/// what each manifest lists, by its hash. A manifest is named by the hash of its bytes, so a
/// listing that was read once is right for as long as the process lives.
#[derive(Debug, Default)]
struct Manifests(HashMap<String, Listing>);

impl Manifests {
    /// what `hash` lists, read once however many rows name it. `id` is a row that names it,
    /// for messages.
    fn read(&mut self, store: &Store, id: i64, hash: &str) -> Result<&Listing> {
        if !self.0.contains_key(hash) {
            self.0
                .insert(hash.to_string(), read_listing(store, id, hash)?);
        }
        Ok(&self.0[hash])
    }

    /// what `hash` lists, without reading it again when the plan already has its file copies.
    /// A manifest the plan found missing or unreadable is read again, since an import or a
    /// repair may have changed that. So is one no row named when the plan was made.
    fn now(&self, store: &Store, id: i64, hash: &str) -> Result<Cow<'_, Listing>> {
        match self.0.get(hash) {
            Some(l @ Listing::Files(_)) => Ok(Cow::Borrowed(l)),
            _ => Ok(Cow::Owned(read_listing(store, id, hash)?)),
        }
    }
}

/// reads what the manifest `hash` lists. One over the blob size cap is an error and never an
/// empty answer: its file copies are in use but cannot be told from the rest, so an archive
/// made without them would lack them and they would stay in the store with nothing left to
/// free them.
fn read_listing(store: &Store, id: i64, hash: &str) -> Result<Listing> {
    if !store.blobs.contains(hash) {
        return Ok(Listing::Missing);
    }
    let bytes = match store.blobs.get(hash) {
        Ok(b) => b,
        Err(e) if crate::blob::over_cap(&e).is_some() => {
            return Err(Refused(format!(
                "action #{id} names a manifest that cannot be read ({}), so the file copies it \
                 lists are not known. Nothing was pruned. Unset {MAX_BLOB_BYTES_VAR} or raise \
                 it, then run the command again",
                sanitise(&format!("{e:#}"))
            ))
            .into());
        }
        Err(e) => return Ok(Listing::Unreadable(format!("{e:#}"))),
    };
    Ok(match serde_json::from_slice::<Manifest>(&bytes) {
        Ok(m) => Listing::Files(m.files.into_values().filter_map(|e| e.hash).collect()),
        // the reason is fixed text: the parser's own message can quote the manifest
        Err(_) => {
            Listing::Unreadable("it is not a manifest this version of footprints can read".into())
        }
    })
}

/// the refusal for a prune that would delete stored copies while an action that stays names a
/// manifest nobody can read. That action may still need any of them.
fn unreadable_refusal(id: i64, why: &str) -> anyhow::Error {
    Refused(format!(
        "action #{id} stays and names a manifest that cannot be read ({}), so the stored file \
         copies it still needs cannot be told from the ones this prune would delete. Nothing was \
         pruned. Prune that action's session as well (`footprints show {id}` names it) or \
         restore the manifest, then run the command again",
        sanitise(why)
    ))
    .into()
}

fn matches(r: &Row, sel: &Selectors, now: i64) -> bool {
    sel.older_than_ms.is_none_or(|d| r.last_ms < now - d)
        && sel.before_ms.is_none_or(|t| r.last_ms < t)
        && sel.session.as_ref().is_none_or(|s| &r.session == s)
        && sel.agent.as_ref().is_none_or(|a| &r.agent == a)
}

/// works out what a prune would remove without changing anything.
pub fn plan(store: &Store, sel: &Selectors) -> Result<Plan> {
    if sel.is_empty() {
        return Err(Refused(
            "choose what to prune: --older-than, --before, --session, --agent, --max-size or --all"
                .into(),
        )
        .into());
    }
    let now = now_ms();
    let mut manifests = Manifests::default();
    let rows = load_rows(store, &mut manifests)?;
    let live_sessions: BTreeSet<String> = rows
        .iter()
        .filter(|r| r.live)
        .map(|r| r.session.clone())
        .collect();
    let mut candidate: HashSet<i64> = rows
        .iter()
        .filter(|r| matches(r, sel, now) && !live_sessions.contains(&r.session))
        .map(|r| r.id)
        .collect();
    let matched_live = rows
        .iter()
        .filter(|r| matches(r, sel, now) && live_sessions.contains(&r.session))
        .map(|r| r.session.clone())
        .collect::<BTreeSet<_>>();
    // a command and the file changes recorded under it go together, so an undo or a diff never
    // meets half a command
    let family = |r: &Row| r.parent_id.unwrap_or(r.id);
    let mut whole: HashMap<i64, bool> = HashMap::new();
    for r in &rows {
        let e = whole.entry(family(r)).or_insert(true);
        *e &= candidate.contains(&r.id);
    }
    let family_of: HashMap<i64, i64> = rows.iter().map(|r| (r.id, family(r))).collect();
    let before = candidate.len();
    candidate.retain(|id| {
        family_of
            .get(id)
            .and_then(|f| whole.get(f))
            .copied()
            .unwrap_or(false)
    });
    let kept_with_command = before - candidate.len();

    let mut users: HashMap<&str, usize> = HashMap::new();
    for r in &rows {
        for h in &r.refs {
            *users.entry(h.as_str()).or_default() += 1;
        }
    }
    let size_before = data_size(store.home());

    // sessions oldest first, so a size budget gives up the oldest history first
    let mut by_session: BTreeMap<String, Vec<&Row>> = BTreeMap::new();
    for r in rows.iter().filter(|r| candidate.contains(&r.id)) {
        by_session.entry(r.session.clone()).or_default().push(r);
    }
    let mut order: Vec<(String, Vec<&Row>)> = by_session.into_iter().collect();
    order.sort_by_key(|(_, rs)| rs.iter().map(|r| r.time_ms).min().unwrap_or(0));

    let mut chosen: Vec<&Row> = Vec::new();
    let mut sessions = Vec::new();
    let mut freed: BTreeSet<String> = BTreeSet::new();
    let mut blob_bytes = 0u64;
    let mut ledger_bytes = 0u64;
    for (session, rs) in order {
        if let Some(budget) = sel.max_size {
            let projected = size_before.saturating_sub(blob_bytes + ledger_bytes);
            if projected <= budget {
                break;
            }
        }
        for r in &rs {
            for h in &r.refs {
                let n = users.get_mut(h.as_str()).expect("counted above");
                *n -= 1;
                if *n == 0
                    && let Some(len) = store.blobs.stored_size(h)
                {
                    freed.insert(h.clone());
                    blob_bytes += len;
                }
            }
        }
        let mut agents: Vec<String> = rs.iter().map(|r| r.agent.clone()).collect();
        agents.sort();
        agents.dedup();
        sessions.push(SessionSummary {
            session,
            agents,
            actions: rs.len(),
            first_ms: rs.iter().map(|r| r.time_ms).min().unwrap_or(0),
            last_ms: rs.iter().map(|r| r.last_ms).max().unwrap_or(0),
        });
        ledger_bytes += rs.iter().map(|r| r.bytes).sum::<u64>();
        chosen.extend(rs);
    }
    let archived: BTreeSet<String> = chosen
        .iter()
        .flat_map(|r| r.refs.iter())
        .filter(|h| store.blobs.contains(h))
        .cloned()
        .collect();
    let mut actions: Vec<i64> = chosen.iter().map(|r| r.id).collect();
    actions.sort_unstable();
    if !freed.is_empty() {
        // an action that stays may still need any stored copy when its manifest is there but
        // cannot be read, so no copy is deleted while it stays. With nothing to delete there
        // is nothing it could lose and the prune goes ahead
        let pruned: HashSet<i64> = actions.iter().copied().collect();
        for r in rows.iter().filter(|r| !pruned.contains(&r.id)) {
            if let Some(m) = &r.manifest
                && let Some(Listing::Unreadable(why)) = manifests.0.get(m)
            {
                return Err(unreadable_refusal(r.id, why));
            }
        }
    }
    Ok(Plan {
        shared_blobs: archived.len() - freed.len(),
        actions,
        sessions,
        freed_blobs: freed.into_iter().collect(),
        archived_blobs: archived.into_iter().collect(),
        blob_bytes,
        ledger_bytes,
        size_before,
        budget: sel.max_size,
        live_sessions: matched_live.into_iter().collect(),
        kept_with_command,
        manifests: Arc::new(manifests),
    })
}

/// opens the ledger for a prune or for a dry run of one. Fails with [`Busy`] when any other
/// process has it open, as `footprints prune --yes` always has. The hold is then stepped down
/// to the shared one every other command takes, so hooks record as usual while the plan is
/// made and the archive is built.
pub fn open(home: &Path) -> Result<Store> {
    let store = Store::open_exclusive(home)?;
    store.share_ledger()?;
    Ok(store)
}

/// `footprints prune --yes` from start to finish: opens the ledger, plans and prunes. Fails
/// with [`Busy`] when the ledger is in use at the start or stays in use at the final step and
/// with [`Changed`] when a planned row changed meanwhile. Nothing is pruned in either case.
pub fn run(home: &Path, sel: &Selectors, disposal: &Disposal) -> Result<Outcome> {
    run_paused(home, sel, disposal, &mut || {})
}

/// [`run`] with the seam of [`apply_paused`].
#[doc(hidden)]
pub fn run_paused(
    home: &Path,
    sel: &Selectors,
    disposal: &Disposal,
    built: &mut dyn FnMut(),
) -> Result<Outcome> {
    let store = open(home)?;
    clear_stale_build(&store)?;
    let plan = plan(&store, sel)?;
    apply_paused(&store, &plan, disposal, PermanentAdvice::Offer, built)
}

/// removes the build folder a killed prune left behind. [`apply_checked`] removes it too, but
/// only with something to prune, which a prune or a budget check that finds nothing never has.
/// It runs before the plan and only under prune.lock: a prune at work holds that lock and
/// owns the folder, so the folder is then left to it. A prune deletes rows only after its
/// archive has left the folder, so a stale one only holds copies of rows still in the
/// ledger.
pub(crate) fn clear_stale_build(store: &Store) -> Result<()> {
    let build_root = store.home().join(BUILD_DIR);
    if !build_root.exists() {
        return Ok(());
    }
    let lock = store.home().join("locks").join(PRUNE_LOCK);
    let Some(_one_prune) = crate::run::DirLock::try_take(&lock)? else {
        return Ok(());
    };
    fs::remove_dir_all(&build_root).with_context(|| format!("removing {}", build_root.display()))
}

/// carries out a plan in two parts, so other processes are kept out only for the short second
/// one.
///
/// the first part runs with the ledger held shared, the way every other command holds it. The
/// planned rows are copied into the archive with every stored blob they name. An archive
/// bound for a folder is put in place as well, since that can be a slow copy to another file
/// system. Hooks, runs and undos carry on meanwhile.
///
/// the second part holds the ledger alone. It waits a moment for a hook that happens to hold
/// it and gives up with [`Busy`] when the ledger stays in use. The shared hold is given up
/// before the exclusive one is taken, so the ledger can change in between. The second part
/// therefore trusts nothing that was worked out before it, in this order:
/// - every planned row must still be in the ledger exactly as the archive holds it, in every
///   column. Otherwise it stops with [`Changed`].
/// - the blobs to delete are worked out afresh: those in the archive that no remaining row
///   names, counting rows recorded or changed since the plan with the files their manifests
///   list. A hook that stored the same bytes as a planned blob meanwhile keeps that blob.
///   This comes before the Trash because it can still refuse (a manifest it cannot read).
/// - an archive bound for the Trash is moved there. Nothing can take it back out, so this
///   waits until nothing is left that can refuse.
/// - the rows, the `file_cache` entries and then the blob files are deleted and the ledger is
///   vacuumed. The blob files go only after the rows that named them are gone.
///
/// nothing is deleted unless a complete archive is in its final place. When the second part
/// cannot go ahead nothing is deleted and no archive is left. One already put in a folder
/// only holds copies, so it is removed again. So is the build folder.
///
/// the store may come from [`open`] or from [`Store::open_exclusive`], which is stepped down
/// here. It holds the ledger shared again when this returns.
///
/// when the archive cannot be moved to the Trash the refusal ends with advice to run again
/// with `--permanent`, which suits `footprints prune`. Callers that must never steer anyone
/// to permanent deletion use [`apply_with_advice`].
pub fn apply(store: &Store, plan: &Plan, disposal: &Disposal) -> Result<Outcome> {
    apply_with_advice(store, plan, disposal, PermanentAdvice::Offer)
}

/// whether a refusal to move an archive to the Trash mentions `--permanent`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PermanentAdvice {
    /// the advice `footprints prune` gives a person at the terminal
    Offer,
    /// for automatic pruning, which must never suggest deleting without an archive
    Withhold,
}

/// [`apply`] with the choice of whether a Trash failure suggests `--permanent`.
pub fn apply_with_advice(
    store: &Store,
    plan: &Plan,
    disposal: &Disposal,
    advice: PermanentAdvice,
) -> Result<Outcome> {
    apply_paused(store, plan, disposal, advice, &mut || {})
}

/// the error for a prune that stopped because a row it planned to remove changed or went
/// missing between the two parts of [`apply`]. Nothing was pruned.
#[derive(Debug)]
pub struct Changed {
    during: &'static str,
}

impl Changed {
    fn new(disposal: &Disposal) -> Changed {
        Changed {
            during: match disposal {
                Disposal::Permanent => "the prune was being prepared",
                _ => "the archive was being built",
            },
        }
    }

    /// what happened, without the advice the command line adds.
    pub fn reason(&self) -> String {
        format!("the ledger changed while {}", self.during)
    }
}

impl std::fmt::Display for Changed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "{}, so nothing was pruned. Run the command again",
            self.reason()
        )
    }
}

impl std::error::Error for Changed {}

/// what the first part of a prune hands to the second and to the tidying up after both.
#[derive(Default)]
struct Job {
    name: Option<String>,
    /// the finished archive in the build folder, still to be moved to the Trash
    built: Option<PathBuf>,
    /// the finished archive in the folder it was bound for
    placed: Option<PathBuf>,
    /// set once the rows are gone. From then on the archive is the only copy and must stay
    deleted: bool,
}

/// [`apply_with_advice`] with a seam: `built` runs once the archive is complete and before the
/// ledger is taken alone, where tests stand in for other processes.
#[doc(hidden)]
pub fn apply_paused(
    store: &Store,
    plan: &Plan,
    disposal: &Disposal,
    advice: PermanentAdvice,
    built: &mut dyn FnMut(),
) -> Result<Outcome> {
    apply_checked(store, plan, disposal, advice, built, &mut || Ok(()))
}

/// [`apply_paused`] for a caller that may still call the prune off. `still_wanted` runs first
/// thing once the ledger is held alone, before anything is moved to the Trash or deleted. An
/// error from it stops the prune like any other reason the second part cannot go ahead:
/// nothing is deleted and no archive is left. The automatic check asks its budget file there,
/// since no other process can be half way through an import by then.
#[doc(hidden)]
pub fn apply_checked(
    store: &Store,
    plan: &Plan,
    disposal: &Disposal,
    advice: PermanentAdvice,
    built: &mut dyn FnMut(),
    still_wanted: &mut dyn FnMut() -> Result<()>,
) -> Result<Outcome> {
    let mut out = Outcome {
        plan: plan.clone(),
        pruned: false,
        archive_kept_in: "none",
        archive_name: None,
        archive_path: None,
        size_after: None,
        busy: false,
    };
    if plan.is_empty() {
        return Ok(out);
    }
    let lock = store.home().join("locks").join(PRUNE_LOCK);
    let Some(_one_prune) = crate::run::DirLock::try_take(&lock)? else {
        return Err(Busy.into());
    };
    store.share_ledger()?;
    let build_root = store.home().join(BUILD_DIR);
    if build_root.exists() {
        // an earlier prune stopped before moving its archive out, so it also stopped before
        // deleting anything: this folder only holds copies of rows still in the ledger. It
        // cannot belong to a prune still at work, since this one holds the prune lock
        fs::remove_dir_all(&build_root)
            .with_context(|| format!("removing {}", build_root.display()))?;
    }
    let mut job = Job::default();
    let done = build(store, plan, disposal, &build_root, &mut job).and_then(|named| {
        built();
        store.take_ledger_alone(store::ALONE_WAIT)?;
        still_wanted()?;
        finish(store, plan, disposal, advice, &named, &mut job, &mut out)
    });
    // whichever way it went, nothing from here on needs the ledger alone: the rest tidies up
    // and measures, which no other process should have to wait for
    let _ = store.share_ledger();
    let _ = store.conn().execute_batch(
        "DROP TABLE IF EXISTS temp.prune_ids; DROP TABLE IF EXISTS temp.prune_rows;",
    );
    if !job.deleted
        && let Some(dest) = &job.placed
    {
        // the rows are all still in the ledger, so this archive is only a copy of them
        let _ = fs::remove_dir_all(dest);
    }
    let _ = fs::remove_dir_all(&build_root);
    done?;
    if let Some(name) = job.name {
        out.archive_kept_in = match disposal {
            Disposal::Folder(_) => "folder",
            _ => "trash",
        };
        out.archive_path = job.placed;
        out.archive_name = Some(name);
    }
    out.pruned = true;
    out.size_after = Some(data_size(store.home()));
    Ok(out)
}

/// the first part of [`apply`], with the ledger held shared: copies the planned rows and every
/// stored blob they name into the archive and puts a folder archive in place. Returns the
/// blobs. With no archive to write it only remembers the rows.
fn build(
    store: &Store,
    plan: &Plan,
    disposal: &Disposal,
    build_root: &Path,
    job: &mut Job,
) -> Result<BTreeSet<String>> {
    stage_ids(store, plan)?;
    if matches!(disposal, Disposal::Permanent) {
        remember_rows(
            store,
            "main.actions WHERE id IN (SELECT id FROM temp.prune_ids)",
        )?;
        let kept: i64 =
            store
                .conn()
                .query_row("SELECT COUNT(*) FROM temp.prune_rows", [], |r| r.get(0))?;
        if kept != plan.actions.len() as i64 {
            return Err(Changed::new(disposal).into());
        }
        return named_blobs(store, &plan.manifests);
    }
    store::private_dir(build_root)?;
    let name = archive_name(disposal, build_root);
    let dir = build_root.join(&name);
    job.name = Some(name);
    archive_rows(store, plan, disposal, &dir)?;
    let named = named_blobs(store, &plan.manifests)?;
    archive_blobs(store, &named, &dir)?;
    match disposal {
        Disposal::Folder(target) => job.placed = Some(place(&dir, target)?),
        _ => job.built = Some(dir),
    }
    Ok(named)
}

/// the second part of [`apply`], with the ledger held alone.
fn finish(
    store: &Store,
    plan: &Plan,
    disposal: &Disposal,
    advice: PermanentAdvice,
    named: &BTreeSet<String>,
    job: &mut Job,
    out: &mut Outcome,
) -> Result<()> {
    if !rows_as_remembered(store, plan.actions.len())? || kept_child(store)? {
        return Err(Changed::new(disposal).into());
    }
    let freed = unused_now(store, named, &plan.manifests)?;
    if let Some(dir) = &job.built {
        move_to_trash(dir, advice)?;
    }
    let blob_bytes: u64 = freed
        .iter()
        .filter_map(|h| store.blobs.stored_size(h))
        .sum();
    store.batch(|s| {
        s.conn()
            .execute_batch("DELETE FROM actions WHERE id IN (SELECT id FROM temp.prune_ids)")?;
        let mut del = s.conn().prepare("DELETE FROM file_cache WHERE hash = ?1")?;
        for h in &freed {
            del.execute(params![h])?;
        }
        Ok(())
    })?;
    job.deleted = true;
    for h in &freed {
        let p = store.blobs.path_for(h)?;
        if let Err(e) = fs::remove_file(&p)
            && e.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!(
                "footprints: warning: could not remove {}: {}",
                sanitise(&p.to_string_lossy()),
                sanitise(&e.to_string())
            );
        }
    }
    store.conn().execute_batch(
        "DROP TABLE IF EXISTS temp.prune_ids; DROP TABLE IF EXISTS temp.prune_rows; VACUUM;",
    )?;
    // VACUUM in WAL mode writes through the log, so the log is folded back and truncated to
    // give the space back to the disk straight away
    store
        .conn()
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
    // the outcome reports what was done, which differs from the plan when a remaining row
    // came to name a planned blob meanwhile
    out.plan.shared_blobs = named.len() - freed.len();
    out.plan.blob_bytes = blob_bytes;
    out.plan.archived_blobs = named.iter().cloned().collect();
    out.plan.freed_blobs = freed;
    Ok(())
}

fn stage_ids(store: &Store, plan: &Plan) -> Result<()> {
    store.conn().execute_batch(
        "CREATE TEMP TABLE IF NOT EXISTS prune_ids (id INTEGER PRIMARY KEY);
         DELETE FROM temp.prune_ids;",
    )?;
    // a plain transaction: it only ever writes the temporary database, so a hook writing to
    // the ledger meanwhile is not kept waiting behind it
    let tx = store.conn().unchecked_transaction()?;
    {
        let mut ins = tx.prepare("INSERT INTO temp.prune_ids (id) VALUES (?1)")?;
        for id in &plan.actions {
            ins.execute(params![id])?;
        }
    }
    tx.commit()?;
    Ok(())
}

/// keeps the rows a prune is about to remove in `temp.prune_rows`, read from `from`. The final
/// step holds the ledger against this copy.
fn remember_rows(store: &Store, from: &str) -> Result<()> {
    let cols = store::COLUMNS;
    store.conn().execute_batch(&format!(
        "DROP TABLE IF EXISTS temp.prune_rows;
         CREATE TEMP TABLE prune_rows AS SELECT {cols} FROM {from};"
    ))?;
    Ok(())
}

/// true when there are as many remembered rows as were planned and each is still in the
/// ledger with the same value in every column.
fn rows_as_remembered(store: &Store, planned: usize) -> Result<bool> {
    let same: Vec<String> = store::COLUMNS
        .split(',')
        .map(|c| format!("m.{0} IS a.{0}", c.trim()))
        .collect();
    let (kept, matching): (i64, i64) = store.conn().query_row(
        &format!(
            "SELECT (SELECT COUNT(*) FROM temp.prune_rows),
                (SELECT COUNT(*) FROM main.actions m JOIN temp.prune_rows a ON a.id = m.id
                 WHERE {})",
            same.join(" AND ")
        ),
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )?;
    Ok(kept == planned as i64 && matching == planned as i64)
}

/// true when a row that stays names a planned row as its command. Nothing records such a row
/// under a command that is old enough to prune, but deleting the command would then fail
/// after its archive had gone to the Trash.
fn kept_child(store: &Store) -> Result<bool> {
    Ok(store.conn().query_row(
        "SELECT EXISTS (SELECT 1 FROM main.actions
            WHERE parent_id IN (SELECT id FROM temp.prune_ids)
            AND id NOT IN (SELECT id FROM temp.prune_ids))",
        [],
        |r| r.get(0),
    )?)
}

/// every stored blob the remembered rows name: their own images and manifests plus the file
/// copies those manifests list. Read from the rows as they were copied, so the archive holds
/// what its own rows name even when one changed after the plan.
fn named_blobs(store: &Store, known: &Manifests) -> Result<BTreeSet<String>> {
    let mut named: BTreeSet<String> = BTreeSet::new();
    let mut listed: HashSet<String> = HashSet::new();
    let mut stmt = store
        .conn()
        .prepare("SELECT id, pre_hash, post_hash, manifest_hash FROM temp.prune_rows")?;
    let mut q = stmt.query([])?;
    while let Some(r) = q.next()? {
        for i in [1, 2] {
            if let Some(h) = r.get::<_, Option<String>>(i)? {
                named.insert(h);
            }
        }
        let Some(m) = r.get::<_, Option<String>>(3)? else {
            continue;
        };
        if listed.insert(m.clone())
            && let Listing::Files(files) = &*known.now(store, r.get(0)?, &m)?
        {
            named.extend(files.iter().cloned());
        }
        named.insert(m);
    }
    named.retain(|h| store.blobs.contains(h));
    Ok(named)
}

/// the blobs in the archive that no remaining row names now, which are the ones to delete.
/// Worked out with the ledger held alone, so every row another process recorded or changed
/// while the archive was built is counted, with the files its manifest lists.
///
/// what the plan read is reused, so this reads a manifest only for a row that came or changed
/// since. An action that stays and names a manifest nobody can read refuses the prune, as in
/// [`plan`], unless there is nothing to delete.
fn unused_now(store: &Store, named: &BTreeSet<String>, known: &Manifests) -> Result<Vec<String>> {
    let mut unused: BTreeSet<&str> = named.iter().map(String::as_str).collect();
    let mut unreadable: Option<(i64, String)> = None;
    let mut listed: HashSet<String> = HashSet::new();
    let mut stmt = store.conn().prepare(
        "SELECT id, pre_hash, post_hash, manifest_hash FROM main.actions
         WHERE id NOT IN (SELECT id FROM temp.prune_ids)",
    )?;
    let mut q = stmt.query([])?;
    while !unused.is_empty()
        && let Some(r) = q.next()?
    {
        for i in [1, 2] {
            if let Some(h) = r.get::<_, Option<String>>(i)? {
                unused.remove(h.as_str());
            }
        }
        let Some(m) = r.get::<_, Option<String>>(3)? else {
            continue;
        };
        unused.remove(m.as_str());
        if !listed.insert(m.clone()) {
            continue;
        }
        let id: i64 = r.get(0)?;
        match &*known.now(store, id, &m)? {
            Listing::Files(files) => {
                for h in files {
                    unused.remove(h.as_str());
                }
            }
            Listing::Missing => {}
            Listing::Unreadable(why) => {
                unreadable.get_or_insert((id, why.clone()));
            }
        }
    }
    if !unused.is_empty()
        && let Some((id, why)) = unreadable
    {
        return Err(unreadable_refusal(id, &why));
    }
    Ok(unused.into_iter().map(str::to_string).collect())
}

const ARCHIVE_README: &str = "This folder holds actions removed from a Footprints ledger by \
`footprints prune`, with every stored file copy they refer to.

It is laid out like a Footprints data directory:
  ledger.db  the pruned rows, with their original ids
  blobs/     the file copies, compressed with zstd and named by their BLAKE3 hash

To put the actions back into the ledger:
  footprints import <path to this folder>

To read it without restoring (macOS and Linux):
  FOOTPRINTS_HOME=<path to this folder> footprints log --all

The copies may include secrets from files an agent touched, so keep this folder private.
";

/// writes the archive's ledger: the planned rows as they are now, copied in one statement so
/// they are all seen at one moment. They are then read back out of the archive into
/// `temp.prune_rows`. The final step compares the ledger with that, which is what the archive
/// really holds and not what the plan expected it to hold.
fn archive_rows(store: &Store, plan: &Plan, disposal: &Disposal, dir: &Path) -> Result<()> {
    store::private_dir(dir)?;
    let db = dir.join("ledger.db");
    store::private_database(&db)?;
    {
        let c = Connection::open(&db)?;
        c.execute_batch(store::SCHEMA)?;
        c.pragma_update(None, "user_version", store::SCHEMA_VERSION)?;
    }
    let cols = store::COLUMNS;
    store.conn().execute(
        "ATTACH DATABASE ?1 AS archive",
        params![db.to_string_lossy()],
    )?;
    let copied = store
        .conn()
        .execute(
            &format!(
                "INSERT INTO archive.actions ({cols}) SELECT {cols} FROM main.actions
                 WHERE id IN (SELECT id FROM temp.prune_ids) ORDER BY id"
            ),
            [],
        )
        .map_err(anyhow::Error::from)
        .and_then(|n| remember_rows(store, "archive.actions").map(|()| n));
    let detached = store.conn().execute_batch("DETACH DATABASE archive");
    let copied = copied?;
    detached?;
    if copied != plan.actions.len() {
        // a planned row was deleted between the plan and the copy
        return Err(Changed::new(disposal).into());
    }
    Ok(())
}

/// copies every blob the archived rows name into the archive and adds the note on how to use
/// it. The blobs are copied as stored, so their contents are never read here.
fn archive_blobs(store: &Store, named: &BTreeSet<String>, dir: &Path) -> Result<()> {
    let blobs = dir.join("blobs");
    store::private_dir(&blobs)?;
    for h in named {
        let from = store.blobs.path_for(h)?;
        let shard = blobs.join(&h[..2]);
        if !shard.exists() {
            store::private_dir_all(&shard)?;
        }
        let to = shard.join(&h[2..]);
        copy_private(&from, &to).with_context(|| format!("copying blob {h} into the archive"))?;
    }
    store::write_private(&dir.join("README.txt"), ARCHIVE_README.as_bytes())?;
    Ok(())
}

/// copies a file into a new file created with mode 0600, whatever the source's mode.
fn copy_private(from: &Path, to: &Path) -> std::io::Result<()> {
    let mut src = fs::File::open(from)?;
    let mut dst = store::private_options()
        .write(true)
        .create_new(true)
        .open(to)?;
    std::io::copy(&mut src, &mut dst)?;
    Ok(())
}

/// `footprints-pruned-<date>-<n>` with the lowest `n` not already used where the archive goes.
fn archive_name(disposal: &Disposal, build_root: &Path) -> String {
    let date = chrono::Local::now().format("%Y-%m-%d");
    let places: Vec<PathBuf> = match disposal {
        Disposal::Folder(d) => vec![d.clone()],
        _ => system_trash_dirs(),
    };
    (1..)
        .map(|n| format!("footprints-pruned-{date}-{n}"))
        .find(|name| {
            !build_root.join(name).exists() && places.iter().all(|p| !p.join(name).exists())
        })
        .expect("an unused name exists")
}

/// the user's own Trash folders where they can be seen, only to avoid reusing a name. The
/// Recycle Bin keeps its own names, so nothing is checked on Windows.
fn system_trash_dirs() -> Vec<PathBuf> {
    let Some(home) = crate::platform::home_dir() else {
        return Vec::new();
    };
    if cfg!(target_os = "macos") {
        vec![home.join(".Trash")]
    } else if cfg!(windows) {
        Vec::new()
    } else {
        let data = std::env::var_os("XDG_DATA_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".local/share"));
        vec![data.join("Trash/files")]
    }
}

/// puts a finished archive into the folder archives are kept in and returns where it is. On
/// one file system that is a rename. Otherwise the archive is copied into a folder made for
/// it there, so nothing that was already in place is written into or removed. A copy that
/// fails half way is removed again.
fn place(dir: &Path, target: &Path) -> Result<PathBuf> {
    fs::create_dir_all(target).with_context(|| format!("creating {}", target.display()))?;
    let dest = target.join(dir.file_name().expect("archive has a name"));
    #[cfg(test)]
    let rename = !seam::COPY.with(|c| c.get());
    #[cfg(not(test))]
    let rename = true;
    if rename && fs::rename(dir, &dest).is_ok() {
        return Ok(dest);
    }
    let shown = sanitise(&dest.to_string_lossy()).into_owned();
    #[allow(unused_mut)]
    let mut b = fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    // not recursive, so a folder that is already there is an error and stays untouched
    b.create(&dest)
        .with_context(|| format!("creating {shown}; nothing was pruned"))?;
    if let Err(e) = copy_dir(dir, &dest) {
        let _ = fs::remove_dir_all(&dest);
        return Err(e.context(format!(
            "copying the archive to {shown}; nothing was pruned"
        )));
    }
    // the copy it was made from goes now, while the ledger is still shared, so that nothing
    // slow is left to tidy up once the ledger is held alone
    let _ = fs::remove_dir_all(dir);
    Ok(dest)
}

/// points where a unit test stands in for the system Trash or for another file system.
#[cfg(test)]
pub(crate) mod seam {
    use std::cell::{Cell, RefCell};
    use std::path::Path;

    type Trash = Box<dyn FnMut(&Path) -> Result<(), String>>;

    thread_local! {
        /// what the move to the system Trash does. A unit test never reaches the real Trash:
        /// with nothing set here the move fails before anything is touched
        static TRASH: RefCell<Option<Trash>> = const { RefCell::new(None) };
        /// makes an archive bound for a folder take the route for another file system
        pub static COPY: Cell<bool> = const { Cell::new(false) };
    }

    pub fn set_trash(f: impl FnMut(&Path) -> Result<(), String> + 'static) {
        TRASH.with(|t| *t.borrow_mut() = Some(Box::new(f)));
    }

    pub fn clear() {
        TRASH.with(|t| *t.borrow_mut() = None);
        COPY.with(|c| c.set(false));
    }

    pub(super) fn trash(dir: &Path) -> Result<(), String> {
        TRASH.with(|t| match t.borrow_mut().as_mut() {
            Some(f) => f(dir),
            None => Err("there is no Trash in a unit test".into()),
        })
    }
}

/// moves a finished archive from the build folder to the system Trash.
fn move_to_trash(dir: &Path, advice: PermanentAdvice) -> Result<()> {
    #[cfg(test)]
    let moved = seam::trash(dir);
    #[cfg(not(test))]
    let moved = system_trash(dir);
    moved.map_err(|e| Refused(trash_refusal(&e, advice)).into())
}

#[cfg(not(test))]
fn system_trash(dir: &Path) -> std::result::Result<(), String> {
    #[allow(unused_mut)]
    let mut ctx = trash::TrashContext::default();
    #[cfg(target_os = "macos")]
    {
        use trash::macos::{DeleteMethod, TrashContextExtMacos};
        // the Finder method asks for permission to control Finder and fails over SSH;
        // the file manager call needs neither
        ctx.set_delete_method(DeleteMethod::NsFileManager);
    }
    ctx.delete(dir).map_err(|e| e.to_string())
}

/// why an archive could not be moved to the Trash, with the `--permanent` advice only when
/// the caller offers it.
fn trash_refusal(err: &str, advice: PermanentAdvice) -> String {
    let mut why = format!(
        "the archive could not be moved to the {}: {}. Nothing was pruned. Set {TRASH_DIR_VAR} \
         to a folder to keep archives there instead",
        trash_word(),
        sanitise(err)
    );
    if advice == PermanentAdvice::Offer {
        why.push_str(". Run again with --permanent to delete without an archive");
    }
    why
}

fn copy_dir(from: &Path, to: &Path) -> Result<()> {
    store::private_dir_all(to)?;
    for e in fs::read_dir(from)? {
        let e = e?;
        let dest = to.join(e.file_name());
        if e.file_type()?.is_dir() {
            copy_dir(&e.path(), &dest)?;
        } else {
            copy_private(&e.path(), &dest)?;
        }
    }
    Ok(())
}

/// what the platform calls its Trash, for messages.
pub fn trash_word() -> &'static str {
    if cfg!(windows) {
        "Recycle Bin"
    } else {
        "Trash"
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct Imported {
    pub actions: usize,
    pub sessions: usize,
    /// blobs this import copied into the store: only those the restored actions use. A
    /// damaged manifest it replaced counts too.
    pub blobs_added: usize,
    /// blobs a restored action names that neither the archive nor the ledger holds
    pub blobs_missing: usize,
}

/// ids come from SQLite's AUTOINCREMENT counter and a restored row moves that counter on. An id
/// near the top of the 64-bit range would leave no room for any later action, so recording
/// would stop. The menu bar app also passes ids through JavaScript, which reads integers
/// exactly only up to 2^53, so the ids recorded after a restored one must stay well below
/// that too. 2^40 is far above anything a real ledger reaches. Any fixed limit leaves one
/// edge: once an archive holding 2^40 itself has been imported, the ledger's later ids pass
/// 2^40 and a later prune of those rows writes an archive that this import refuses.
const MAX_ID: i64 = 1 << 40;

/// how far after this machine's clock a restored row may be dated, for clocks that drift.
const CLOCK_SKEW_MS: i64 = 10 * 60 * 1000;

/// restores a pruned archive into the ledger, keeping every action's original id. Refuses
/// when any of those ids is already in the ledger, naming the first of these that applies:
/// - a different action holds one of them, as in a ledger whose counter is behind the
///   archive's ids. The archive cannot go in here and must be kept.
/// - only some of the archive's rows are there as the same action, by the columns
///   `same_action` compares. The archive was restored and then partly pruned, so it may be
///   the only copy of the rest and must be kept.
/// - every row is there as the same action, so the archive was restored before.
///
/// an archive is a folder anyone could have made, so every row and every blob is checked
/// before anything is written. The whole archive is refused when any check fails:
/// - every id is between 1 and 2^40 and appears once. A parent comes before its children.
/// - no row names a staging folder. Only a `footprints run` that is still going has one and
///   prune never archives those, while a staging path is a folder that recover removes.
/// - every hash is a real BLAKE3 hash, so none can name a path outside the blob store.
/// - no row is dated after this machine's clock and no pending row is younger than a day, so
///   a restored row can never be paired with a later tool call or hide a change from the
///   daemon.
/// - every parent named is in the archive, since prune keeps a command with its changes.
/// - every manifest a row names can be read by this version.
/// - every blob used is a regular file, not a link, within the size cap and matching its
///   name. A blob no restored action uses is never copied.
pub fn import(store: &Store, archive: &Path) -> Result<Imported> {
    // two imports of one archive at once would each pass the checks against a ledger that
    // has neither, so imports run one at a time. Hooks never take this lock
    let locks = store.home().join("locks");
    store::private_dir_all(&locks)?;
    let lock = locks.join("import.lock");
    let Some(_one_at_a_time) = crate::run::DirLock::try_take(&lock)
        .with_context(|| format!("taking the import lock {}", lock.display()))?
    else {
        return Err(Refused(
            "another footprints import is running. Run this one again once it has finished. \
             Nothing was imported"
                .into(),
        )
        .into());
    };
    let db = archive.join("ledger.db");
    let shown = || sanitise(&archive.to_string_lossy()).into_owned();
    match fs::symlink_metadata(&db) {
        Ok(m) if m.is_file() => {}
        Ok(_) => {
            return Err(Refused(format!(
                "the ledger.db in {} is not a regular file, so it is not read. Nothing was \
                 imported",
                shown()
            ))
            .into());
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            bail!("{} is not a pruned archive: it has no ledger.db", shown());
        }
        Err(e) => {
            return Err(e).with_context(|| format!("reading the ledger.db in {}", shown()));
        }
    }
    if let (Ok(a), Ok(h)) = (
        crate::platform::canonical(archive),
        crate::platform::canonical(store.home()),
    ) && a == h
    {
        return Err(Refused(
            "that folder is the data directory itself. Nothing was imported".into(),
        )
        .into());
    }
    let src = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .with_context(|| format!("opening the ledger.db in {}", shown()))?;
    let version: i64 = src.pragma_query_value(None, "user_version", |r| r.get(0))?;
    if version != store::SCHEMA_VERSION {
        return Err(Refused(format!(
            "the archive uses ledger schema {version} and this footprints uses {}, so it cannot \
             be imported by this version. Nothing was imported",
            store::SCHEMA_VERSION
        ))
        .into());
    }
    let mut stmt = src.prepare(&format!(
        "SELECT {} FROM actions ORDER BY id",
        store::COLUMNS
    ))?;
    let actions: Vec<Action> = stmt
        .query_map([], store::row_to_action)?
        .collect::<rusqlite::Result<_>>()
        .context("reading the archive")?;
    check_rows(store, &actions)?;
    let blobs = check_blobs(store, archive, &actions)?;
    let blobs_added = write_import(store, &actions, &blobs.copy, &blobs.repair)?;
    // everything the archive held has been copied in, so a copy the store still lacks was in
    // neither place
    let blobs_missing = blobs
        .used
        .iter()
        .filter(|h| !store.blobs.contains(h))
        .count();
    Ok(Imported {
        sessions: actions
            .iter()
            .map(|a| &a.session)
            .collect::<BTreeSet<_>>()
            .len(),
        actions: actions.len(),
        blobs_added,
        blobs_missing,
    })
}

/// the refusal for an archive row. Only the action id is named, since everything else in the
/// row was written by whoever made the archive.
fn refuse_row(id: i64, why: &str) -> anyhow::Error {
    Refused(format!(
        "action #{id} in the archive {why}, so this is not an archive footprints wrote. \
         Nothing was imported"
    ))
    .into()
}

fn refuse_blob(hash: &str, e: anyhow::Error) -> anyhow::Error {
    Refused(format!(
        "blob {hash} in the archive cannot be used: {}. Nothing was imported",
        sanitise(&format!("{e:#}"))
    ))
    .into()
}

/// true when the ledger's row is the archive's action `a`, judged only by what is fixed when
/// an action is first recorded: its id, kind, agent, session, target, start time and parent.
/// Every other column can change later on the same action. Undo sets the status and
/// undone_by. A daemon that stopped is closed with an end time and a note. A post hook fills
/// in the end time, the post-image and the note. It can also refine a pending row's kind,
/// but never a restored one: an archive's pending rows are over a day old, past pairing.
fn same_action(stored: &Action, a: &Action) -> bool {
    stored.id == a.id
        && stored.kind == a.kind
        && stored.agent == a.agent
        && stored.session == a.session
        && stored.target == a.target
        && stored.time_ms == a.time_ms
        && stored.parent_id == a.parent_id
}

/// refuses an archive when the ledger already uses any of its ids, since ids are kept on
/// import. A different action at one of them is named first: the archive can never go into
/// this ledger and may be the only copy of its actions. Otherwise each id in use holds the
/// archive's own action, even one undone since. Only an archive whose every row is there
/// was restored whole, so only that one is called restored already. One with some rows
/// there and others missing was restored and then partly pruned. Unless that prune kept an
/// archive too, it is the only copy of the missing ones. The first missing id is named.
fn check_ids_free(store: &Store, actions: &[Action]) -> Result<()> {
    let mut restored = None;
    let mut missing = None;
    for a in actions {
        match store.get(a.id)? {
            Some(stored) if !same_action(&stored, a) => {
                return Err(Refused(format!(
                    "action #{} in the archive cannot be restored here, since this ledger \
                     already has a different action with that id. Nothing was imported, so \
                     keep the archive",
                    a.id
                ))
                .into());
            }
            Some(_) => {
                restored.get_or_insert(a.id);
            }
            None => {
                missing.get_or_insert(a.id);
            }
        }
    }
    let why = match (restored, missing) {
        (None, _) => return Ok(()),
        (Some(id), None) => format!(
            "action #{id} is already in the ledger, so this archive looks restored already. \
             Nothing was imported"
        ),
        (Some(_), Some(id)) => format!(
            "action #{id} in the archive is not in this ledger though others are, so the \
             archive was restored before and then partly pruned. Nothing was imported, so \
             keep the archive"
        ),
    };
    Err(Refused(why).into())
}

fn check_rows(store: &Store, actions: &[Action]) -> Result<()> {
    let now = now_ms();
    let in_range = |id: i64| (1..=MAX_ID).contains(&id);
    let mut ids: HashSet<i64> = HashSet::new();
    for a in actions {
        if !in_range(a.id) {
            return Err(refuse_row(
                a.id,
                "has an id outside the range footprints uses",
            ));
        }
        // a table rebuilt without its primary key or a view can repeat a row
        if !ids.insert(a.id) {
            return Err(refuse_row(a.id, "appears more than once"));
        }
    }
    for a in actions {
        if a.staging.is_some() {
            return Err(refuse_row(a.id, "names a staging folder"));
        }
        let hashes = [&a.pre_hash, &a.post_hash, &a.manifest_hash];
        if hashes
            .iter()
            .any(|h| h.as_deref().is_some_and(|h| !crate::blob::is_hash(h)))
        {
            return Err(refuse_row(a.id, "has a malformed file copy hash"));
        }
        let latest = now + CLOCK_SKEW_MS;
        if a.time_ms > latest || a.end_time_ms.is_some_and(|t| t > latest) {
            return Err(Refused(format!(
                "action #{} in the archive is dated after this machine's clock. The clock here \
                 is probably running behind: set it right and import again. Nothing was \
                 imported",
                a.id
            ))
            .into());
        }
        if a.status == store::Status::Pending && a.time_ms > now - store::PAIRING_MAX_AGE_MS {
            return Err(refuse_row(
                a.id,
                "is pending but less than a day old, which prune never archives",
            ));
        }
        if let Some(p) = a.parent_id {
            if !in_range(p) {
                return Err(refuse_row(
                    a.id,
                    "names a parent outside the range footprints uses",
                ));
            }
            // a command is always recorded before the changes under it
            if p >= a.id {
                return Err(refuse_row(
                    a.id,
                    "does not come after the command it belongs to",
                ));
            }
            // prune archives a command with all its changes, so an honest parent is always in
            // the archive. One only in the ledger would file the row under someone else's
            // command
            if !ids.contains(&p) {
                return Err(refuse_row(
                    a.id,
                    "belongs to a command that is not in the archive",
                ));
            }
        }
    }
    check_ids_free(store, actions)
}

/// what an import copies and what its rows use.
struct ArchiveBlobs {
    /// checked blobs the ledger lacks, with where the archive holds each
    copy: Vec<(String, PathBuf)>,
    /// manifests the ledger holds but cannot read, with the archive's checked copy of each
    repair: Vec<(String, PathBuf)>,
    /// every hash the rows name or a named manifest lists
    used: BTreeSet<String>,
}

/// the blobs to copy in: each one a restored action names (pre-image, post-image or manifest)
/// plus each file copy a named manifest lists, that the ledger does not hold yet. Each is
/// checked by streaming it through a capped decoder. A blob nothing uses is never read, so an
/// archive cannot fill the store with copies that prune would never free.
fn check_blobs(store: &Store, archive: &Path, actions: &[Action]) -> Result<ArchiveBlobs> {
    let root = archive.join("blobs");
    match fs::symlink_metadata(&root) {
        Ok(m) if !m.is_dir() => {
            return Err(Refused(
                "the archive's blobs entry is not a folder. Nothing was imported".into(),
            )
            .into());
        }
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
        _ => {}
    }
    let named: BTreeSet<&str> = actions
        .iter()
        .flat_map(|a| [&a.pre_hash, &a.post_hash, &a.manifest_hash])
        .flatten()
        .map(String::as_str)
        .collect();
    // each manifest with the first row that names it, for messages
    let mut manifests: BTreeMap<&str, i64> = BTreeMap::new();
    for a in actions {
        if let Some(m) = a.manifest_hash.as_deref() {
            manifests.entry(m).or_insert(a.id);
        }
    }
    let mut out = Vec::new();
    let mut repair = Vec::new();
    let mut listed: BTreeSet<String> = BTreeSet::new();
    for &hash in &named {
        let found = archive_blob(&root, hash)?;
        // a blob the ledger already holds is not read here, so a damaged pre-image or
        // post-image there stays as it is. Only a manifest is read, since its listing decides
        // what else to copy
        if !store.blobs.contains(hash)
            && let Some(path) = &found
        {
            crate::blob::verify_file(path, hash).map_err(|e| refuse_blob(hash, e))?;
            out.push((hash.to_string(), path.clone()));
        }
        let Some(&row) = manifests.get(hash) else {
            continue;
        };
        // read through the same capped decoder, from the ledger when it already holds the
        // manifest. One held in neither place is counted as missing
        let bytes = if store.blobs.contains(hash) {
            match store.blobs.get(hash) {
                Ok(bytes) => Some(bytes),
                Err(e) => Some(unreadable_manifest(
                    hash,
                    row,
                    e,
                    found.as_deref(),
                    &mut repair,
                )?),
            }
        } else {
            found
                .as_deref()
                .map(|p| crate::blob::read_file(p, hash))
                .transpose()
                .map_err(|e| refuse_blob(hash, e))?
        };
        let Some(bytes) = bytes else {
            continue;
        };
        // the bytes match their hash, so a manifest that does not parse comes from a newer
        // footprints. Importing without the copies it lists would report success with them
        // missing
        let Ok(m) = serde_json::from_slice::<Manifest>(&bytes) else {
            return Err(Refused(format!(
                "action #{row} in the archive names a manifest this version of footprints \
                 cannot read, so the file copies it lists could not be restored. Nothing was \
                 imported"
            ))
            .into());
        };
        listed.extend(
            m.files
                .into_values()
                .filter_map(|e| e.hash)
                .filter(|h| crate::blob::is_hash(h)),
        );
    }
    for hash in &listed {
        if named.contains(hash.as_str()) || store.blobs.contains(hash) {
            continue;
        }
        if let Some(path) = archive_blob(&root, hash)? {
            crate::blob::verify_file(&path, hash).map_err(|e| refuse_blob(hash, e))?;
            out.push((hash.clone(), path));
        }
    }
    let mut used: BTreeSet<String> = named.iter().map(|h| h.to_string()).collect();
    used.extend(listed);
    Ok(ArchiveBlobs {
        copy: out,
        repair,
        used,
    })
}

/// the listing of a manifest the ledger holds but cannot read. The same hash is the same
/// bytes, so the archive's checked copy stands in. It is also queued to replace the ledger's
/// copy, which gives back a listing this import and later ones can read. A copy over the
/// size cap is not damage: the same copy reads once the cap is raised, so it is never
/// replaced.
fn unreadable_manifest(
    hash: &str,
    row: i64,
    err: anyhow::Error,
    archived: Option<&Path>,
    repair: &mut Vec<(String, PathBuf)>,
) -> Result<Vec<u8>> {
    if let Some(over) = crate::blob::over_cap(&err) {
        return Err(Refused(format!(
            "the ledger's copy of manifest {hash}, which action #{row} in the archive names, \
             cannot be read: {over}. Raise {} and import again. Nothing was imported",
            crate::blob::MAX_BLOB_BYTES_VAR
        ))
        .into());
    }
    let Some(path) = archived else {
        return Err(Refused(format!(
            "the ledger's own copy of manifest {hash}, which action #{row} in the archive names, \
             is damaged and the archive has no copy to replace it. Nothing was imported"
        ))
        .into());
    };
    let bytes = crate::blob::read_file(path, hash).map_err(|e| refuse_blob(hash, e))?;
    repair.push((hash.to_string(), path.to_path_buf()));
    Ok(bytes)
}

/// where the archive holds `hash`. None when it does not hold it. A shard that is not a real
/// folder or a blob that is not a regular file refuses the archive, since neither is ever
/// followed.
fn archive_blob(root: &Path, hash: &str) -> Result<Option<PathBuf>> {
    let shard = root.join(&hash[..2]);
    match fs::symlink_metadata(&shard) {
        Ok(m) if !m.is_dir() => {
            return Err(Refused(format!(
                "the archive's blob folder {} is not a folder. Nothing was imported",
                &hash[..2]
            ))
            .into());
        }
        Ok(_) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
    }
    let path = shard.join(&hash[2..]);
    match fs::symlink_metadata(&path) {
        Ok(m) if !m.is_file() => Err(refuse_blob(
            hash,
            anyhow::anyhow!("it is not a regular file"),
        )),
        Ok(_) => Ok(Some(path)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// writes a checked archive into the ledger. The rows are first inserted in a transaction that
/// is rolled back, which proves every one of them goes in before a single blob is copied. The
/// blobs are copied next, each damaged manifest in `repair` is replaced by the archive's
/// checked copy and the rows are then inserted for good. The write transaction is not held
/// open while blobs are copied, since every hook would wait on it and a long wait loses the
/// hook's record. Returns how many blobs were written.
///
/// a copy made before a later failure stays. It is a verified blob the archive's own rows
/// name. Another writer may already have stored the same bytes and found them there, so
/// removing it could take a pre-image from under a recorded action. No row names such a copy
/// until an import of the same archive succeeds. Prune frees only a blob whose last naming
/// row it removes, so nothing else frees it meanwhile.
fn write_import(
    store: &Store,
    actions: &[Action],
    blobs: &[(String, PathBuf)],
    repair: &[(String, PathBuf)],
) -> Result<usize> {
    write_import_with(store, actions, blobs, repair, |_| Ok(()))
}

/// [`write_import`] with a step between the copy and the final insert, where tests stand in
/// for a hook that writes meanwhile.
fn write_import_with(
    store: &Store,
    actions: &[Action],
    blobs: &[(String, PathBuf)],
    repair: &[(String, PathBuf)],
    meanwhile: impl FnOnce(&Store) -> Result<()>,
) -> Result<usize> {
    insert_rows(store, actions, false)?;
    let mut added = 0;
    for (hash, path) in blobs {
        if store
            .blobs
            .put_compressed(hash, path)
            .map_err(|e| refuse_blob(hash, e))?
        {
            added += 1;
        }
    }
    // the archive's copy has passed its check, so a failure here is the ledger's copy or its
    // folder, such as a file another program holds open on Windows. An archive copy that
    // changed since its check is named in the error
    for (hash, path) in repair {
        store.blobs.replace_compressed(hash, path).map_err(|e| {
            Refused(format!(
                "the ledger's copy of manifest {hash} could not be replaced: {}. Nothing was \
                 imported",
                sanitise(&format!("{e:#}"))
            ))
        })?;
        added += 1;
    }
    meanwhile(store)?;
    insert_rows(store, actions, true)?;
    Ok(added)
}

/// inserts every row in one transaction, then commits it or (for the trial) rolls it back.
/// A row the ledger's constraints refuse is a refusal that names its id. When the ledger
/// now uses one of the archive's ids, it is the refusal the checks give.
fn insert_rows(store: &Store, actions: &[Action], commit: bool) -> Result<()> {
    store.conn().execute_batch("BEGIN IMMEDIATE")?;
    let mut refused = false;
    let mut result = actions.iter().try_for_each(|a| {
        store.insert_with_id(a).map_err(|e| {
            let constraint = e.downcast_ref::<rusqlite::Error>().is_some_and(|e| {
                e.sqlite_error_code() == Some(rusqlite::ErrorCode::ConstraintViolation)
            });
            if constraint {
                refused = true;
                Refused(format!(
                    "action #{} in the archive cannot be added to the ledger: {}. Nothing was \
                     imported",
                    a.id,
                    sanitise(&e.to_string())
                ))
                .into()
            } else {
                e.context(format!(
                    "adding action #{} to the ledger; nothing was imported",
                    a.id
                ))
            }
        })
    });
    let end = if result.is_ok() && commit {
        "COMMIT"
    } else {
        "ROLLBACK"
    };
    if let Err(e) = store.conn().execute_batch(end) {
        if end == "COMMIT" {
            // a failed COMMIT can leave the transaction open
            let _ = store.conn().execute_batch("ROLLBACK");
        }
        if result.is_ok() {
            result = Err(anyhow::Error::from(e)
                .context("finishing the import in the ledger; nothing was imported"));
        }
    }
    // a hook can take one of the archive's ids after the checks. Once the rows are rolled
    // back, that is said the way the checks say it, judged on the whole archive and not in
    // SQLite's words. Inside the transaction, the rows inserted so far would look restored
    if refused && store.conn().is_autocommit() {
        check_ids_free(store, actions)?;
    }
    result
}

/// the total size of every file under the data directory, without a half-built archive.
pub fn data_size(home: &Path) -> u64 {
    fn walk(dir: &Path, skip: &Path) -> u64 {
        let Ok(entries) = fs::read_dir(dir) else {
            return 0;
        };
        let mut n = 0;
        for e in entries.flatten() {
            let p = e.path();
            let Ok(t) = e.file_type() else { continue };
            if t.is_dir() {
                if p != skip {
                    n += walk(&p, skip);
                }
            } else if t.is_file() {
                n += e.metadata().map(|m| m.len()).unwrap_or(0);
            }
        }
        n
    }
    walk(home, &home.join(BUILD_DIR))
}

/// `30d`, `12h`, `2w`, `45m` or `90s`, as milliseconds.
pub fn parse_duration(s: &str) -> std::result::Result<i64, String> {
    let s = s.trim();
    let split = s
        .find(|c: char| !c.is_ascii_digit())
        .ok_or_else(|| format!("{s:?} needs a unit: s, m, h, d or w (as in 30d)"))?;
    let (num, unit) = s.split_at(split);
    let n: i64 = num
        .parse()
        .map_err(|_| format!("{s:?} does not start with a whole number"))?;
    let unit_ms: i64 = match unit {
        "s" => 1000,
        "m" => 60 * 1000,
        "h" => 60 * 60 * 1000,
        "d" => 24 * 60 * 60 * 1000,
        "w" => 7 * 24 * 60 * 60 * 1000,
        _ => return Err(format!("unknown unit {unit:?}: use s, m, h, d or w")),
    };
    n.checked_mul(unit_ms)
        .filter(|ms| *ms > 0)
        .ok_or_else(|| format!("{s:?} is out of range"))
}

/// a local date (`2026-10-01`, meaning its midnight) or an RFC 3339 time, as milliseconds.
pub fn parse_date(s: &str) -> std::result::Result<i64, String> {
    use chrono::{Local, NaiveDate, TimeZone};
    let s = s.trim();
    if let Ok(t) = chrono::DateTime::parse_from_rfc3339(s) {
        return Ok(t.timestamp_millis());
    }
    let d = NaiveDate::parse_from_str(s, "%Y-%m-%d")
        .map_err(|_| format!("{s:?} is not a date: use YYYY-MM-DD or an RFC 3339 time"))?;
    let midnight = d.and_hms_opt(0, 0, 0).expect("midnight exists");
    Local
        .from_local_datetime(&midnight)
        .earliest()
        .map(|t| t.timestamp_millis())
        .ok_or_else(|| format!("{s:?} has no local midnight"))
}

/// `500MB`, `2GiB`, `750k` or a plain number of bytes. KB, MB, GB and TB are powers of 1000;
/// KiB, MiB, GiB and TiB are powers of 1024.
pub fn parse_size(s: &str) -> std::result::Result<u64, String> {
    let t = s.trim();
    let split = t
        .find(|c: char| !(c.is_ascii_digit() || c == '.'))
        .unwrap_or(t.len());
    let (num, unit) = t.split_at(split);
    let n: f64 = num
        .parse()
        .map_err(|_| format!("{s:?} does not start with a number"))?;
    let mult: f64 = match unit.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1e3,
        "m" | "mb" => 1e6,
        "g" | "gb" => 1e9,
        "t" | "tb" => 1e12,
        "kib" => 1024.0,
        "mib" => 1024.0 * 1024.0,
        "gib" => 1024.0 * 1024.0 * 1024.0,
        "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            return Err(format!(
                "unknown size unit {other:?}: use KB, MB, GB or KiB, MiB, GiB"
            ));
        }
    };
    let bytes = n * mult;
    if !bytes.is_finite() || bytes < 0.0 || bytes > u64::MAX as f64 {
        return Err(format!("{s:?} is out of range"));
    }
    Ok(bytes as u64)
}

/// a byte count in decimal units, matching how `--max-size` reads `MB` and `GB`.
pub fn human(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1000.0 && i < UNITS.len() - 1 {
        v /= 1000.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

/// the plan and what was done, as plain sentences and one aligned table.
pub fn render(o: &Outcome) -> String {
    let p = &o.plan;
    let mut s = String::new();
    if p.is_empty() {
        match p.budget {
            Some(b) if p.size_before <= b => s.push_str(&format!(
                "Nothing to prune: the data folder is {}, within the {} budget.\n",
                human(p.size_before),
                human(b)
            )),
            _ => s.push_str("Nothing to prune: no action matches.\n"),
        }
        push_kept(&mut s, p);
        return s;
    }
    let verb = if o.pruned { "Pruned" } else { "Would prune" };
    s.push_str(&format!(
        "{verb} {} action(s) in {} session(s).\n\n",
        p.actions.len(),
        p.sessions.len()
    ));
    let headers = ["SESSION", "AGENT", "ACTIONS", "FIRST", "LAST"];
    let rows: Vec<[String; 5]> = p
        .sessions
        .iter()
        .take(MAX_SESSION_LINES)
        .map(|x| {
            [
                sanitise(&x.session).into_owned(),
                x.agents
                    .iter()
                    .map(|a| sanitise(a).into_owned())
                    .collect::<Vec<_>>()
                    .join(", "),
                x.actions.to_string(),
                format_time(x.first_ms),
                format_time(x.last_ms),
            ]
        })
        .collect();
    let mut w = headers.map(str::len);
    for r in &rows {
        for (i, c) in r.iter().enumerate() {
            w[i] = w[i].max(c.chars().count());
        }
    }
    let line = |cells: [&str; 5]| {
        let l = format!(
            "{:<a$}  {:<b$}  {:>c$}  {:<d$}  {}",
            cells[0],
            cells[1],
            cells[2],
            cells[3],
            cells[4],
            a = w[0],
            b = w[1],
            c = w[2],
            d = w[3]
        );
        format!("{}\n", l.trim_end())
    };
    s.push_str(&line(headers));
    for r in &rows {
        s.push_str(&line([&r[0], &r[1], &r[2], &r[3], &r[4]]));
    }
    if p.sessions.len() > MAX_SESSION_LINES {
        s.push_str(&format!(
            "and {} more session(s); --json lists them all\n",
            p.sessions.len() - MAX_SESSION_LINES
        ));
    }
    s.push('\n');
    s.push_str(&format!(
        "{} {} of stored file copies ({} blob(s)) and about {} of ledger.\n",
        if o.pruned { "Freed" } else { "Frees" },
        human(p.blob_bytes),
        p.freed_blobs.len(),
        human(p.ledger_bytes)
    ));
    if p.shared_blobs > 0 {
        s.push_str(&format!(
            "Kept {} blob(s) that remaining actions still use.\n",
            p.shared_blobs
        ));
    }
    match o.size_after {
        Some(after) => s.push_str(&format!(
            "Data folder: {} before, {} now.\n",
            human(p.size_before),
            human(after)
        )),
        None => s.push_str(&format!(
            "Data folder: {} now, about {} after.\n",
            human(p.size_before),
            human(p.size_before.saturating_sub(p.bytes_freed()))
        )),
    }
    push_kept(&mut s, p);
    if o.pruned {
        match (o.archive_kept_in, &o.archive_name, &o.archive_path) {
            ("folder", _, Some(path)) => {
                let path = sanitise(&path.to_string_lossy()).into_owned();
                s.push_str(&format!(
                    "The pruned actions are archived in {path}. Restore them with `footprints \
                     import {path}`.\n"
                ))
            }
            ("trash", Some(name), _) => s.push_str(&format!(
                "The pruned actions are archived as {} in the {}. To restore them, take the \
                 folder out of the {} and run `footprints import <folder>`.\n",
                sanitise(name),
                trash_word(),
                trash_word()
            )),
            _ => s.push_str("No archive was kept (--permanent).\n"),
        }
    } else {
        if o.busy {
            s.push_str(
                "Another footprints process has the ledger open, so --yes would be refused until \
                 it stops.\n",
            );
        }
        s.push_str(&format!(
            "Nothing was changed. Run again with --yes to prune. The pruned actions then go to \
             the {} as one archive folder, unless --permanent is given.\n",
            trash_word()
        ));
    }
    s
}

fn push_kept(s: &mut String, p: &Plan) {
    if !p.live_sessions.is_empty() {
        s.push_str(&format!(
            "Kept {} session(s) still being recorded: {}. A killed run is recorded by \
             `footprints recover`.\n",
            p.live_sessions.len(),
            p.live_sessions
                .iter()
                .map(|x| sanitise(x).into_owned())
                .collect::<Vec<_>>()
                .join(", ")
        ));
    }
    if p.kept_with_command > 0 {
        s.push_str(&format!(
            "Kept {} matching action(s) whose command or file changes do not all match, since a \
             command and its changes are pruned together.\n",
            p.kept_with_command
        ));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn durations() {
        assert_eq!(parse_duration("90s").unwrap(), 90_000);
        assert_eq!(parse_duration("12h").unwrap(), 12 * 3_600_000);
        assert_eq!(parse_duration("30d").unwrap(), 30 * 86_400_000);
        assert_eq!(parse_duration("2w").unwrap(), 14 * 86_400_000);
        assert!(parse_duration("30").is_err());
        assert!(parse_duration("0d").is_err());
        assert!(parse_duration("3y").is_err());
        assert!(parse_duration("d").is_err());
    }

    #[test]
    fn sizes() {
        assert_eq!(parse_size("500MB").unwrap(), 500_000_000);
        assert_eq!(parse_size("1.5 GB").unwrap(), 1_500_000_000);
        assert_eq!(parse_size("2GiB").unwrap(), 2 * 1024 * 1024 * 1024);
        assert_eq!(parse_size("750k").unwrap(), 750_000);
        assert_eq!(parse_size("4096").unwrap(), 4096);
        assert!(parse_size("10 parsecs").is_err());
        assert!(parse_size("MB").is_err());
    }

    #[test]
    fn dates() {
        let t = parse_date("2026-01-02T03:04:05Z").unwrap();
        assert_eq!(t, 1_767_323_045_000);
        assert!(parse_date("2026-10-01").is_ok());
        assert!(parse_date("yesterday").is_err());
    }

    #[test]
    fn only_the_cli_suggests_permanent_deletion() {
        let cli = trash_refusal("no Trash here", PermanentAdvice::Offer);
        let auto = trash_refusal("no Trash here", PermanentAdvice::Withhold);
        assert!(cli.ends_with("Run again with --permanent to delete without an archive"));
        assert!(!auto.contains("permanent"), "{auto}");
        assert!(auto.contains(TRASH_DIR_VAR), "{auto}");
        // the error text from the platform is one line, whatever it holds
        assert!(!trash_refusal("a\nb", PermanentAdvice::Offer).contains('\n'));
    }

    /// a compressed blob file for `bytes`, laid out under `root` as an archive holds it.
    fn archive_blob_file(root: &Path, bytes: &[u8]) -> (String, PathBuf) {
        let h = crate::blob::hash_bytes(bytes);
        let p = root.join(&h[..2]).join(&h[2..]);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(&p, zstd::encode_all(bytes, 3).unwrap()).unwrap();
        (h, p)
    }

    fn row(id: i64) -> Action {
        let mut a = Action::new("t", "s", crate::store::Kind::Command, "x");
        a.id = id;
        a
    }

    #[test]
    fn no_blob_is_copied_until_the_rows_are_known_to_go_in() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(&d.path().join("home")).unwrap();
        let taken = store.insert(&row(0)).unwrap();
        let (h, p) = archive_blob_file(&d.path().join("archive"), b"copy\n");
        // the second row takes an id the ledger already holds, which only the insert sees
        let err = write_import(
            &store,
            &[row(taken + 1), row(taken)],
            &[(h.clone(), p)],
            &[],
        )
        .unwrap_err();
        let r = err.downcast_ref::<Refused>().expect("a refusal");
        assert!(r.to_string().contains("Nothing was imported"), "{r}");
        assert!(store.get(taken + 1).unwrap().is_none());
        // nothing was copied: not even the blob's folder was made
        assert!(!store.home().join("blobs").join(&h[..2]).exists());
        assert!(!store.blobs.contains(&h));
    }

    #[test]
    fn a_copy_that_fails_leaves_no_rows() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(&d.path().join("home")).unwrap();
        let root = d.path().join("archive");
        let good = archive_blob_file(&root, b"good\n");
        let (bad_hash, bad) = archive_blob_file(&root, b"bad\n");
        fs::write(&bad, zstd::encode_all(&b"tampered\n"[..], 3).unwrap()).unwrap();
        let err =
            write_import(&store, &[row(7)], &[good.clone(), (bad_hash, bad)], &[]).unwrap_err();
        let r = err.downcast_ref::<Refused>().expect("a refusal");
        assert!(r.to_string().ends_with("Nothing was imported"), "{r}");
        assert!(store.get(7).unwrap().is_none(), "no row goes in");
        // the verified copy made first stays, since another writer may already use it
        assert_eq!(store.blobs.get(&good.0).unwrap(), b"good\n");
    }

    #[test]
    fn a_late_failure_keeps_a_copy_a_hook_stored_meanwhile() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(&d.path().join("home")).unwrap();
        let next = store.insert(&row(0)).unwrap() + 1;
        let (h, p) = archive_blob_file(&d.path().join("archive"), b"shared\n");
        // between the copy and the final insert a hook stores the same bytes, which the store
        // already holds, then takes the id the archive's row uses
        let hook = |s: &Store| -> Result<()> {
            let mut a = Action::new("agent", "s", crate::store::Kind::FileWrite, "/f");
            a.pre_hash = Some(s.blobs.put(b"shared\n")?);
            a.reversible = true;
            assert_eq!(s.insert(&a)?, next);
            Ok(())
        };
        let err = write_import_with(&store, &[row(next)], &[(h, p)], &[], hook).unwrap_err();
        let r = err
            .downcast_ref::<Refused>()
            .expect("a refusal")
            .to_string();
        // said as the checks say it, with no SQLite text
        assert!(
            r.contains(&format!(
                "action #{next} in the archive cannot be restored here, since this ledger \
                 already has a different action with that id. Nothing was imported"
            )),
            "{r}"
        );
        assert!(!r.contains("UNIQUE"), "{r}");
        // the hook's action keeps its pre-image, so it can still be undone
        let hooked = store.get(next).unwrap().unwrap();
        assert_eq!(hooked.agent, "agent");
        let pre = hooked.pre_hash.unwrap();
        assert_eq!(store.blobs.get(&pre).unwrap(), b"shared\n");
    }

    #[test]
    fn an_id_taken_at_insert_is_judged_on_the_whole_archive() {
        let d = tempfile::tempdir().unwrap();
        let store = Store::open(&d.path().join("home")).unwrap();
        let next = store.insert(&row(0)).unwrap() + 1;
        let archive = [row(next), row(next + 1)];
        // after the checks another writer puts in the archive's second action, as an import
        // that takes no lock could. The first row is then only in the transaction that gets
        // rolled back. One row of two is no proof the archive was restored
        let second = archive[1].clone();
        let other = move |s: &Store| s.insert_with_id(&second);
        let err = write_import_with(&store, &archive, &[], &[], other).unwrap_err();
        let r = err
            .downcast_ref::<Refused>()
            .expect("a refusal")
            .to_string();
        assert!(
            r.contains(&format!(
                "action #{next} in the archive is not in this ledger though others are"
            )),
            "{r}"
        );
        assert!(!r.contains("restored already"), "{r}");
        assert!(
            store.get(next).unwrap().is_none(),
            "the first row was rolled back"
        );
    }

    #[test]
    fn human_sizes() {
        assert_eq!(human(999), "999 B");
        assert_eq!(human(1_500), "1.5 KB");
        assert_eq!(human(3_200_000), "3.2 MB");
    }

    // the two parts of a prune. The seam runs between them, with the archive complete and the
    // ledger still held shared. The ledger and the folders are read without the ledger lock,
    // so a check can be made at any point

    const DAY_MS: i64 = 24 * 60 * 60 * 1000;

    /// clears the Trash and copy seams when a test ends, even when it fails
    struct Reset;

    impl Drop for Reset {
        fn drop(&mut self) {
            seam::clear();
        }
    }

    /// a recorded file write three days old with its own two images.
    fn old_write(store: &Store, session: &str, before: &[u8], after: &[u8]) -> i64 {
        let target = format!("/demo/{session}");
        let mut a = Action::new("demo", session, crate::store::Kind::FileWrite, &target);
        a.time_ms = now_ms() - 3 * DAY_MS;
        a.end_time_ms = Some(a.time_ms);
        a.pre_hash = Some(store.blobs.put(before).unwrap());
        a.pre_size = Some(before.len() as i64);
        a.post_hash = Some(store.blobs.put(after).unwrap());
        a.post_size = Some(after.len() as i64);
        a.reversible = true;
        store.insert(&a).unwrap()
    }

    /// a command three days old whose manifest lists one copy of `listed`. Returns its id and
    /// the manifest's hash.
    fn old_command(store: &Store, session: &str, listed: &[u8]) -> (i64, String) {
        let manifest = serde_json::json!({
            "root": "/demo",
            "truncated": false,
            "files": { "/demo/listed.txt": {
                "meta": { "size": listed.len(), "mtime_ns": 0, "mode": null },
                "hash": store.blobs.put(listed).unwrap(),
            } },
        });
        let hash = store.blobs.put(manifest.to_string().as_bytes()).unwrap();
        let mut c = Action::new("demo", session, crate::store::Kind::Command, "sh agent.sh");
        c.time_ms = now_ms() - 3 * DAY_MS;
        c.end_time_ms = Some(c.time_ms);
        c.manifest_hash = Some(hash.clone());
        (store.insert(&c).unwrap(), hash)
    }

    const OLD: [&[u8]; 4] = [
        b"old one before\n",
        b"old one after\n",
        b"old two before\n",
        b"old two after\n",
    ];

    /// a data folder with two writes in session `old` and one in session `new`, beside a
    /// folder to keep archives in.
    struct Home {
        dir: tempfile::TempDir,
        home: PathBuf,
        keep: PathBuf,
        old: [i64; 2],
        new: i64,
    }

    fn home() -> Home {
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        let store = Store::open(&home).unwrap();
        let old = [
            old_write(&store, "old", OLD[0], OLD[1]),
            old_write(&store, "old", OLD[2], OLD[3]),
        ];
        let new = old_write(&store, "new", b"new before\n", b"new after\n");
        let keep = dir.path().join("kept");
        Home {
            dir,
            home,
            keep,
            old,
            new,
        }
    }

    impl Home {
        fn folder(&self) -> Disposal {
            Disposal::Folder(self.keep.clone())
        }

        /// true when nothing was pruned: every row and every old copy is still there, no
        /// archive was kept and the build folder is gone.
        fn untouched(&self) -> bool {
            ids(&self.home) == [self.old[0], self.old[1], self.new]
                && OLD.iter().all(|b| stored(&self.home, b))
                && entries(&self.keep).is_empty()
                && !self.home.join(BUILD_DIR).exists()
        }
    }

    fn session(name: &str) -> Selectors {
        Selectors {
            session: Some(name.into()),
            ..Default::default()
        }
    }

    fn everything() -> Selectors {
        Selectors {
            all: true,
            ..Default::default()
        }
    }

    fn sql(home: &Path) -> Connection {
        Connection::open(home.join("ledger.db")).unwrap()
    }

    /// the ids in a ledger or an archive.
    fn ids(home: &Path) -> Vec<i64> {
        let c = sql(home);
        let mut s = c.prepare("SELECT id FROM actions ORDER BY id").unwrap();
        s.query_map([], |r| r.get(0))
            .unwrap()
            .map(|r| r.unwrap())
            .collect()
    }

    /// changes one column of a row the way another process would while a prune is at work.
    fn change(home: &Path, id: i64) {
        let n = sql(home)
            .execute(
                "UPDATE actions SET note = 'changed meanwhile' WHERE id = ?1",
                params![id],
            )
            .unwrap();
        assert_eq!(n, 1);
    }

    fn blob_file(home: &Path, hash: &str) -> PathBuf {
        home.join("blobs").join(&hash[..2]).join(&hash[2..])
    }

    /// true when a data folder or an archive holds a copy of `bytes`.
    fn stored(home: &Path, bytes: &[u8]) -> bool {
        blob_file(home, &crate::blob::hash_bytes(bytes)).exists()
    }

    /// the names in a folder. None when it is not there.
    fn entries(dir: &Path) -> Vec<String> {
        let Ok(rd) = fs::read_dir(dir) else {
            return Vec::new();
        };
        let mut v: Vec<String> = rd
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// another handle on the ledger lock, as another process would hold one.
    fn ledger_lock(home: &Path) -> fs::File {
        fs::File::options()
            .write(true)
            .open(home.join("locks").join("ledger.lock"))
            .unwrap()
    }

    #[test]
    fn the_archive_is_built_with_the_ledger_shared_and_whole_before_it_is_taken_alone() {
        let t = home();
        let mut seen = Vec::new();
        let out = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            // any other process can open the ledger at this point
            let other = ledger_lock(&t.home);
            other
                .try_lock_shared()
                .expect("the ledger is held shared while the archive is built");
            // nothing is deleted yet and the archive is already complete where it belongs
            assert_eq!(ids(&t.home).len(), 3);
            assert!(OLD.iter().all(|b| stored(&t.home, b)));
            seen = entries(&t.keep);
            let archive = t.keep.join(&seen[0]);
            assert_eq!(ids(&archive), t.old);
            assert!(OLD.iter().all(|b| stored(&archive, b)));
            assert!(archive.join("README.txt").exists());
        })
        .unwrap();
        assert_eq!(seen.len(), 1);
        assert!(out.pruned);
        assert_eq!(out.archive_kept_in, "folder");
        assert_eq!(out.archive_path, Some(t.keep.join(&seen[0])));
        assert_eq!(ids(&t.home), [t.new]);
        assert!(OLD.iter().all(|b| !stored(&t.home, b)));
        assert_eq!(out.plan.freed_blobs.len(), 4);
        assert!(!t.home.join(BUILD_DIR).exists());
    }

    #[test]
    fn a_planned_row_that_changed_stops_the_prune_and_leaves_no_archive() {
        let t = home();
        let err = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            assert_eq!(entries(&t.keep).len(), 1, "the archive was in place");
            change(&t.home, t.old[1]);
        })
        .unwrap_err();
        let c = err.downcast_ref::<Changed>().expect("the ledger changed");
        assert_eq!(
            c.to_string(),
            "the ledger changed while the archive was being built, so nothing was pruned. Run \
             the command again"
        );
        assert!(t.untouched());
        // the same goes for a row that went missing
        let err = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            sql(&t.home)
                .execute("DELETE FROM actions WHERE id = ?1", params![t.old[0]])
                .unwrap();
        })
        .unwrap_err();
        assert!(err.is::<Changed>(), "{err:#}");
        assert_eq!(ids(&t.home), [t.old[1], t.new]);
        assert!(OLD.iter().all(|b| stored(&t.home, b)));
        assert!(entries(&t.keep).is_empty());
        assert!(!t.home.join(BUILD_DIR).exists());
    }

    #[test]
    fn a_change_to_any_column_of_a_planned_row_stops_the_prune() {
        for col in store::COLUMNS.split(',').map(str::trim) {
            if col == "id" {
                // a row under another id is a row that went missing, which is checked above
                continue;
            }
            let t = home();
            // a value the column does not hold yet. Both are ids of real rows, which the
            // parent column needs
            let (a, b) = (t.old[0], t.new);
            let err = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
                let n = sql(&t.home)
                    .execute(
                        &format!(
                            "UPDATE actions SET {col} = CASE WHEN {col} IS {a} THEN {b} ELSE {a} \
                             END WHERE id = ?1"
                        ),
                        params![t.old[1]],
                    )
                    .unwrap();
                assert_eq!(n, 1);
            })
            .unwrap_err();
            assert!(err.is::<Changed>(), "a change to {col}: {err:#}");
            assert_eq!(ids(&t.home).len(), 3, "a change to {col}");
            assert!(OLD.iter().all(|b| stored(&t.home, b)), "a change to {col}");
            assert!(entries(&t.keep).is_empty(), "a change to {col}");
        }
    }

    #[test]
    fn a_permanent_prune_also_stops_when_a_planned_row_changed() {
        let t = home();
        let err = run_paused(&t.home, &session("old"), &Disposal::Permanent, &mut || {
            change(&t.home, t.old[0]);
        })
        .unwrap_err();
        let c = err.downcast_ref::<Changed>().expect("the ledger changed");
        assert_eq!(
            c.reason(),
            "the ledger changed while the prune was being prepared"
        );
        assert!(t.untouched());
        let out = run(&t.home, &session("old"), &Disposal::Permanent).unwrap();
        assert!(out.pruned);
        assert_eq!(out.archive_kept_in, "none");
        assert_eq!(ids(&t.home), [t.new]);
        assert!(OLD.iter().all(|b| !stored(&t.home, b)));
    }

    #[test]
    fn a_ledger_that_stays_in_use_stops_the_prune_as_busy() {
        let t = home();
        let mut held = None;
        let err = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            // another process opens the ledger while the archive is built and keeps it
            let other = ledger_lock(&t.home);
            other.lock_shared().unwrap();
            held = Some(other);
        })
        .unwrap_err();
        assert!(err.is::<Busy>(), "{err:#}");
        assert!(t.untouched());
        drop(held);
        assert!(run(&t.home, &session("old"), &t.folder()).unwrap().pruned);
    }

    #[test]
    fn a_copy_stored_again_meanwhile_is_kept() {
        let t = home();
        let mut late = 0;
        let out = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            // a hook records a change to a file that holds the very bytes of a planned copy.
            // The store already has them, so nothing new is written
            let store = Store::open(&t.home).unwrap();
            let mut a = Action::new("agent", "late", crate::store::Kind::FileWrite, "/demo/f");
            a.pre_hash = Some(store.blobs.put(OLD[0]).unwrap());
            a.reversible = true;
            late = store.insert(&a).unwrap();
        })
        .unwrap();
        assert!(out.pruned);
        assert_eq!(ids(&t.home), [t.new, late]);
        assert!(stored(&t.home, OLD[0]), "the late action keeps its copy");
        assert!(OLD[1..].iter().all(|b| !stored(&t.home, b)));
        // the outcome says what was done, not what was planned
        let kept = crate::blob::hash_bytes(OLD[0]);
        assert_eq!(out.plan.freed_blobs.len(), 3);
        assert!(!out.plan.freed_blobs.contains(&kept));
        assert_eq!(out.plan.shared_blobs, 1);
        assert_eq!(out.plan.archived_blobs.len(), 4);
        // the archive still holds every copy its rows name
        let archive = out.archive_path.unwrap();
        assert!(OLD.iter().all(|b| stored(&archive, b)));
    }

    #[test]
    fn a_copy_a_late_manifest_lists_is_kept() {
        let t = home();
        let mut late = 0;
        let out = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            let store = Store::open(&t.home).unwrap();
            late = old_command(&store, "late", OLD[3]).0;
        })
        .unwrap();
        assert!(out.pruned);
        assert_eq!(ids(&t.home), [t.new, late]);
        assert!(stored(&t.home, OLD[3]), "the manifest still lists it");
        assert!(OLD[..3].iter().all(|b| !stored(&t.home, b)));
    }

    #[test]
    fn a_late_manifest_nobody_can_read_stops_the_prune() {
        let t = home();
        let mut late = 0;
        let err = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            let store = Store::open(&t.home).unwrap();
            let (id, manifest) = old_command(&store, "late", b"listed\n");
            late = id;
            let damaged = zstd::encode_all(&b"not the manifest"[..], 3).unwrap();
            fs::write(blob_file(&t.home, &manifest), damaged).unwrap();
        })
        .unwrap_err();
        let r = err.downcast_ref::<Refused>().expect("a refusal");
        assert!(r.0.starts_with(&format!("action #{late} stays")), "{r}");
        assert!(r.0.contains("Nothing was pruned"), "{r}");
        assert_eq!(ids(&t.home), [t.old[0], t.old[1], t.new, late]);
        assert!(OLD.iter().all(|b| stored(&t.home, b)));
        assert!(entries(&t.keep).is_empty());
        assert!(!t.home.join(BUILD_DIR).exists());
    }

    #[test]
    fn a_row_filed_under_a_planned_command_meanwhile_stops_the_prune() {
        let t = home();
        let cmd = old_command(&Store::open(&t.home).unwrap(), "old", b"listed\n").0;
        let err = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            let store = Store::open(&t.home).unwrap();
            let mut a = Action::new("agent", "late", crate::store::Kind::FileCreate, "/demo/n");
            a.parent_id = Some(cmd);
            store.insert(&a).unwrap();
        })
        .unwrap_err();
        assert!(err.is::<Changed>(), "{err:#}");
        assert_eq!(ids(&t.home).len(), 5);
        assert!(OLD.iter().all(|b| stored(&t.home, b)));
        assert!(entries(&t.keep).is_empty());
    }

    #[test]
    fn the_archive_holds_what_its_own_rows_name_when_one_changed_after_the_plan() {
        let t = home();
        let store = open(&t.home).unwrap();
        let plan = plan(&store, &session("old")).unwrap();
        // a planned row comes to name another copy between the plan and the archive
        let late = store.blobs.put(b"late image\n").unwrap();
        sql(&t.home)
            .execute(
                "UPDATE actions SET post_hash = ?1 WHERE id = ?2",
                params![late, t.old[0]],
            )
            .unwrap();
        let out = apply(&store, &plan, &t.folder()).unwrap();
        assert!(out.pruned);
        let archive = out.archive_path.unwrap();
        assert!(stored(&archive, b"late image\n"), "the archive is complete");
        let in_archive: String = sql(&archive)
            .query_row(
                "SELECT post_hash FROM actions WHERE id = ?1",
                params![t.old[0]],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(in_archive, late);
        assert!(!stored(&t.home, b"late image\n"));
        assert_eq!(ids(&t.home), [t.new]);
    }

    #[test]
    fn the_ledger_is_shared_again_once_a_prune_is_over() {
        let t = home();
        let store = open(&t.home).unwrap();
        let p = plan(&store, &session("old")).unwrap();
        // stopped by a changed row, after the store had taken the ledger alone
        let err = apply_paused(&store, &p, &t.folder(), PermanentAdvice::Offer, &mut || {
            change(&t.home, t.old[0])
        })
        .unwrap_err();
        assert!(err.is::<Changed>(), "{err:#}");
        ledger_lock(&t.home)
            .try_lock_shared()
            .expect("another process can open the ledger after a prune that stopped");
        let p = plan(&store, &session("old")).unwrap();
        assert!(apply(&store, &p, &t.folder()).unwrap().pruned);
        ledger_lock(&t.home)
            .try_lock_shared()
            .expect("another process can open the ledger after a prune that went through");
    }

    #[test]
    fn one_prune_at_a_time() {
        let t = home();
        let store = open(&t.home).unwrap();
        let plan = plan(&store, &session("old")).unwrap();
        let lock = t.home.join("locks").join(PRUNE_LOCK);
        let running = crate::run::DirLock::try_take(&lock).unwrap();
        assert!(running.is_some());
        let err = apply(&store, &plan, &t.folder()).unwrap_err();
        assert!(err.is::<Busy>(), "{err:#}");
        assert!(t.untouched());
        drop(running);
        assert!(apply(&store, &plan, &t.folder()).unwrap().pruned);
    }

    #[test]
    fn a_build_folder_left_by_a_killed_prune_is_tidied_by_the_next() {
        let t = home();
        let stale = t
            .home
            .join(BUILD_DIR)
            .join("footprints-pruned-2026-01-01-1");
        fs::create_dir_all(stale.join("blobs")).unwrap();
        fs::write(stale.join("ledger.db"), "half a copy").unwrap();
        let out = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            // gone before the new archive is built, not only once the prune is over
            assert!(!stale.exists());
        })
        .unwrap();
        assert!(out.pruned);
        assert!(!t.home.join(BUILD_DIR).exists());
        assert_eq!(entries(&t.keep).len(), 1);
        assert_eq!(ids(&out.archive_path.unwrap()), t.old);
    }

    #[test]
    fn the_trash_gets_the_archive_only_once_nothing_can_refuse() {
        let _r = Reset;
        let t = home();
        let moves = std::rc::Rc::new(std::cell::Cell::new(0));
        let (m, home2, bin) = (moves.clone(), t.home.clone(), t.dir.path().join("bin"));
        let bin2 = bin.clone();
        seam::set_trash(move |dir| {
            m.set(m.get() + 1);
            // the ledger is held alone by now, so no other process can have opened it since
            let other = ledger_lock(&home2);
            assert!(matches!(
                other.try_lock_shared(),
                Err(fs::TryLockError::WouldBlock)
            ));
            // and nothing is deleted before the archive is in its final place
            assert_eq!(ids(&home2).len(), 3);
            assert!(OLD.iter().all(|b| stored(&home2, b)));
            fs::create_dir_all(&bin2).unwrap();
            fs::rename(dir, bin2.join(dir.file_name().unwrap())).map_err(|e| e.to_string())
        });
        // a planned row changes while the archive is built: the Trash is never asked
        let err = run_paused(&t.home, &session("old"), &Disposal::Trash, &mut || {
            change(&t.home, t.old[0]);
        })
        .unwrap_err();
        assert!(err.is::<Changed>(), "{err:#}");
        assert_eq!(moves.get(), 0);
        assert!(t.untouched());
        // nor when a late manifest cannot be read, which is found out before the move
        let mut late = 0;
        let err = run_paused(&t.home, &session("old"), &Disposal::Trash, &mut || {
            let store = Store::open(&t.home).unwrap();
            let (id, manifest) = old_command(&store, "late", b"listed\n");
            late = id;
            fs::write(blob_file(&t.home, &manifest), b"not zstd at all").unwrap();
        })
        .unwrap_err();
        assert!(err.is::<Refused>(), "{err:#}");
        assert_eq!(moves.get(), 0);
        assert!(!t.home.join(BUILD_DIR).exists());
        sql(&t.home)
            .execute("DELETE FROM actions WHERE id = ?1", params![late])
            .unwrap();
        // left alone, the same prune goes through and the archive in the Trash is whole
        let out = run(&t.home, &session("old"), &Disposal::Trash).unwrap();
        assert_eq!(moves.get(), 1);
        assert!(out.pruned);
        assert_eq!(out.archive_kept_in, "trash");
        assert_eq!(out.archive_path, None);
        assert_eq!(ids(&t.home), [t.new]);
        let archive = bin.join(out.archive_name.unwrap());
        assert_eq!(ids(&archive), t.old);
        assert!(
            OLD.iter()
                .all(|b| stored(&archive, b) && !stored(&t.home, b))
        );
        assert!(!t.home.join(BUILD_DIR).exists());
    }

    #[test]
    fn a_trash_failure_offers_permanent_at_the_command_line_only() {
        let t = home();
        // no stand-in is set, so the move to the Trash fails before the real one is touched
        let err = run(&t.home, &session("old"), &Disposal::Trash).unwrap_err();
        let r = err.downcast_ref::<Refused>().expect("a refusal");
        assert!(r.0.contains("could not be moved to the"), "{r}");
        assert!(r.0.contains("Nothing was pruned"), "{r}");
        assert!(
            r.0.ends_with("Run again with --permanent to delete without an archive"),
            "{r}"
        );
        assert!(t.untouched());
        // the automatic check asks for the same prune without that advice
        let store = open(&t.home).unwrap();
        let plan = plan(&store, &session("old")).unwrap();
        let err = apply_with_advice(&store, &plan, &Disposal::Trash, PermanentAdvice::Withhold)
            .unwrap_err();
        let r = err.downcast_ref::<Refused>().expect("a refusal");
        assert!(r.0.contains("could not be moved to the"), "{r}");
        assert!(!r.0.contains("permanent"), "{r}");
        drop(store);
        assert!(t.untouched());
    }

    #[test]
    fn an_archive_copied_to_another_file_system_is_whole_and_removed_when_the_prune_stops() {
        let _r = Reset;
        seam::COPY.with(|c| c.set(true));
        let t = home();
        let mut seen = Vec::new();
        let err = run_paused(&t.home, &session("old"), &t.folder(), &mut || {
            seen = entries(&t.keep);
            let archive = t.keep.join(&seen[0]);
            assert_eq!(ids(&archive), t.old);
            assert!(OLD.iter().all(|b| stored(&archive, b)));
            change(&t.home, t.old[1]);
        })
        .unwrap_err();
        assert!(err.is::<Changed>(), "{err:#}");
        assert_eq!(seen.len(), 1);
        assert!(t.untouched(), "the copy is removed again");
        // a folder that took the archive's name meanwhile is never written into or removed
        let src = t.dir.path().join("src").join("footprints-pruned-taken");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("ledger.db"), "x").unwrap();
        let taken = t.keep.join("footprints-pruned-taken");
        fs::create_dir_all(&taken).unwrap();
        fs::write(taken.join("someone elses"), "x").unwrap();
        assert!(place(&src, &t.keep).is_err());
        assert_eq!(entries(&taken), ["someone elses"]);
        fs::remove_dir_all(&taken).unwrap();
        // without the change the copy stays and is as private as the data folder
        let out = run(&t.home, &session("old"), &t.folder()).unwrap();
        let archive = out.archive_path.unwrap();
        assert_eq!(ids(&archive), t.old);
        assert!(OLD.iter().all(|b| stored(&archive, b)));
        assert!(archive.join("README.txt").exists());
        assert!(!t.home.join(BUILD_DIR).exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode(&archive), 0o700);
            assert_eq!(mode(&archive.join("ledger.db")), 0o600);
            assert_eq!(mode(&archive.join("blobs")), 0o700);
        }
    }

    #[test]
    fn copy_dir_copies_a_tree_privately() {
        let dir = tempfile::tempdir().unwrap();
        let from = dir.path().join("from");
        fs::create_dir_all(from.join("blobs/ab")).unwrap();
        let files: [(&str, &[u8]); 3] = [
            ("ledger.db", b"the ledger\n"),
            ("README.txt", b"read me\n"),
            ("blobs/ab/cdef", b"\x00\x01 a blob"),
        ];
        for (rel, bytes) in files {
            fs::write(from.join(rel), bytes).unwrap();
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            // a source left readable by everyone
            for rel in ["", "blobs", "blobs/ab"] {
                fs::set_permissions(from.join(rel), fs::Permissions::from_mode(0o755)).unwrap();
            }
            for (rel, _) in files {
                fs::set_permissions(from.join(rel), fs::Permissions::from_mode(0o644)).unwrap();
            }
        }
        let to = dir.path().join("other").join("to");
        copy_dir(&from, &to).unwrap();
        for (rel, bytes) in files {
            assert_eq!(fs::read(to.join(rel)).unwrap(), bytes, "{rel}");
        }
        assert_eq!(entries(&to), ["README.txt", "blobs", "ledger.db"]);
        assert_eq!(entries(&to.join("blobs/ab")), ["cdef"]);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
            for rel in ["", "blobs", "blobs/ab"] {
                assert_eq!(mode(&to.join(rel)), 0o700, "{rel}");
            }
            for (rel, _) in files {
                assert_eq!(mode(&to.join(rel)), 0o600, "{rel}");
            }
        }
        // the source is left as it was
        for (rel, bytes) in files {
            assert_eq!(fs::read(from.join(rel)).unwrap(), bytes, "{rel}");
        }
    }

    #[test]
    fn a_kept_action_with_a_manifest_nobody_can_read_stops_any_delete() {
        let t = home();
        let (cmd, manifest) = old_command(&Store::open(&t.home).unwrap(), "cmds", OLD[0]);
        let damaged = zstd::encode_all(&b"not the manifest"[..], 3).unwrap();
        fs::write(blob_file(&t.home, &manifest), damaged).unwrap();
        let store = open(&t.home).unwrap();
        // the old session's copies would be deleted while action `cmd` stays
        let err = plan(&store, &session("old")).unwrap_err();
        let r = err.downcast_ref::<Refused>().expect("a refusal");
        assert!(r.0.starts_with(&format!("action #{cmd} stays")), "{r}");
        assert!(r.0.contains("Nothing was pruned"), "{r}");
        assert!(r.0.contains(&format!("`footprints show {cmd}`")), "{r}");
        // pruning that action as well is the way out
        let both = plan(&store, &everything()).unwrap();
        assert_eq!(both.actions.len(), 4);
        // a manifest that is not in the store at all names nothing, as before
        fs::remove_file(blob_file(&t.home, &manifest)).unwrap();
        let p = plan(&store, &session("old")).unwrap();
        assert_eq!(p.actions, t.old);
        assert_eq!(p.freed_blobs.len(), 4);
    }

    #[test]
    fn a_prune_that_deletes_no_copy_goes_ahead_beside_an_unreadable_manifest() {
        let t = home();
        let store = Store::open(&t.home).unwrap();
        let (_, manifest) = old_command(&store, "cmds", OLD[0]);
        let mut n = Action::new("demo", "net", crate::store::Kind::Network, "https://x.test");
        n.time_ms = now_ms() - 3 * DAY_MS;
        let net = store.insert(&n).unwrap();
        drop(store);
        fs::write(blob_file(&t.home, &manifest), b"not zstd at all").unwrap();
        let out = run(&t.home, &session("net"), &t.folder()).unwrap();
        assert!(out.pruned);
        assert_eq!(out.plan.actions, [net]);
        assert!(out.plan.freed_blobs.is_empty());
        assert!(OLD.iter().all(|b| stored(&t.home, b)));
    }
}
