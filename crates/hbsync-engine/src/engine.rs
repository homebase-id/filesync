//! The sync loop for one sync root.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hbsync_local::{
    CatchUp, Debounce, LocalObserver, ScanOptions, ScanReport, look_again, rescan_dirs, scan,
};
use hbsync_remote::Remote;
use hbsync_state::{DirtyCursor, FolderKind, Mark, StateDb, StateError, keys};
use hbsync_types::activity::Synced;
use hbsync_types::{NodeId, Role};

use crate::activity::{self, Counters};
use crate::adopt::adopt;
use crate::drive::Drive;
use crate::error::EngineError;
use crate::exec::{
    AsideOutcome, ExecConfig, Executor, Stopped, record_dirs, recover, recover_aside,
    recover_placements,
};
use crate::feed::FeedReport;
use crate::folder::FolderCtx;
use crate::holding::{HeldDeletes, HoldOut};
use crate::reconcile::{Conflict, DeleteGuard, Op, Options, Plan, reconcile_with_known};
use crate::refused::FolderRefusals;
use crate::root::{RootError, SyncRoot};
use crate::scope::Scope;
use crate::view;
use crate::waiting::{Unread, Waited};

/// Start-up's pull is the first sync's if the local catch-up ended within this of it.
const FRESH_PULL: Duration = Duration::from_secs(2);

#[derive(Debug, Clone)]
pub struct EngineConfig {
    /// The folder the engine syncs.
    pub folder: FolderCtx,
    pub exec: ExecConfig,
    /// Shown in conflict-copy names.
    pub device: String,
    /// Plan/execute rounds per sync before giving the rest to the next sync.
    pub max_rounds: usize,
    /// Dirty nodes planned per round.
    pub batch: usize,
    /// The mass-delete guard's settings, as each plan takes them.
    pub guard: DeleteGuard,
    /// How long a download's first mismatch holds it back ([`crate::refused::STRUCK_FOR`];
    /// none in tests whose syncs are milliseconds apart).
    pub struck_for: Duration,
    /// Tests: every plan from a narrow view ([`view::build_narrow`]) is checked against one
    /// from whole folders ([`view::build_input`]).
    #[cfg(feature = "testkit")]
    pub check_narrow: bool,
    /// Tests: called between a round's plan and its clearing of the dirty marks.
    #[cfg(feature = "testkit")]
    pub after_plan: Option<crate::testkit::AfterPlan>,
    /// Tests: called between a sweep's reading of the guard's counts and its first page.
    #[cfg(feature = "testkit")]
    pub after_counts: Option<crate::testkit::AfterPlan>,
}

impl EngineConfig {
    pub fn new(root: &Path, device: &str) -> Self {
        EngineConfig {
            folder: FolderCtx::new(root),
            exec: ExecConfig::default(),
            device: device.to_owned(),
            max_rounds: 8,
            batch: 20_000,
            guard: DeleteGuard::default(),
            struck_for: crate::refused::STRUCK_FOR,
            #[cfg(feature = "testkit")]
            check_narrow: false,
            #[cfg(feature = "testkit")]
            after_plan: None,
            #[cfg(feature = "testkit")]
            after_counts: None,
        }
    }
}

/// What start-up did.
#[derive(Debug)]
pub struct StartupReport {
    /// How the local side caught up (journal or full walk).
    pub local: CatchUp,
    /// The first sync after both catch-ups; its `feed` is start-up's pull.
    pub sync: SyncReport,
}

/// What one sync did.
#[derive(Debug, Default)]
pub struct SyncReport {
    pub feed: FeedReport,
    pub rounds: usize,
    pub ops_done: usize,
    pub skipped: Vec<(Op, crate::exec::Skip)>,
    pub failed: Vec<(Op, String)>,
    /// Deletes held by the mass-delete guard, waiting for confirmation.
    pub held: Vec<Op>,
    pub conflicts: Vec<Conflict>,
    /// Nodes still dirty at the end (deferred, failed or held).
    pub pending: u64,
    /// Local items recognized as copies of remote nodes (no transfer needed).
    pub adopted: usize,
    /// Stopped on request ([`Engine::set_stop`]) before the end: what was done is in the
    /// report, the rest stays dirty.
    pub stopped: bool,
    /// What was done, for people, oldest first (also kept in the state DB).
    pub synced: Vec<Synced>,
    /// The drive is out of storage: uploads wait until there is room.
    pub full: bool,
    /// What moved out of a read-only folder (sync semantics §13), to keep what changed here:
    /// where it was in the folder, and where it went.
    pub moved_out: Vec<(String, PathBuf)>,
    /// Operations not sent because the drive refused them as they are ([`crate::refused`]),
    /// with why: they wait for a change, an hour, or Sync now.
    pub refused: Vec<(Op, String)>,
    /// Files here not hashed yet (locked, being written, unreadable) that other changes wait
    /// for (sync semantics §6.3), as paths, with why they couldn't be read.
    pub waiting: Vec<(String, String)>,
    /// Files here that this sync tried to read and couldn't (locked, unreadable; unchanged
    /// since the scan that couldn't either): not synced till they can be read, by a later
    /// sync (nothing tells when: whoever runs the syncs tries again).
    pub unread: Vec<Unread>,
    /// Large files here not hashed yet, written a moment ago, that nothing else waits for:
    /// not read by this sync (still being written, maybe), for a later one to read.
    pub young: Vec<NodeId>,
    /// What is in the folder's `.hbsync/aside` that this device can't place (its state DB lost
    /// or replaced since, say), as paths in the folder: left there, for the user to look at and
    /// delete. Each sync's recovery lists them all again.
    pub left_aside: Vec<String>,
    /// Work is left that another try may do: the sweep was cut short by the round limit, or
    /// operations were skipped or failed with nodes still pending. Deletes held for a
    /// confirmation never count: another try doesn't let them through.
    pub unfinished: bool,
    /// The work left isn't tried again before this, the soonest of: writes on their way to
    /// another identity's drive (their server is asked again no sooner), a download's second
    /// look ([`crate::refused::STRUCK_FOR`]).
    pub not_before: Option<Duration>,
    /// How many items have a change on its way to another identity's drive at the sync's
    /// end, or held with those: sent, or to be, and not taken there yet. Among `pending`.
    pub on_their_way: u64,
    /// The folder is another identity's share, read-only as a whole (it doesn't write to
    /// what is shared, [`crate::FolderCtx::writes`]), and they share something in it for
    /// editing: it would sync both ways where the folder wrote.
    pub editable: bool,
    /// Nothing was planned: an item at the top of the drive has the name of the folder of
    /// shares, which is to give way first ([`Engine::yield_shares`]). The folder is opened
    /// again ([`SyncRoot::place_shares`]).
    pub in_the_way: bool,
}

impl SyncReport {
    pub fn is_idle(&self) -> bool {
        self.ops_done == 0 && self.pending == 0
    }

    /// Adds a later sync's report to this one: counts and lists add up, `held`, `pending`,
    /// `unread`, `young`, `left_aside` and `unfinished` are the later sync's.
    pub fn absorb(&mut self, later: SyncReport) {
        self.feed += later.feed;
        self.rounds += later.rounds;
        self.ops_done += later.ops_done;
        self.skipped.extend(later.skipped);
        self.failed.extend(later.failed);
        self.held = later.held;
        self.conflicts.extend(later.conflicts);
        self.pending = later.pending;
        self.adopted += later.adopted;
        self.stopped = later.stopped;
        self.synced.extend(later.synced);
        self.full = later.full;
        self.moved_out.extend(later.moved_out);
        self.refused.extend(later.refused);
        self.waiting.extend(later.waiting);
        self.unread = later.unread;
        self.young = later.young;
        self.left_aside = later.left_aside;
        self.unfinished = later.unfinished;
        self.not_before = crate::time::sooner(self.not_before, later.not_before);
        self.on_their_way = later.on_their_way;
        self.editable = later.editable;
    }
}

/// What else may stay dirty, at most, for held deletes to leave the dirty set: it is planned
/// alone once more at the end of the sync, to see that its view doesn't reach them.
const LEFTOVERS_MAX: usize = 1_000;

/// What a folder holds of the drive (sync semantics §12), from its kind as set up.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    Main,
    Role(Role),
    Desktop,
}

/// The name a computer's Desktop folder takes from `name` (the computer's): [`valid_desktop_name`],
/// else `Computer`.
pub(crate) fn desktop_name(name: &str) -> String {
    valid_desktop_name(name).unwrap_or_else(|| "Computer".into())
}

/// `name` as a computer's Desktop folder can have it: in NFC, one the drive takes (not empty,
/// `.` or `..`, no `/` or NUL, 255 bytes at most), not this client's own (`.hbsync…`, any case)
/// and not junk (§10: other computers wouldn't show it); `None` if it can't.
pub fn valid_desktop_name(name: &str) -> Option<String> {
    use hbsync_platform::name::{check_remote_name, nfc, starts_caseless};
    let name = nfc(name.trim());
    let ours = starts_caseless(&name, hbsync_local::STATE_DIR);
    (check_remote_name(&name).is_ok() && !ours && !hbsync_local::is_junk(&name)).then_some(name)
}

/// Records `scope` as the folder's, if it is new (§12). A new scope changes what is in view
/// remotely only: no walk. The folders it or the last one left out are planned again from
/// their tops, which brings what is in them: what this device holds there goes, what comes
/// into view comes.
fn new_scope(s: &hbsync_state::Store<'_>, scope: &Scope) -> Result<(), StateError> {
    let fingerprint = scope.fingerprint();
    let last = s.get_kv(keys::SCOPE)?;
    if last.as_deref() != Some(fingerprint.as_str()) {
        let last = last.as_deref().map(Scope::outside_of).unwrap_or_default();
        last.union(&scope.outside)
            .try_for_each(|n| s.folder().mark_dirty(*n))?;
        s.folder().set_kv(keys::SCOPE, &fingerprint)?;
    }
    Ok(())
}

/// The state DB as [`crate::pages::OwnPages`] reads it: a read transaction a query.
struct DbPages<'a>(&'a mut StateDb);

impl crate::pages::PageStore for DbPages<'_> {
    type Mark = Mark;
    type Error = StateError;
    fn marks_of(&mut self, nodes: &[NodeId]) -> Result<Vec<Mark>, StateError> {
        self.0.read(|s| {
            let mut marks = Vec::new();
            for &node in nodes {
                marks.extend(s.dirty_mark(node)?);
            }
            Ok(marks)
        })
    }
    fn marks_under(&mut self, folder: NodeId, limit: usize) -> Result<Vec<Mark>, StateError> {
        self.0.read(|s| s.dirty_marks_under(folder, limit))
    }
    fn folders_in(&mut self, folder: NodeId) -> Result<Vec<NodeId>, StateError> {
        self.0.read(|s| s.base_child_folders(folder))
    }
}

pub struct Engine {
    db: StateDb,
    drive: Arc<Drive>,
    /// The drive's remote as this engine writes to it ([`Scope::remote`]).
    remote: Arc<dyn Remote>,
    cfg: EngineConfig,
    scan_opts: ScanOptions,
    /// Where the sweep over the dirty set stopped when the last sync hit its round limit.
    sweep_after: Option<DirtyCursor>,
    /// What pages wait for, to plan as pages of their own, each once a sweep
    /// ([`crate::pages::OwnPages`]).
    own_pages: crate::pages::OwnPages,
    /// Set by the caller to stop a sync between operations.
    stop: Arc<AtomicBool>,
    /// The guard's held deletes (§7).
    held: HeldDeletes,
    /// How far the current sync is.
    progress: Arc<Counters>,
    /// The last sync was cut short (its round limit, a stop, a failure) with work left: the
    /// next one goes on where it stopped, and with its counts ([`Engine::goes_on`]).
    goes_on: bool,
    /// Nodes whose placement records the current sync pass rescanned for: each once (a file
    /// that can't be hashed yet isn't read again every round).
    rescanned: std::collections::HashSet<NodeId>,
    /// The folders a look after a run left as they were ([`look_again`]), for the
    /// observer's next look ([`Engine::observe`]).
    left: std::collections::BTreeSet<hbsync_platform::RelPath>,
    /// The files here not hashed yet that something waits for, read again and told
    /// ([`SyncReport::waiting`]).
    waited: Waited,
    /// What a sync that failed had done before ([`Engine::take_unreported`]).
    unreported: Option<SyncReport>,
    /// The folder's refusals ([`crate::refused`]).
    refusals: FolderRefusals,
    /// The writes to another identity's drive that were on their way, or held, in this sync
    /// so far ([`Executor::with_on_their_way`]): from none at each sync's start.
    on_their_way: crate::exec::OnTheirWay,
    /// The items a new file's refusal got an id of their own for
    /// (`Executor::sent_under_an_id_of_its_own`), each till a create of it is written: one
    /// refused again before that gets no other. This engine's: empty when it starts.
    sent_again: std::collections::HashSet<NodeId>,
    /// [`SyncReport::editable`] as last looked up; `None`: not yet. Looked up again after a
    /// sync that planned something (a change of what may be changed marks its node).
    editable: Option<bool>,
    /// Whether this engine has looked at the folder writing or not since it last ran
    /// ([`Engine::apply_writes_change`]).
    writes_applied: bool,
    /// What the folder holds of the drive, as set up ([`FolderKind`]).
    part: Part,
    /// A sync plans nothing while the folder of shares is to give way
    /// ([`Engine::yield_shares`]).
    yields: bool,
    /// The main folder's scope as configured, before what this device's other folders hold
    /// is left out of it too ([`Engine::follow_folders`]).
    given: Arc<Scope>,
}

impl std::fmt::Debug for Engine {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Engine")
            .field("root", &self.cfg.folder.root)
            .finish()
    }
}

impl Engine {
    /// The engine of the folder `root`, on its account's `drive` ([`Engine::new`]), which
    /// must keep its state in the same DB.
    pub fn open(root: &SyncRoot, drive: Arc<Drive>, cfg: EngineConfig) -> Result<Self, RootError> {
        let db = root.state()?;
        if !drive.same_file(&db) {
            return Err(RootError::State(StateError::Conflict(format!(
                "{}: its drive keeps its state in another DB",
                root.path().display()
            ))));
        }
        Ok(Engine::new(db, drive, cfg)?)
    }

    /// The engine of the folder `db` sees, on the account's `drive`. The folder's top (the
    /// state DB's) decides which part of the drive it syncs: `cfg`'s scope is kept only when
    /// it has that top. A top that can't be read fails the open: no other part of the drive
    /// stands in for it (a role folder run as the main folder would see its files gone from
    /// the drive, and the main folder's coming into it).
    pub fn new(
        mut db: StateDb,
        drive: Arc<Drive>,
        mut cfg: EngineConfig,
    ) -> Result<Self, StateError> {
        let (top, kind) = db.read(|s| {
            let kind = s.this_folder()?.and_then(|f| f.kind);
            Ok((s.coords()?.top, kind))
        })?;
        // A kind a newer client set up (or one that doesn't fit its top): not synced as any
        // this one knows.
        let part = match (kind, Role::of(top)) {
            (Some(FolderKind::Main), _) if top.is_root() => Part::Main,
            (Some(FolderKind::Role), Some(role)) => Part::Role(role),
            (Some(FolderKind::Desktop), None) if !top.is_root() => Part::Desktop,
            _ => {
                return Err(StateError::Conflict(
                    "a folder of a kind this version doesn't sync".into(),
                ));
            }
        };
        // Only a main folder syncs read-only (§13): a role folder or a Desktop makes its top on
        // the drive.
        if cfg.folder.read_only.is_some() && part != Part::Main {
            return Err(StateError::Conflict(
                "a role folder or a Desktop never syncs read-only".into(),
            ));
        }
        // Another identity's drive is never written from here (§13): synced both ways, every
        // change here would be a write it refuses.
        if drive.shared() && cfg.folder.read_only.is_none() {
            return Err(StateError::Conflict(
                "what another identity shares only syncs read-only".into(),
            ));
        }
        if cfg.folder.scope.top != top {
            cfg.folder.scope = Arc::new(Scope::of(top));
        }
        let given = Arc::clone(&cfg.folder.scope);
        let scan_opts = cfg.folder.scan_options();
        let remote = cfg.folder.scope.remote(drive.shared_remote());
        let mut engine = Engine {
            db,
            drive,
            remote,
            cfg,
            scan_opts,
            sweep_after: None,
            own_pages: Default::default(),
            stop: Arc::default(),
            held: HeldDeletes::new(),
            progress: Arc::default(),
            goes_on: false,
            rescanned: Default::default(),
            left: Default::default(),
            refusals: FolderRefusals::default(),
            on_their_way: crate::exec::OnTheirWay::default(),
            sent_again: Default::default(),
            editable: None,
            writes_applied: false,
            waited: Waited::default(),
            unreported: None,
            part,
            yields: false,
            given,
        };
        engine.follow_folders()?;
        Ok(engine)
    }

    /// This device's Desktop's folder on the drive, `top`, made, restored or joined
    /// ([`Drive::ensure_desktop`]), named as its DB says ([`keys::DESKTOP_NAME`], set by
    /// [`crate::root::SyncRoot::name_desktop`] whenever a name is given, the same one again
    /// too, over a rename made elsewhere; made under this folder's own name until then, and
    /// never renamed without it). A name not yet given the folder ([`keys::DESKTOP_NAMED`]) is
    /// given at the next sync on which the rename lands.
    fn ensure_desktop(&mut self, top: NodeId) -> Result<(), EngineError> {
        let (name, named) = self.db.read(|s| {
            Ok((
                s.get_kv(keys::DESKTOP_NAME)?,
                s.get_kv(keys::DESKTOP_NAMED)?,
            ))
        })?;
        let rename = name.is_some() && name != named;
        let name = name.unwrap_or_else(|| {
            let root = &self.cfg.folder.root;
            desktop_name(&root.file_name().unwrap_or_default().to_string_lossy())
        });
        if self.drive.ensure_desktop(top, &name, rename)? && rename {
            self.db
                .write(|s| s.folder().set_kv(keys::DESKTOP_NAMED, &name))?;
        }
        Ok(())
    }

    /// The main folder leaves out what this device's other folders hold (its own Desktop's
    /// folder: §12), as they are in the DB now: a folder added or removed since changes its
    /// scope, planned as any new scope ([`new_scope`]). Read at every round
    /// (one small read): a Desktop added while a sync runs is left out from its next round,
    /// so the main folder never copies the computer's own Desktop in; one not running takes
    /// it first thing when it starts.
    fn follow_folders(&mut self) -> Result<(), StateError> {
        if self.part != Part::Main {
            return Ok(());
        }
        let tops: Vec<NodeId> = self.db.read(|s| {
            Ok(s.folders()?
                .iter()
                .filter(|f| f.kind != Some(FolderKind::Main))
                .map(|f| f.top)
                .collect())
        })?;
        let outside: std::collections::BTreeSet<NodeId> =
            self.given.outside.iter().copied().chain(tops).collect();
        if outside == self.cfg.folder.scope.outside {
            return Ok(());
        }
        self.cfg.folder.scope = Arc::new(Scope {
            top: NodeId::ROOT,
            outside,
        });
        self.db.write(|s| new_scope(s, &self.cfg.folder.scope))
    }

    /// How far the current sync is, to show while it runs: started over at each sync, unless
    /// it goes on where the last one stopped ([`Engine::goes_on`]).
    pub fn progress(&self) -> Arc<Counters> {
        Arc::clone(&self.progress)
    }

    /// Whether the next sync goes on where the last one stopped: that one was cut short with
    /// work left, by its round limit (as a first upload larger than a sync's rounds take
    /// is), by a stop (a pause), or by failing (the drive out of reach). It keeps the last
    /// one's counts then, so what is shown doesn't start over with what is left (filesync
    /// #588). Not after a sync that ended by itself, with work left or not: what is tried
    /// again then is counted anew.
    pub fn goes_on(&self) -> bool {
        self.goes_on
    }

    /// Counts into `progress` from now on (shared with whoever shows it).
    pub fn set_progress(&mut self, progress: Arc<Counters>) {
        self.progress = progress;
    }

    /// A sync stops between operations while `stop` is set, with [`SyncReport::stopped`].
    /// What was done is kept; the rest stays dirty for a later sync.
    pub fn set_stop(&mut self, stop: Arc<AtomicBool>) {
        self.stop = stop;
    }

    /// Whether a sync that finds an item at the top of the drive under the name of the folder
    /// of shares plans nothing and says so ([`SyncReport::in_the_way`]), for its caller to
    /// have the folder of shares give way and open the folder again, instead of planning with
    /// the item masked (§10): masked, an item this device has synced that took the name on
    /// the drive would go from here, to come again once the name is free. Off at first: the
    /// item is masked, as it is where nothing gives way.
    pub fn yield_shares(&mut self, yields: bool) {
        self.yields = yields;
    }

    /// Lets the held deletes of `nodes` (those of [`SyncReport::held`] the user was shown)
    /// through, until they are done or undone (a delete waiting, for a file not hashed yet or
    /// another page's plan, lasts, and what was in such a folder goes with it:
    /// [`Plan::delete_waits`]). Deletes of
    /// other nodes are judged as before: one the user didn't see is never let through by a
    /// confirmation.
    pub fn confirm_deletes(&mut self, nodes: impl IntoIterator<Item = NodeId>) {
        self.held.confirm(nodes);
    }

    /// The nodes whose removal elsewhere is held as a removal of every synced file, till
    /// answered (sync semantics §7): among [`SyncReport::held`], the deletes here held so.
    pub fn held_wipes(&self) -> &std::collections::HashSet<NodeId> {
        self.held.wiped()
    }

    /// Puts back the held removals of `nodes` the user was shown (sync semantics §7, "Put them
    /// back"), as the drive has them now (read first: what it removed or changed since wins):
    /// - deleted here, live on the drive: its base goes, with what below it is gone here too,
    ///   so it comes down again (a newly ignored item: synced again where the drive has it).
    ///   What below it was moved elsewhere here keeps its base: the move goes on;
    /// - removed elsewhere, still here: restored on the drive from Recently deleted, and so is
    ///   what in it was removed apart before; what is gone for good there loses its base, so
    ///   it goes up again from here, also what the restore itself finds so; a folder gone for
    ///   good only once nothing synced below it waits in Recently deleted (till then it stays
    ///   held with what waits).
    ///
    /// The next sync does the rest; what a failure leaves is still held, and shown again.
    /// Costs a feed read, then one restore of them all: a request per wave and per thousand rows,
    /// and after it two reads per node restored ([`crate::held::after_restore`]). Returns how
    /// many it put back.
    ///
    /// In a read-only folder (§13) nothing is restored on the drive (it is another
    /// identity's, or this folder only follows it). One that writes there
    /// ([`crate::FolderCtx::writes`]) holds its own deletes, which are removals there: those
    /// are put back, each base forgotten so the item comes down again (no write to the
    /// drive, after a feed read); a removal made there stays held, to be confirmed, and where
    /// it put nothing back and left one such, that is the error. One that doesn't write holds
    /// only removals made there: refused.
    pub fn put_back(&mut self, nodes: &[NodeId]) -> Result<usize, EngineError> {
        let folder = &self.cfg.folder;
        let read_only = folder.read_only.is_some();
        if read_only && !folder.writes {
            return Err(EngineError::ReadOnly("nothing is put back on the drive"));
        }
        self.held
            .put_back(&mut self.db, &self.drive, nodes, &folder.scope, !read_only)
    }

    /// Waits up to `timeout` for the live changes `observer`'s watcher reports, and records
    /// them ([`LocalObserver::poll`]). `None` if nothing happened.
    pub fn observe(
        &mut self,
        observer: &mut LocalObserver,
        timeout: Duration,
    ) -> Result<Option<ScanReport>, StateError> {
        // Looked at with the watcher's word of what happened; without one, the caller's
        // walk sees it.
        let left = std::mem::take(&mut self.left);
        if observer.has_watcher() {
            observer.look_at(left);
        }
        observer.poll(&mut self.db, timeout, Debounce::default())
    }

    /// The engine's connection, for tests that set up what a crash leaves behind.
    #[cfg(feature = "testkit")]
    pub fn db(&mut self) -> &mut StateDb {
        &mut self.db
    }

    /// The account's drive: the feed, Recently deleted.
    pub fn drive(&self) -> &Arc<Drive> {
        &self.drive
    }

    pub fn config(&self) -> &EngineConfig {
        &self.cfg
    }

    pub fn scan_options(&self) -> &ScanOptions {
        &self.scan_opts
    }

    /// Start-up: the local catch-up (journal or walk, on its own connection to the state DB)
    /// and the remote feed run in parallel. Planning starts only when both are done, so nothing
    /// is uploaded while the local state is still unknown.
    pub fn start_up(
        &mut self,
        observer: &mut LocalObserver,
        date: &str,
    ) -> Result<StartupReport, EngineError> {
        self.apply_filter_change()?;
        let (drive, folder) = (Arc::clone(&self.drive), self.db.folder());
        let db = &mut self.db;
        let (local, feed) = std::thread::scope(|scope| {
            let local =
                scope.spawn(|| -> Result<CatchUp, EngineError> { Ok(observer.catch_up(db)?) });
            let feed = drive.pull(Some(folder));
            (local.join(), (feed, Instant::now()))
        });
        let local = local.map_err(|_| EngineError::Panic("local catch-up"))??;
        let (feed, pulled) = feed;
        let mut feed = feed?;
        // The first sync plans from that pull, unless a long local catch-up (a walk) made it
        // old: then what came meanwhile is pulled too.
        if pulled.elapsed() > FRESH_PULL {
            feed += drive.pull(Some(folder))?;
        }
        let sync = self.sync_with(date, Pull::Done(feed))?;
        Ok(StartupReport { local, sync })
    }

    /// In a folder synced from another identity's drive, the files this identity may change
    /// are read-only on disk or not by whether the folder writes there
    /// ([`FolderCtx::keeps_read_only`]). Where that changed since the folder last ran (the
    /// app was given the permission to send to other identities, or lost it), each of them is
    /// planned again, and put right as its plan finds nothing else to do
    /// ([`Engine::put_read_only_right`]). In one transaction with the new value, so a crash
    /// can't skip it. Asked once an engine, at its first sync: one read of a setting where
    /// nothing changed.
    fn apply_writes_change(&mut self) -> Result<(), StateError> {
        if self.cfg.folder.read_only.is_none() {
            return Ok(());
        }
        if self.writes_applied {
            return Ok(());
        }
        let writes = self.cfg.folder.writes;
        self.db.write(|s| {
            if s.get_kv(keys::WRITES)?.is_some() == writes {
                return Ok(());
            }
            s.folder().mark_writable_dirty()?;
            match writes {
                true => s.folder().set_kv(keys::WRITES, "1"),
                false => s.folder().delete_kv(keys::WRITES),
            }
        })?;
        self.writes_applied = true;
        Ok(())
    }

    /// The read-only bit of the files of `clean` (nodes a plan found nothing to do for) put
    /// as the folder keeps it ([`FolderCtx::keeps_read_only`]): a file placed read-only that
    /// this identity may change since (its share turned to editing, or the folder writes
    /// now) is made writable, and the other way round. A change of what may be done with a
    /// file marks its node dirty ([`hbsync_state::AccountTx::set_writable`]), so it is
    /// planned, and told clean where nothing else changed.
    ///
    /// Only in a folder synced from another identity's drive. Where it doesn't write, only
    /// for a file the drive says may be changed (writable here, if at all, since the folder
    /// wrote): the rest stay as they are, one there from before files were placed read-only
    /// too. A row read for each such node, a look at the file where it counts, and where
    /// the bit differs its change, with the file's row written again: the change moves the
    /// file's change time, which its fingerprint holds, and a scan would read and hash the
    /// file anew for it. Written again only where the file was, just before, exactly as its
    /// row has it: one changed since the last scan (a tag, a write that keeps its size and
    /// time) is the scan's to read, and its new change time taken with the old row would
    /// hide that change for good. Best effort: a file that can't be changed stays as it is.
    fn put_read_only_right(
        &mut self,
        clean: &std::collections::HashSet<NodeId>,
    ) -> Result<(), StateError> {
        let folder = &self.cfg.folder;
        if folder.read_only.is_none() || clean.is_empty() {
            return Ok(());
        }
        let files = self.db.read(|s| {
            let mut files = Vec::new();
            for node in clean {
                let writable = s.get_mirror(*node)?.is_some_and(|row| row.writable);
                if !folder.writes && !writable {
                    continue;
                }
                let here = s.local_by_node(*node)?;
                if let Some(here) = here.filter(|l| l.kind == hbsync_types::NodeKind::File) {
                    files.push((here, writable));
                }
            }
            Ok(files)
        })?;
        let mut changed = Vec::new();
        for (row, writable) in files {
            let at = row.path.to_native(&folder.root);
            let read_only = folder.keeps_read_only(writable);
            if hbsync_platform::ops::is_read_only(&at) == read_only {
                continue;
            }
            let fp = row.fingerprint;
            let as_scanned = hbsync_platform::stat(&at).is_ok_and(|meta| meta.fingerprint() == fp);
            if !matches!(
                hbsync_platform::ops::set_read_only(&at, read_only),
                Ok(true)
            ) {
                continue;
            }
            // As it is now, where it was as its row has it and nothing but its change time
            // moved (else the row stays, and the scan looks at the file).
            if as_scanned
                && let Ok(meta) = hbsync_platform::stat(&at)
                && fp.same_bytes(&meta)
            {
                changed.push(hbsync_state::LocalRow {
                    fingerprint: meta.fingerprint(),
                    ..row
                });
            }
        }
        if changed.is_empty() {
            return Ok(());
        }
        self.db
            .write(|s| changed.iter().try_for_each(|row| s.folder().put_local(row)))
    }

    /// Prepares for a filter that changed since the last run (§10): items may have come into
    /// view or left it, which no journal reports, so the next catch-up walks the whole tree and
    /// every node is planned again. Returns whether the filter changed. In one transaction with
    /// the new fingerprint, so a crash can't skip it.
    pub fn apply_filter_change(&mut self) -> Result<bool, StateError> {
        let fingerprint = self.cfg.folder.filter.fingerprint();
        self.db.write(|s| {
            new_scope(s, &self.cfg.folder.scope)?;
            if s.get_kv(keys::FILTER)?.as_deref() == Some(fingerprint.as_str()) {
                return Ok(false);
            }
            s.folder().delete_kv(keys::JOURNAL_CURSOR)?;
            s.folder().mark_synced_dirty()?;
            s.folder().set_kv(keys::FILTER, &fingerprint)?;
            Ok(true)
        })
    }

    /// Whether an item at the top of the folder's part of the drive (as the DB has it) has the
    /// name of a folder that holds what other identities share, and is masked by it (§10): the
    /// folder of shares is to give way ([`SyncRoot::place_shares`], as the folder opens). One
    /// lookup by name a folder of shares; nothing is read without one.
    fn shares_in_the_way(&mut self) -> Result<bool, StateError> {
        let folder = &self.cfg.folder;
        if folder.filter.shared().is_empty() {
            return Ok(false);
        }
        self.db.read(|s| {
            // The names as they compare: such a name compares as itself.
            for key in folder.filter.shared() {
                let ci = folder.case_insensitive;
                if crate::root::drive_has(s, &folder.scope, &folder.root, key, ci)? {
                    return Ok(true);
                }
            }
            Ok(false)
        })
    }

    /// Where `node` is, for people: its local path, or else the path it had when last synced
    /// (a node deleted here). `None` for a node this device never had.
    pub fn path_of(&mut self, node: NodeId) -> Result<Option<String>, StateError> {
        self.db.read(|s| activity::path_of(s, node))
    }

    /// Where `node` is on the drive as the folder sees it, `/`-separated: for what isn't here
    /// (one a read-only folder leaves out, §13). `None` where its path doesn't reach the top.
    pub fn drive_path_of(&mut self, node: NodeId) -> Result<Option<String>, StateError> {
        self.db.read(|s| activity::drive_path_of(s, node))
    }

    /// A full local scan (tier C). The live observer does this incrementally in production.
    pub fn scan_local(&mut self) -> Result<ScanReport, EngineError> {
        Ok(scan(&mut self.db, &self.cfg.folder.root, &self.scan_opts)?)
    }

    /// Pulls remote changes, then plans and executes until nothing is left to do (or the
    /// round limit is hit). `date` (`YYYY-MM-DD`) is used for conflict-copy names.
    pub fn sync_once(&mut self, date: &str) -> Result<SyncReport, EngineError> {
        self.sync_with(date, Pull::Now)
    }

    /// [`Engine::sync_once`], reading the feed first only if `read` (asked for: sync now, a
    /// resume, a wake-up) or the account's picture isn't [`Drive::current`]: while the
    /// notifications are connected, the drive's changes reach the account through them, and
    /// this device's own writes are recorded from their answers.
    pub fn sync(&mut self, date: &str, read: bool) -> Result<SyncReport, EngineError> {
        self.sync_with(date, if read { Pull::Now } else { Pull::IfBehind })
    }

    /// What another identity shares isn't synced into this folder any more: the copy here
    /// is taken off this device (sync semantics §13, "A share that isn't synced here any
    /// more"). In order:
    ///
    /// 1. every file leaves the picture as one no longer shared ([`Drive::unshare_all`]);
    /// 2. the folder is walked, so what changed here is known as changed;
    /// 3. what the walk skipped moves out ([`Engine::move_out_unsynced`]);
    /// 4. it is synced without reading the drive (that would bring the files back), the
    ///    mass-delete guard not holding it, for as long as a sync does something and work
    ///    is left (a copy larger than one sync's rounds take).
    ///
    /// What was done: [`SyncReport::moved_out`] with what step 3 moved, `stopped` where a
    /// stop was asked ([`Engine::set_stop`]) before the end, at any step, `unfinished` where
    /// something stays that another try may take. Where it fails part of the way, what was
    /// done till then is [`Engine::take_unreported`]'s. Only for a read-only folder of another
    /// identity's drive: refused otherwise ([`EngineError::NotAShare`]), before anything is
    /// touched.
    pub fn end_share(&mut self, date: &str) -> Result<SyncReport, EngineError> {
        if self.cfg.folder.read_only.is_none() || !self.drive.shared() {
            return Err(EngineError::NotAShare);
        }
        let mut report = SyncReport::default();
        let stop = Arc::clone(&self.stop);
        let stopped = || stop.load(Ordering::Relaxed);
        // (A stop asked before it began touches nothing: the picture stays, and the share
        // syncs on from where it was if it is turned on again.)
        let scan = match stopped() || !self.drive.unshare_all()? {
            true => None,
            false => Some(self.scan_local()?),
        };
        let Some(scan) = scan.filter(|_| !stopped()) else {
            report.stopped = true;
            return Ok(report);
        };
        // The user's ignore rules for this folder are theirs too (in the client's state
        // folder, which the walk doesn't enter): moved out with what they kept here.
        let mut unsynced = scan.skipped;
        let rules = Path::new(hbsync_local::STATE_DIR).join(hbsync_local::IGNORE_FILE);
        if self.cfg.folder.root.join(&rules).is_file() {
            unsynced.push((rules, hbsync_local::SkipReason::Ignored));
        }
        report.moved_out = self.move_out_unsynced(unsynced);
        let allowed = std::mem::replace(&mut self.cfg.guard.allow, true);
        let synced = loop {
            match self.sync_with(date, Pull::Done(FeedReport::default())) {
                Ok(pass) => {
                    let more = pass.unfinished && !pass.stopped && pass.ops_done > 0;
                    report.absorb(pass);
                    if !more {
                        break Ok(());
                    }
                }
                // (What was done before it failed is kept for whoever tells it:
                // [`Engine::take_unreported`].)
                Err(e) => {
                    if let Some(pass) = self.unreported.take() {
                        report.absorb(pass);
                    }
                    break Err(e);
                }
            }
        };
        self.cfg.guard.allow = allowed;
        match synced {
            Ok(()) => Ok(report),
            Err(e) => {
                self.unreported = Some(report);
                Err(e)
            }
        }
    }

    /// Moves out of the read-only folder, to its out folder, what a walk of it skipped
    /// (`skipped`, a scan's) and isn't the client's own or a junk file: a link (moved as a
    /// link, never followed), a special file, a name the drive can't have, a folder on the
    /// junk list, and what the user's ignore rules keep on this device (a folder so kept as
    /// a whole). It is the user's, and
    /// a folder isn't removed over what its delete can't account for (§7). Not what lies in
    /// a folder made here: that one moves out whole by the sync that follows, with all in
    /// it where it is.
    ///
    /// Under the names an item moved out gets ([`moved_out_names`]), never over anything.
    /// (Not by the executor's move out: that one is ordered with the commits of the rows it
    /// moves, and these have none.) One that can't move stays, said in the log: the folder
    /// it is in stays with it. Each one's path in the folder, and where it is now.
    fn move_out_unsynced(
        &mut self,
        skipped: Vec<(PathBuf, hbsync_local::SkipReason)>,
    ) -> Vec<(String, PathBuf)> {
        use hbsync_local::SkipReason;
        let folder = &self.cfg.folder;
        let Some(out) = folder.read_only.as_deref() else {
            return Vec::new();
        };
        let from = folder
            .root
            .file_name()
            .unwrap_or_default()
            .to_string_lossy();
        let mut moved = Vec::new();
        for (rel, reason) in skipped {
            // (The client's own state stays; a junk file goes with its folder, a junk
            // folder keeps the folder it is in, §7, and may hold what was never synced: the
            // user's, moved.)
            let at = folder.root.join(&rel);
            let stays = match reason {
                SkipReason::Excluded => true,
                SkipReason::Junk => !at.symlink_metadata().is_ok_and(|meta| meta.is_dir()),
                _ => false,
            };
            if stays {
                continue;
            }
            // In a folder made here (no base): it leaves with that folder.
            let made_here = self.db.read(|s| {
                for above in rel.ancestors().skip(1) {
                    let above = hbsync_local::journal::relpath_prefix(above);
                    if above.is_root() {
                        break;
                    }
                    if let Some(node) = s.local_node_at(&above)?
                        && s.get_base(node)?.is_none()
                    {
                        return Ok(true);
                    }
                }
                Ok(false)
            });
            // (Its folder couldn't be told: it stays where it is, and its folder with it.)
            let made_here = made_here.unwrap_or_else(|e: StateError| {
                tracing::warn!("{}: it stays ({e})", rel.display());
                true
            });
            if made_here {
                continue;
            }
            let name = rel.file_name().unwrap_or_default().to_string_lossy();
            let to = crate::tree::moved_out_names(&name, &from).find_map(|candidate| {
                let to = out.join(candidate);
                // (Never onto what is there: a link there counts.)
                match to.symlink_metadata().is_ok() {
                    true => None,
                    false => Some(hbsync_platform::ops::rename_noreplace(&at, &to).map(|()| to)),
                }
            });
            match to {
                Some(Ok(to)) => {
                    // (The user's own there: writable, whatever bits it kept.)
                    hbsync_platform::ops::make_writable(&to);
                    tracing::info!("{}: moved out, to {}", rel.display(), to.display());
                    moved.push((rel.to_string_lossy().into_owned(), to));
                }
                Some(Err(e)) => tracing::warn!("{}: it can't move out ({e})", rel.display()),
                None => tracing::warn!("{}: no free name to move it out to", rel.display()),
            }
        }
        moved
    }

    /// [`Engine::sync_once`], with the feed read as `pulled` says.
    fn sync_with(&mut self, date: &str, pulled: Pull) -> Result<SyncReport, EngineError> {
        // What earlier syncs did is durable before this one puts anything back on disk
        // (unpark), and what this one did is when it ends, however it ends: a power cut loses
        // at most the sync in progress (sync semantics §8a).
        self.db.flush()?;
        self.apply_writes_change()?;
        self.on_their_way = crate::exec::OnTheirWay::default();
        let synced = self.sync_pass(date, pulled);
        // Best effort: a failure here leaves what was done undone in no way, and the next
        // sync's opening flush reports it.
        let _ = self.db.flush();
        synced
    }

    fn sync_pass(&mut self, date: &str, pulled: Pull) -> Result<SyncReport, EngineError> {
        let mut report = SyncReport::default();
        if !self.goes_on {
            self.progress.reset();
        }
        self.rescanned.clear();
        self.waited.new_pass();
        self.unreported = None;
        let since = self.drive.refusals();
        match self.sync_into(date, pulled, &mut report) {
            Ok(()) => {
                // Gone well (the folder shows idle): the refusal shown ends, one for want of
                // the key too ([`Drive::refused`]); a request that needs the key says so again.
                self.drive.succeeded(since, true);
                // An item under the folder of shares' name that was taken for leaving the
                // drive and stays on it (changed there meanwhile, or holding what isn't
                // leaving: only its base went) is in the way now: work left, and the next
                // sync has the folder of shares give way. One lookup, where one is there.
                // (A lookup that fails says the same: what the sync did is told either way.)
                if self.yields && !report.in_the_way && self.shares_in_the_way().unwrap_or(true) {
                    report.unfinished = true;
                }
                Ok(report)
            }
            // What it did before is told all the same (its conflicts: their copies are made):
            // [`Engine::take_unreported`]. Kept only when there is something to tell.
            Err(e) => {
                // Broken off (the drive out of reach, say), not ended by itself: the sync
                // that tries again goes on with the counts, if this one counted anything or
                // itself went on (it may have failed before it planned anything).
                self.goes_on |= self.progress.get().files_total > 0;
                // Refused: the account asks nothing more until the user acts ([`Drive::deny`]).
                self.drive.latch(e.refusal(), &e);
                self.drive.hold(e.retry_after());
                let tell = !(report.conflicts.is_empty()
                    && report.failed.is_empty()
                    && report.skipped.is_empty()
                    && report.left_aside.is_empty()
                    && report.moved_out.is_empty());
                self.unreported = tell.then_some(report);
                Err(e)
            }
        }
    }

    /// One sync, into `report`.
    fn sync_into(
        &mut self,
        date: &str,
        pulled: Pull,
        report: &mut SyncReport,
    ) -> Result<(), EngineError> {
        // The main folder leaves out what a folder added since holds, and takes back what one
        // removed held (and again at every round).
        self.follow_folders()?;
        // What a delete or a download left aside (a crash, an item that couldn't be put back or
        // read) is decided first, what it puts back read again where it is now. A listing of an
        // empty folder where nothing is.
        let aside = recover_aside(&mut self.db, &self.cfg.folder)?;
        report.left_aside = aside.unknown;
        if !aside.rescan.is_empty() {
            rescan_dirs(
                &mut self.db,
                &self.cfg.folder.root,
                &aside.rescan,
                &self.scan_opts,
            )?;
        }
        self.rescan_records()?;
        let placed = recover(&mut self.db, &self.cfg.folder)?;
        self.after_placements(placed, report)?;
        let folder = Some(self.db.folder());
        report.feed = match pulled {
            Pull::Done(feed) => feed,
            Pull::Now => self.drive.pull(folder)?,
            Pull::IfBehind => self.drive.catch_up(folder)?,
        };
        // A role folder's top on the drive, or this device's Desktop's: joined, restored, or
        // made (never read-only, §13: refused at the open).
        match self.part {
            Part::Role(role) => self.drive.ensure_role(role)?,
            Part::Desktop => self.ensure_desktop(self.cfg.folder.scope.top)?,
            Part::Main => {}
        }
        // Before anything is planned from what was read.
        if self.yields && self.shares_in_the_way()? {
            report.in_the_way = true;
            return Ok(());
        }
        report.adopted = adopt(&mut self.db, &self.cfg.folder)?;
        // What an earlier run held, or one the user answered since, is planned again.
        self.held.start(&mut self.db)?;
        // Once more if a plan reached the held deletes out of the dirty set: then they are
        // dirty again (and none out, so it ends).
        let (swept, cut, after) = loop {
            if let Some(after) = self.sweep(date, report)? {
                break after;
            }
        };
        // A sync cut short by the round limit leaves the rest of the sweep to the next one (the
        // node it stopped at may have gone clean meanwhile; the page query doesn't need it).
        self.sweep_after = after;
        report.pending = self.db.read(|s| s.pending_count())?;
        // Those of them whose change is on its way: still to do. (One that landed and came
        // back through the feed in a later round of this sync is done, and counts no more.)
        let on_their_way = self.on_their_way.nodes();
        if !on_their_way.is_empty() {
            report.on_their_way = self.db.read(|s| {
                let mut still = 0;
                for node in on_their_way {
                    still += u64::from(s.is_dirty(*node)?);
                }
                Ok(still)
            })?;
        }
        // Another identity's share that isn't written to: whether anything in it is shared
        // for editing (the product asks its owner to let it write then). One query of the
        // mirror, at an engine's first sync and after each that planned something.
        // (Another identity's drive is only ever synced read-only: [`Engine::new`].)
        if self.drive.shared() && !self.cfg.folder.writes {
            if self.editable.is_none() || report.rounds > 0 {
                self.editable = Some(self.db.read(|s| s.any_writable())?);
            }
            report.editable = self.editable.unwrap_or(false);
        }
        report.unfinished = !swept
            || (report.pending > 0 && !(report.skipped.is_empty() && report.failed.is_empty()));
        if report.ops_done > 0 || report.feed.deleted > 0 {
            // Ids of nodes gone everywhere.
            self.db.write(|s| s.account().collect_nodes())?;
        }
        // (After the last step that can fail: a sync that fails is decided where it does.)
        // Cut short with work left: the next sync goes on from there, with these counts. By
        // a stop (a pause; where the sweep's end came first too), if what it counted isn't
        // all done or pages were still to come; by its round limit, whatever it did: its
        // pages may hold only what waits (files sent, to settle once the drive tells them
        // back) with the rest behind them, or what an earlier sync counted and left undone.
        self.goes_on = match report.stopped {
            true => self.progress.any_left() || (cut && !swept),
            false => cut && (report.unfinished || self.progress.any_left()),
        };
        if !self.goes_on {
            self.progress.forget();
        }
        // Its writes changed other folders' parts of the drive (a move across them): their
        // engines look.
        let folder = self.db.folder();
        self.drive.wake_touched(&mut self.db, Some(folder));
        // Also when nothing ran: the drive is still full for this folder.
        report.full = self.drive.full();
        Ok(())
    }

    /// Plans and executes the dirty set, round after round, into `report`. Returns whether a
    /// sweep ended, whether it was cut short (by the round limit or a stop, not ending by
    /// itself) and where the last sweep stopped; `None` when a plan reached the held deletes
    /// out of the dirty set: then they are dirty again, and all is to be planned again. A sync
    /// that ends with nothing dirty but held deletes takes those out of the dirty set
    /// ([`crate::held`]).
    fn sweep(
        &mut self,
        date: &str,
        report: &mut SyncReport,
    ) -> Result<Option<(bool, bool, Option<DirtyCursor>)>, EngineError> {
        let (guarding, mut counts, computer) =
            self.held
                .begin_sweep(&mut self.db, self.cfg.guard, &self.cfg.folder.scope)?;
        let mut opts = Options {
            device: self.cfg.device.clone(),
            computer,
            date: date.to_owned(),
            guarding,
            taken: Arc::default(),
            piece: false,
        };
        #[cfg(feature = "testkit")]
        if let Some(after) = &self.cfg.after_counts {
            (after.0)();
        }
        // The dirty set is planned page by page in node id order and swept round after
        // round, across syncs, so nodes that stay dirty (deferred, failing) can't starve the
        // rest; held deletes leave it once nothing else is (`hold_out`). A sync stops after a
        // full sweep in which nothing was done.
        let mut after = self.sweep_after.take();
        let mut progress = false;
        let mut held: Vec<Op> = Vec::new();
        // What this sweep's pages hold, and of the last sweep, which ended with nothing done.
        let (mut hold_out, mut settled) = (HoldOut::default(), None);
        // Whether the sweep under way started at the first page (not the rest of the last
        // sync's): only such a one settles what is held.
        let mut whole = after.is_none();
        let mut swept = false;
        // Whether it ends cut short (the round limit, a stop), not by itself.
        let mut cut = false;
        self.own_pages.new_sweep();
        // The nodes pages of their own planned this sweep, by row id (8 bytes a node), sorted.
        let mut planned_own: Vec<i64> = Vec::new();
        // Rounds that planned something: a page whose nodes a page of their own planned this
        // sweep is passed over without one.
        let mut rounds = 0;
        // The sweep's last page was planned: it ends once what its pages wait for is planned
        // too, each as a page of its own (§6.5), or when the sync stops (round limit, a stop).
        let mut ending = false;
        loop {
            self.follow_folders()?;
            let stop = report.stopped || self.stop.load(Ordering::Relaxed);
            let go = rounds < self.cfg.max_rounds && !stop;
            if ending && (!go || self.own_pages.is_empty()) {
                // End of a sweep: what it held, and what waits now.
                ending = false;
                report.held = self.held.shown(std::mem::take(&mut held));
                (report.waiting, report.unread, report.young) = Default::default();
                self.waited.take_told().add_to(report);
                swept = true;
                after = None;
                self.own_pages.new_sweep();
                planned_own.clear();
                let page = std::mem::take(&mut hold_out);
                if !progress {
                    settled = whole.then_some(page);
                    break;
                }
                progress = false;
                whole = true;
                continue;
            }
            if !go {
                report.stopped |= stop;
                cut = true;
                break;
            }
            // What a page waits for (a folder it waits for with its dirty subtree; a clash
            // across pages) comes first: a page of its own, so a folder's delete goes as one
            // (§6.5). Else the sweep's next page. Each page with the guard's counts of what it
            // holds: counted again, in the same read, when they are stale
            // ([`HeldDeletes::recount`]).
            let own_page = self.next_own_page()?;
            if ending && own_page.is_none() {
                // What they waited for had nothing left to plan: the sweep ends.
                continue;
            }
            let (dirty, next, own, fresh, read) = self.db.read(|s| {
                let (dirty, next, own) = match own_page {
                    Some((page, piece)) => (page, after, Some(piece)),
                    None => {
                        let (dirty, next) = s.dirty_marks(after, self.cfg.batch)?;
                        (dirty, next, None)
                    }
                };
                // What a page of its own planned this sweep isn't planned again in it: its
                // plan stands (what it holds, what waits).
                let read = dirty.len();
                let dirty: Vec<Mark> = match own {
                    Some(_) => dirty,
                    None => dirty
                        .into_iter()
                        .filter(|m| planned_own.binary_search(&m.row()).is_err())
                        .collect(),
                };
                let fresh = match dirty.is_empty() {
                    true => None,
                    false => self.held.recount(s, &counts)?,
                };
                Ok((dirty, next, own, fresh, read))
            })?;
            if let Some(fresh) = fresh {
                self.held.recounted(&mut opts.guarding, &fresh);
                counts = fresh;
            }
            if !dirty.is_empty() {
                rounds += 1;
                report.rounds += 1;
                let done_before = report.ops_done;
                // A piece of a folder too big for a page doesn't wait for the folders above it
                // (`Options::piece`).
                opts.piece = own == Some(true);
                match self.plan_and_execute(&dirty, &opts, &mut hold_out, report)? {
                    Some(page) => {
                        // A node planned again counts as its last plan says (also what a
                        // folder's removal took along, held with it outside the page).
                        if !held.is_empty() {
                            let planned: std::collections::HashSet<NodeId> = dirty
                                .iter()
                                .map(|m| m.node)
                                .chain(page.iter().map(Op::node))
                                .collect();
                            crate::held::drop_replaced(&mut held, |op| op, &planned);
                        }
                        held.extend(page);
                    }
                    None => return Ok(None),
                }
                progress |= report.ops_done > done_before;
            }
            if own.is_some() {
                planned_own.extend(dirty.iter().map(|m| m.row()));
                planned_own.sort_unstable();
                planned_own.dedup();
                continue;
            }
            after = next;
            ending = read < self.cfg.batch;
        }
        if !swept {
            report.held = self.held.shown(held);
            self.waited.take_told().add_to(report);
        }
        if let Some(page) = settled
            && !report.stopped
        {
            self.hold_out(page, &opts)?;
        }
        Ok(Some((swept, cut, after)))
    }

    /// The next page of its own ([`crate::pages::OwnPages::next`]): one planned whole, more
    /// than a page directly in a folder, costs about 1 KB a node at its peak (measured: a flat
    /// folder of 100,000 items, 100 MB). A query a folder (two for one too big, three for one
    /// planned whole), one a node waiting together.
    fn next_own_page(&mut self) -> Result<Option<(Vec<Mark>, bool)>, EngineError> {
        Ok(self
            .own_pages
            .next(self.cfg.batch, &mut DbPages(&mut self.db))?)
    }

    /// Takes the held deletes of a sweep that did nothing out of the dirty set: unless what
    /// else stays dirty (refused, failing, waiting for a hash) is more than
    /// [`LEFTOVERS_MAX`], or its view, planned alone with them out, reaches them (then they
    /// are planned with it every sync, as before). Checked and written against the same dirty
    /// set: a mark that came meanwhile leaves them dirty.
    fn hold_out(&mut self, page: HoldOut, opts: &Options) -> Result<(), EngineError> {
        let out = page.nodes();
        if out.is_empty() {
            return Ok(());
        }
        let limit = out.len() + LEFTOVERS_MAX;
        let (dirty, _) = self.db.read(|s| s.dirty_marks(None, limit + 1))?;
        if dirty.len() > limit {
            return Ok(());
        }
        let rest: Vec<NodeId> = dirty
            .iter()
            .map(|m| m.node)
            .filter(|n| !out.contains(n))
            .collect();
        if !rest.is_empty() {
            self.plan_with(&rest, opts, Some(&out))?;
            if self.held.take_reached() {
                return Ok(());
            }
        }
        self.held.take_out(&mut self.db, page, dirty.len() as u64)?;
        Ok(())
    }

    /// What the placements' recovery did with their old versions aside: the folders it left
    /// to read again are, and what stays aside is told.
    fn after_placements(
        &mut self,
        placed: AsideOutcome,
        report: &mut SyncReport,
    ) -> Result<(), EngineError> {
        if !placed.rescan.is_empty() {
            let root = &self.cfg.folder.root;
            rescan_dirs(&mut self.db, root, &placed.rescan, &self.scan_opts)?;
        }
        if !placed.unknown.is_empty() {
            report.left_aside.extend(placed.unknown);
            report.left_aside.sort();
            report.left_aside.dedup();
        }
        Ok(())
    }

    /// Rescans the folders that downloads and folders being placed go into (their records), and
    /// those their nodes' items are in now (an old version a download replaced from another
    /// folder went aside), so recovery judges what is on disk: an item put in place but
    /// not committed has its row then, and a record is never dropped only because its item had
    /// none yet. Each record's folders once a sync pass. One query when there is no record.
    fn rescan_records(&mut self) -> Result<(), EngineError> {
        let rescanned = &mut self.rescanned;
        let dirs: Vec<hbsync_platform::RelPath> = self.db.read(|s| {
            let mut dirs = Vec::new();
            for p in s.all_placing()? {
                if rescanned.insert(p.base.node) {
                    dirs.extend(record_dirs(s, &p)?);
                }
            }
            Ok(dirs)
        })?;
        if !dirs.is_empty() {
            rescan_dirs(&mut self.db, &self.cfg.folder.root, &dirs, &self.scan_opts)?;
        }
        Ok(())
    }

    /// `plan` leaves the files here not hashed yet as they are (sync semantics §6.3): those
    /// that can be are read now ([`Waited::read`]), and `dirty` planned again if that hashed
    /// one or found another change. What still waits is told, by name.
    fn read_waiting(
        &mut self,
        plan: Plan,
        dirty: &[NodeId],
        opts: &Options,
    ) -> Result<Plan, EngineError> {
        let root = &self.cfg.folder.root;
        let mut plan = plan;
        // A file left to be hashed on send that isn't free to send (the drive has its node, or
        // something of its name: `view::file_content`) is read first, as one something waits
        // for: it is compared.
        let mut asked = plan.waiting.clone();
        asked.extend(self.db.read(|s| view::not_free(s, &plan.deferred))?);
        // Read now, a file left to be hashed on send too; and each of the others not hashed
        // yet, which only its own sync waits for.
        if !(asked.is_empty() && plan.unhashed.is_empty()) {
            let now = ScanOptions {
                hash_on_send: false,
                ..self.scan_opts.clone()
            };
            let unhashed = &plan.unhashed;
            if (self.waited).read(&mut self.db, root, &now, &asked, unhashed)? {
                plan = self.plan(dirty, opts)?;
            }
        }
        self.waited
            .tell(&mut self.db, &plan.waiting, &plan.unhashed)?;
        Ok(plan)
    }

    /// Plans `dirty` from a view of what the rules may need ([`view::build_narrow`]), again
    /// with the folders a plan judged in part covered whole, until a plan needs no more.
    fn plan(&mut self, dirty: &[NodeId], opts: &Options) -> Result<Plan, EngineError> {
        self.plan_with(dirty, opts, None)
    }

    /// [`Engine::plan`], noting whether a view reached the held deletes out of the dirty set,
    /// or `more` ([`crate::held::reaches`]; a read that fails counts as reached).
    fn plan_with(
        &mut self,
        dirty: &[NodeId],
        opts: &Options,
        more: Option<&std::collections::HashSet<NodeId>>,
    ) -> Result<Plan, EngineError> {
        let folder = &self.cfg.folder;
        let db = &mut self.db;
        let reconcile = |input: &crate::reconcile::Input, db: &mut StateDb| {
            reconcile_with_known(input, opts, folder.masking(), |id| {
                db.read(|s| s.knows_node(id)).unwrap_or(true)
            })
        };
        // Whether a view reached the held deletes out of the dirty set.
        let held = self.held.out();
        let reached = std::cell::Cell::new(false);
        let plan = view::plan_narrow(
            db,
            dirty,
            folder,
            |input: &crate::reconcile::Input, db: &mut StateDb| {
                let reaches =
                    |out, db: &mut StateDb| view::reaches_held(db, input, out).unwrap_or(true);
                reached.set(
                    reached.get()
                        || reaches(held, db)
                        || more.is_some_and(|more| reaches(more, db)),
                );
                reconcile(input, db)
            },
        )?;
        self.held.reached(reached.get());
        #[cfg(feature = "testkit")]
        if self.cfg.check_narrow {
            let input = db.read(|s| view::build_input(s, dirty, folder))?;
            assert_eq!(
                plan,
                reconcile(&input, db),
                "the narrow view plans as the whole one"
            );
        }
        Ok(plan)
    }

    /// What the last sync, which failed (stopped denied or unreachable, say), had done before:
    /// its conflicts are to be told all the same.
    pub fn take_unreported(&mut self) -> Option<SyncReport> {
        self.unreported.take()
    }

    /// Forgets the folder's refusals (Sync now): each refused operation is sent once more.
    pub fn clear_refused(&mut self) -> Result<(), StateError> {
        self.refusals.clear(&mut self.db)
    }

    /// Plans one page of dirty nodes and executes the plan. No feed read after it: each write
    /// is recorded from its answer (version, token, the server's time), and the notifications
    /// leave this device's own writes out. Returns the deletes the mass-delete guard held (into
    /// `hold_out`, those that may leave the dirty set at the end of the sync: [`crate::held`]).
    /// `None` when the plan reached the held deletes out of it: they are dirty again, nothing
    /// ran.
    fn plan_and_execute(
        &mut self,
        marks: &[Mark],
        opts: &Options,
        hold_out: &mut HoldOut,
        report: &mut SyncReport,
    ) -> Result<Option<Vec<Op>>, EngineError> {
        let dirty: Vec<NodeId> = marks.iter().map(|m| m.node).collect();
        // What an earlier round left placed (its operation failed after), as at the start of a
        // sync: no round places over a record it didn't write. One query when there is none.
        self.rescan_records()?;
        let placed = recover_placements(&mut self.db, &self.cfg.folder)?;
        self.after_placements(placed, report)?;
        let plan = self.plan(&dirty, opts)?;
        let plan = self.read_waiting(plan, &dirty, opts)?;
        if self.held.take_reached() {
            self.held.plan_again(&mut self.db)?;
            return Ok(None);
        }
        self.own_pages
            .add(&plan.waits_for_pages, &plan.waits_together);
        self.held.after_plan(&mut self.db, &plan, &dirty)?;
        #[cfg(feature = "testkit")]
        if let Some(after) = &self.cfg.after_plan {
            (after.0)();
        }
        // Held till answered: out of the dirty set at the end of the sync, if that is all.
        hold_out.add(&plan, &dirty, marks);
        let losers = crate::pages::clash_losers(&plan.conflicts, &dirty);
        report.conflicts.extend(plan.conflicts);
        let mut ops = plan.ops;
        let case_insensitive = self.cfg.folder.case_insensitive;
        let (refusals, taken) = self.refusals.take(
            &mut self.db,
            &mut ops,
            case_insensitive,
            self.cfg.struck_for,
        )?;
        report.refused.extend(taken.refused);
        // A download whose bytes didn't match once: left for a sync no sooner than its wait.
        for (op, wait) in taken.struck {
            report.not_before = crate::time::sooner(report.not_before, Some(wait));
            let why = "its bytes didn't match what the drive says: read again shortly";
            report
                .skipped
                .push((op, crate::exec::Skip::Waiting(why.into())));
        }
        // Each mark as the page read it: one made since (another engine's pull, an
        // announcement) may be of a change the plan didn't see, and stays. With the clearing,
        // a clash's loser outside the page the run is sent to rename is marked
        // ([`crate::pages::losers_sent`]): one mark per loser, and a plan of it in a later round.
        let clean: std::collections::HashSet<NodeId> = plan.clean.iter().copied().collect();
        let sent = crate::pages::losers_sent(losers, &ops);
        self.db.write(|s| {
            marks
                .iter()
                .filter(|m| clean.contains(&m.node))
                .try_for_each(|m| s.folder().clear_mark(*m))?;
            sent.iter().try_for_each(|n| s.folder().mark_dirty(*n))
        })?;
        self.put_read_only_right(&clean)?;
        if ops.is_empty() {
            return Ok(Some(plan.held));
        }
        // What moves out is told however the run ends (§13): it already moved.
        let mut moved_out = Vec::new();
        let exec = Executor::new(
            &mut self.db,
            self.remote.as_ref(),
            &self.cfg.folder,
            &self.cfg.exec,
        )
        .with_stop(Arc::clone(&self.stop))
        .with_progress(Arc::clone(&self.progress))
        .with_full(self.drive.full())
        .with_refusals(refusals)
        .with_on_their_way(std::mem::take(&mut self.on_their_way))
        .with_sent_again(&mut self.sent_again)
        .with_moved_out(&mut moved_out);
        self.refusals.running();
        let ran = exec.run(ops);
        report.moved_out.extend(moved_out);
        let exec = ran?;
        self.refusals.ran(exec.refused);
        self.on_their_way = exec.on_their_way;
        self.drive.absorb(exec.news);
        // What was done counts, and the folders it asks to look at are looked at, however
        // the run ended.
        report.ops_done += exec.done;
        report.skipped.extend(exec.skipped);
        report.failed.extend(exec.failed);
        report.not_before = crate::time::sooner(report.not_before, exec.not_before);
        report.synced.extend(exec.synced);
        if !exec.rescan.is_empty() {
            // (Not one end of a move: the observer's pass sees both, and is asked. Those
            // left for it already aren't read again meanwhile.)
            let root = &self.cfg.folder.root;
            let dirs: Vec<_> = (exec.rescan.iter())
                .filter(|d| !self.left.contains(*d))
                .cloned()
                .collect();
            if !dirs.is_empty() && look_again(&mut self.db, root, &dirs, &self.scan_opts)?.is_none()
            {
                self.left.extend(dirs);
            }
        }
        match exec.stopped {
            None => {}
            Some(Stopped::Requested) => {
                report.stopped = true;
                return Ok(Some(plan.held));
            }
            Some(stopped) => return Err(stopped.into()),
        }
        // A write the drive refused for its state: the next round plans from the feed read
        // now (the drive being behind, it is read whether the notifications run or not).
        if exec.news.behind {
            report.feed += self.drive.catch_up(Some(self.db.folder()))?;
        }
        Ok(Some(plan.held))
    }
}

/// Whether a sync reads the feed first.
enum Pull {
    /// Read just before (start-up): its report.
    Done(FeedReport),
    Now,
    /// Only if the account's picture isn't [`Drive::current`].
    IfBehind,
}

#[cfg(test)]
mod tests {
    use super::desktop_name;

    /// A computer's name the drive takes and the built-in filter syncs is kept, in NFC; any
    /// other gives `Computer`.
    #[test]
    fn a_desktop_is_named_as_the_drive_takes_it() {
        assert_eq!(desktop_name(" Work PC "), "Work PC");
        assert_eq!(desktop_name("Cafe\u{301}"), "Caf\u{e9}");
        for bad in [
            "",
            " ",
            ".",
            "..",
            "a/b",
            "a\0b",
            ".hbsync",
            ".HBSYNC-x",
            &"x".repeat(256),
            // Junk to the built-in filter, as files or folders.
            "x.part",
            "~$lab",
            "Thumbs.db",
            "$RECYCLE.BIN",
        ] {
            assert_eq!(desktop_name(bad), "Computer", "{bad:?}");
        }
    }
}
