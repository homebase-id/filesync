//! Live watching and the local observer that ties all local sources together.
//!
//! [`LiveWatcher`] turns OS notifications (inotify, FSEvents, ReadDirectoryChangesW via
//! `notify`) into debounced batches of touched folders. An overflow or a watcher error asks for
//! a full rescan, since events were lost.
//!
//! [`LocalObserver`] starts the watcher *before* catch-up, so a change made while catch-up runs
//! is seen by the watcher (and at worst handled twice, which is harmless). It rings a bell when
//! there is something to record, so its owner can block until then instead of polling.

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender, channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hbsync_platform::journal::ChangeJournal;
use hbsync_platform::{RelPath, journal::open_journal};
use hbsync_state::{StateDb, StateError, keys};
use notify::event::{AccessKind, AccessMode, CreateKind, ModifyKind, RemoveKind};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};

use crate::filter::Filter;
use crate::journal::{CatchUp, catch_up, relpath_prefix};
use crate::scan::{ScanOptions, ScanReport, Settle, rescan, rescan_dirs, rescan_entries, scan};

/// A coalesced set of changes from the watcher.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct WatchBatch {
    /// Folders to rescan: one an event named itself, or the folder of an entry whose name
    /// isn't valid.
    pub dirs: BTreeSet<RelPath>,
    /// Entries the events named, each looked at by itself where that is enough
    /// ([`crate::scan::rescan_entries`]).
    pub entries: BTreeSet<RelPath>,
    /// Events were lost (queue overflow, watcher error): rescan everything.
    pub rescan_all: bool,
    /// The batch ended with a quiet period, so no delivered event was left behind (one closed
    /// by `max_delay` may leave events queued for the next batch).
    pub drained: bool,
}

/// Timing of the debounce.
#[derive(Debug, Clone, Copy)]
pub struct Debounce {
    /// A batch is closed after this long without new events...
    pub quiet: Duration,
    /// ...or at the latest this long after its first event (a busy folder can't starve sync).
    pub max_delay: Duration,
}

impl Default for Debounce {
    fn default() -> Self {
        Debounce {
            quiet: Duration::from_millis(300),
            max_delay: Duration::from_secs(3),
        }
    }
}

/// Called from the watcher's thread when there is something to record (or the ignore rules
/// were touched, or a folder that holds what other identities share may have come or gone): at
/// most once until the next [`LocalObserver::poll`], however many events come meanwhile.
pub type Bell = Arc<dyn Fn() + Send + Sync>;

/// The watchers of folders that lie in another watched folder and are synced by themselves
/// (what other identities share, each in its folder in the main folder's folder of shares):
/// they take their events from that folder's one watcher, which is recursive and has them
/// anyway, and hold none of their own. One watch a folder then, where the OS watches folder by
/// folder (inotify held each of theirs twice), and nothing open below the folder they are in,
/// which Windows wouldn't let be renamed otherwise (filesync #414). Shared by the observer
/// that gives ([`Feed::Gives`]) and those that take ([`Feed::Takes`]).
///
/// One that takes stays through the giving watcher's going and coming (its folder opened
/// again): without one giving it has no watcher ([`LocalObserver::has_watcher`]: its owner
/// walks the folder meanwhile, woken for it), and once one gives it is told that events were
/// lost, for what changed in between.
#[derive(Clone, Default)]
pub struct Feeds(Arc<FeedsInner>);

#[derive(Default)]
struct FeedsInner {
    /// The watcher that gives, by its number; 0: none.
    giver: AtomicU64,
    /// How many take: `takers`' length, kept beside it so that an event costs the giving
    /// watcher's thread one load, and no lock, while none takes (the usual case).
    taking: AtomicUsize,
    /// Those that take, each by a number of its own.
    takers: Mutex<Vec<(u64, Arc<Sink>)>>,
    /// The last number given out.
    last: AtomicU64,
    /// When the last watcher that gave went, none giving since.
    went: Mutex<Option<Instant>>,
    /// How many notifications the giving watcher's thread has handled while any took
    /// ([`LiveWatcher::from`]: none in a while means it is idle, with none waiting behind
    /// others).
    handled: AtomicU64,
}

impl std::fmt::Debug for Feeds {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Feeds")
            .field("giver", &self.giver())
            .field("taking", &self.0.taking.load(Ordering::Relaxed))
            .finish()
    }
}

/// How a folder's watcher stands to [`Feeds`].
#[derive(Debug, Clone)]
pub enum Feed {
    /// It watches, and passes on what is theirs to those that take.
    Gives(Feeds),
    /// It holds no OS watcher: its events come from the one that gives, while one does.
    Takes(Feeds),
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// What tells a watcher's owner that events were lost.
fn events_lost() -> Event {
    Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan)
}

impl Feeds {
    fn takers(&self) -> std::sync::MutexGuard<'_, Vec<(u64, Arc<Sink>)>> {
        lock(&self.0.takers)
    }

    /// When the last watcher that gave went.
    fn went(&self) -> Option<Instant> {
        *lock(&self.0.went)
    }

    fn number(&self) -> u64 {
        self.0.last.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The watcher that gives, by its number; 0: none.
    fn giver(&self) -> u64 {
        self.0.giver.load(Ordering::SeqCst)
    }

    /// Passes on a notification of the watcher that gives as `giver`: to each that takes,
    /// what lies in its folder; to all, that events were lost. Not one of a watcher that
    /// doesn't give (yet, or any more: it may still send some as it stops).
    fn pass(&self, giver: u64, res: &notify::Result<Event>) {
        if self.0.taking.load(Ordering::Relaxed) == 0 {
            return;
        }
        self.0.handled.fetch_add(1, Ordering::Relaxed);
        // (What only reads is nobody's: dropped before it is copied, as each drops its own.)
        if matches!(res, Ok(event) if reads_only(&event.kind) && !event.need_rescan()) {
            return;
        }
        let takers = self.takers();
        if self.giver() != giver {
            return;
        }
        for (_, taker) in takers.iter() {
            let event = match res {
                Ok(event) if !event.need_rescan() => {
                    let within = |path: &&PathBuf| path.starts_with(&taker.told.root);
                    let paths: Vec<PathBuf> = event.paths.iter().filter(within).cloned().collect();
                    if paths.is_empty() {
                        continue;
                    }
                    Event {
                        kind: event.kind,
                        paths,
                        attrs: event.attrs.clone(),
                    }
                }
                // (An error isn't to be had twice: told as what it means.)
                _ => events_lost(),
            };
            taker.take(Ok(event));
        }
    }

    /// The watcher numbered `giver` ([`Feeds::number`]) gives from now on: those that take
    /// are told that events were lost (what changed while none gave), before it counts as
    /// giving.
    fn give(&self, giver: u64) {
        let takers = self.takers();
        for (_, taker) in takers.iter() {
            taker.take(Ok(events_lost()));
        }
        self.0.giver.store(giver, Ordering::SeqCst);
    }

    /// The watcher that gave as `giver` is gone. Unless another gives by now (the folder
    /// opened again, before the one before was let go), those that take are woken: they have
    /// no watcher.
    fn give_up(&self, giver: u64) {
        let takers = self.takers();
        let order = Ordering::SeqCst;
        let last = (self.0.giver)
            .compare_exchange(giver, 0, order, order)
            .is_ok();
        if last {
            *lock(&self.0.went) = Some(Instant::now());
            takers.iter().for_each(|(_, taker)| taker.ring());
        }
    }

    /// `sink` takes from now on, under the number returned.
    fn join(&self, sink: Arc<Sink>) -> u64 {
        let taker = self.number();
        let mut takers = self.takers();
        takers.push((taker, sink));
        self.0.taking.store(takers.len(), Ordering::SeqCst);
        taker
    }

    fn leave(&self, taker: u64) {
        let mut takers = self.takers();
        takers.retain(|(id, _)| *id != taker);
        self.0.taking.store(takers.len(), Ordering::SeqCst);
    }
}

/// What one sync root's notifications set, for its watcher's owner to read.
struct Told {
    root: PathBuf,
    /// The bell rang since the queue was last drained: it won't ring again until then.
    rung: AtomicBool,
    /// The ignore rules' file was touched.
    rules: AtomicBool,
    /// A folder that holds what other identities share may have come or gone
    /// ([`touches_shared`]).
    shared: AtomicBool,
}

/// Where one sync root's notifications go: its queue, and what they set and ring. Held by
/// what sends them alone (the OS watcher's handler, or [`Feeds`]): the queue closes as that
/// goes, which is how a watcher whose thread ended is found.
struct Sink {
    told: Arc<Told>,
    filter: Arc<Filter>,
    tx: Sender<notify::Result<Event>>,
    bell: Option<Bell>,
    rules_file: PathBuf,
    rules_dir: PathBuf,
}

impl Sink {
    /// Takes one notification of the OS watcher (on its thread).
    fn take(&self, res: notify::Result<Event>) {
        // The rules' file is the client's own (filtered below), but a change to it counts
        // (or may hide in an event that lost its paths); reading it (as the runner does to
        // compare them) doesn't.
        let lost = res.as_ref().map_or(true, Event::need_rescan);
        let rules_touched = lost
            || res.as_ref().is_ok_and(|e| {
                !reads_only(&e.kind)
                    && (e.paths.iter()).any(|p| *p == self.rules_file || *p == self.rules_dir)
            });
        if rules_touched {
            self.told.rules.store(true, Ordering::SeqCst);
        }
        // So is what a folder of shares leaves out, found by its marker, not by the filter
        // in use.
        let shared_touched = lost
            || res
                .as_ref()
                .is_ok_and(|e| touches_shared(&self.told.root, e));
        if shared_touched {
            self.told.shared.store(true, Ordering::SeqCst);
        }
        // Only changes are queued, and only their paths that sync: reads (a viewer, a
        // backup tool, the rescan itself) and filtered items (the client's own state,
        // junk, ignored folders) would otherwise flood the channel.
        let kept = keep(&self.told.root, &self.filter, res);
        let queued = kept.is_some();
        if let Some(res) = kept {
            // The receiver is gone only when the watcher is being dropped.
            let _ = self.tx.send(res);
        }
        // After queueing: whoever the bell wakes finds the event.
        if queued || rules_touched || shared_touched {
            self.ring();
        }
    }

    /// Rings the bell, unless it rang since the queue was last drained.
    fn ring(&self) {
        if !self.told.rung.load(Ordering::Relaxed)
            && !self.told.rung.swap(true, Ordering::SeqCst)
            && let Some(bell) = &self.bell
        {
            bell();
        }
    }
}

/// What a [`LiveWatcher`]'s notifications come from.
enum Source {
    /// The OS watcher of its own; `giving`: passing on to those that take, under its number
    /// ([`Feed::Gives`]).
    Own {
        _watcher: RecommendedWatcher,
        giving: Option<(Feeds, u64)>,
    },
    /// The watcher of the folder it is in ([`Feed::Takes`]), under this number, since then.
    Fed(Feeds, u64, Instant),
}

/// OS change notifications for one sync root.
pub(crate) struct LiveWatcher {
    source: Source,
    /// What its notifications set.
    told: Arc<Told>,
    rx: Receiver<notify::Result<Event>>,
    /// The OS watcher stopped sending (its channel closed).
    gone: AtomicBool,
}

impl std::fmt::Debug for LiveWatcher {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("LiveWatcher")
            .field("root", &self.told.root)
            .field("fed", &matches!(self.source, Source::Fed(..)))
            .finish_non_exhaustive()
    }
}

impl Drop for LiveWatcher {
    fn drop(&mut self) {
        match &self.source {
            Source::Own { giving, .. } => {
                if let Some((feeds, giver)) = giving {
                    feeds.give_up(*giver);
                }
            }
            Source::Fed(feeds, taker, _) => feeds.leave(*taker),
        }
    }
}

impl LiveWatcher {
    /// Starts watching; `bell` rings when an event is queued, the ignore rules' file was
    /// changed, or a folder that holds what other identities share may have come or gone.
    /// By an OS watcher of its own, or (`feed`: [`Feed::Takes`]) by the one of the folder it
    /// is in, while that one watches ([`LiveWatcher::live`]).
    pub(crate) fn start(
        root: &Path,
        filter: Arc<Filter>,
        bell: Option<Bell>,
        feed: Option<&Feed>,
    ) -> notify::Result<Self> {
        let root = root.canonicalize().map_err(notify::Error::io)?;
        #[cfg(feature = "testkit")]
        if testkit::take(&testkit::FAIL, &root) {
            return Err(notify::Error::io(std::io::Error::from_raw_os_error(24)));
        }
        let (tx, rx) = channel();
        let rules_file = crate::layout::ignore_file(&root);
        let rules_dir = rules_file.parent().unwrap_or(&root).to_path_buf();
        let told = Arc::new(Told {
            root,
            rung: AtomicBool::new(false),
            rules: AtomicBool::new(false),
            shared: AtomicBool::new(false),
        });
        let sink = Sink {
            told: Arc::clone(&told),
            filter,
            tx,
            bell,
            rules_dir,
            rules_file,
        };
        let source = if let Some(Feed::Takes(feeds)) = feed {
            Source::Fed(feeds.clone(), feeds.join(Arc::new(sink)), Instant::now())
        } else {
            let feeds = match feed {
                Some(Feed::Gives(feeds)) => Some(feeds.clone()),
                _ => None,
            };
            // (Its number before it is made: what it passes on counts only while it is the
            // one that gives, not once another is, or as it stops.)
            let giving = feeds.map(|feeds| {
                let giver = feeds.number();
                (feeds, giver)
            });
            let passing = giving.clone();
            let handler = move |res: notify::Result<Event>| {
                if let Some((feeds, giver)) = &passing {
                    feeds.pass(*giver, &res);
                }
                sink.take(res);
            };
            // Links aren't followed (inotify; the others watch by path or handle): the walker
            // follows none, and inotify names a folder by the last path it was reached by,
            // so one reached through a link too had its events told under the link, where
            // nothing is synced, and where no folder that takes from this watcher is.
            let config = notify::Config::default().with_follow_symlinks(false);
            let mut watcher = RecommendedWatcher::new(handler, config)?;
            watcher.watch(&told.root, RecursiveMode::Recursive)?;
            if let Some((feeds, giver)) = &giving {
                feeds.give(*giver);
            }
            Source::Own {
                _watcher: watcher,
                giving,
            }
        };
        Ok(LiveWatcher {
            source,
            told,
            rx,
            gone: AtomicBool::new(false),
        })
    }

    /// The watcher its notifications come from now, by a number (0: none come), and how
    /// many that one has handled. Always its own OS watcher (until that is found gone), whose
    /// thread has only its own to handle (counted as none); another folder's while that one
    /// watches, a new number for each that does, and its count of all it handled, whoever
    /// they were for. Equal at two times: one watcher throughout, its thread idle between.
    fn from(&self) -> (u64, u64) {
        match &self.source {
            Source::Own { .. } => (1, 0),
            Source::Fed(feeds, ..) => (feeds.giver(), feeds.0.handled.load(Ordering::Relaxed)),
        }
    }

    /// For how long no notifications have come, where the watcher they come from may be back
    /// in a moment: one that takes them from another folder's, since that one went (its
    /// folder opened again), or since it began without one. `None`: they come, or it is an
    /// OS watcher of its own.
    fn away_for(&self) -> Option<Duration> {
        match &self.source {
            Source::Fed(feeds, _, since) if feeds.giver() == 0 => Some(
                feeds
                    .went()
                    .map_or(*since, |went| went.max(*since))
                    .elapsed(),
            ),
            _ => None,
        }
    }

    /// Whether notifications come.
    fn live(&self) -> bool {
        self.from().0 != 0
    }

    /// Waits up to `timeout` for a first change, then collects until no change came for
    /// `debounce.quiet` (the queue is then drained) or `debounce.max_delay` has passed.
    /// `None` if nothing changed. Events that change nothing neither start nor extend a batch.
    /// `first` is called once the first change came, before the rest is collected.
    pub(crate) fn next_batch(
        &self,
        timeout: Duration,
        debounce: Debounce,
        first: impl FnOnce(),
    ) -> Option<WatchBatch> {
        let mut batch = WatchBatch::default();
        let deadline = Instant::now() + timeout;
        loop {
            match self
                .rx
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(event) => {
                    if self.add(&mut batch, event) {
                        first();
                        break;
                    }
                }
                Err(RecvTimeoutError::Timeout) => return None,
                Err(RecvTimeoutError::Disconnected) => {
                    self.gone.store(true, Ordering::Relaxed);
                    batch.rescan_all = true;
                    return Some(batch);
                }
            }
        }
        let close_by = Instant::now() + debounce.max_delay;
        let mut quiet_at = Instant::now() + debounce.quiet;
        loop {
            let now = Instant::now();
            if now >= close_by {
                break;
            }
            match self
                .rx
                .recv_timeout(quiet_at.min(close_by).saturating_duration_since(now))
            {
                Ok(event) => {
                    if self.add(&mut batch, event) {
                        quiet_at = Instant::now() + debounce.quiet;
                    }
                }
                // A timeout means the queue is empty: drained, once quiet long enough.
                Err(RecvTimeoutError::Timeout) => {
                    if Instant::now() >= quiet_at {
                        batch.drained = true;
                        break;
                    }
                }
                Err(RecvTimeoutError::Disconnected) => {
                    self.gone.store(true, Ordering::Relaxed);
                    batch.rescan_all = true;
                    break;
                }
            }
        }
        Some(batch)
    }

    /// Folds `event` (one [`keep`] let through) into `batch`; `true` as it counts.
    fn add(&self, batch: &mut WatchBatch, event: notify::Result<Event>) -> bool {
        fold(&self.told.root, batch, event);
        true
    }
}

/// The notification as far as it counts, or `None`: a change in the tree, or a call for a full
/// rescan, with only the paths in the root that sync. Opening or reading changes nothing, and
/// the rescan itself opens what it lists: counting those would make every batch trigger the
/// next. Closing after a write does count.
fn keep(
    root: &Path,
    filter: &Filter,
    event: notify::Result<Event>,
) -> Option<notify::Result<Event>> {
    let Ok(mut event) = event else {
        return Some(event);
    };
    let rescan = event.need_rescan();
    if reads_only(&event.kind) && !rescan {
        return None;
    }
    // A marker of the folder of shares made, removed or renamed anywhere is kept where an id
    // is on record (junk by its name otherwise): the folder it is in may be the folder of
    // shares below the top again, or no more, and the rescan it leads to says which.
    let marker = |rel: &Path| {
        filter.knows_shares_by_id() && rel.file_name().is_some_and(crate::layout::is_shared_marker)
    };
    event.paths.retain(|path| {
        path.strip_prefix(root)
            .is_ok_and(|rel| !excluded(rel, filter) || marker(rel))
    });
    (rescan || !event.paths.is_empty()).then_some(Ok(event))
}

/// Whether an event of `kind` only says something was opened or read.
fn reads_only(kind: &EventKind) -> bool {
    matches!(kind, EventKind::Access(a) if *a != AccessKind::Close(AccessMode::Write))
}

/// Whether `event` may change which folder at the top of `root` holds what other identities
/// share ([`crate::shares::folders`]): a marker made, removed or renamed in a folder there, or
/// an entry of the root itself made, removed or renamed (a folder holding one moved in or
/// away, or renamed). A write to a file at the top doesn't, nor a file made or removed there
/// where the OS says it is one (a rename doesn't say).
fn touches_shared(root: &Path, event: &Event) -> bool {
    let entry = match event.kind {
        EventKind::Create(CreateKind::File) | EventKind::Remove(RemoveKind::File) => false,
        EventKind::Create(_)
        | EventKind::Remove(_)
        | EventKind::Modify(ModifyKind::Name(_))
        | EventKind::Any
        | EventKind::Other => true,
        _ => false,
    };
    !reads_only(&event.kind)
        && event.paths.iter().any(|path| {
            let Ok(rel) = path.strip_prefix(root) else {
                return false;
            };
            let mut names = rel.components();
            match (names.next(), names.next(), names.next()) {
                (Some(_), None, _) => entry,
                (Some(_), Some(name), None) => crate::layout::is_shared_marker(name.as_os_str()),
                _ => false,
            }
        })
}

/// Whether `rel` is filtered or lies in a filtered folder. Whether it is a folder itself is
/// unknown (it may be gone), so it must be filtered either way: a folder that only rules for
/// folders let through (`/*` then `!/docs/`) would otherwise lose its creation event, and with
/// it what was written into it before it was watched. An event kept too many only costs a
/// rescan, which judges with the kind known.
fn excluded(rel: &Path, filter: &Filter) -> bool {
    let names: Option<Vec<&str>> = rel.components().map(|c| c.as_os_str().to_str()).collect();
    names.is_some_and(|names| {
        !filter.names(names.iter().copied(), false).is_sync()
            && !filter.names(names.iter().copied(), true).is_sync()
    })
}

/// Folds one notification into a batch, if it counts (see [`keep`]): every changed path
/// touches its parent folder. Returns whether it counts.
#[cfg(test)]
fn add_event(
    root: &Path,
    filter: &Filter,
    batch: &mut WatchBatch,
    event: notify::Result<Event>,
) -> bool {
    keep(root, filter, event).is_some_and(|event| {
        fold(root, batch, event);
        true
    })
}

/// Folds a notification [`keep`] let through into `batch`.
fn fold(root: &Path, batch: &mut WatchBatch, event: notify::Result<Event>) {
    let Ok(event) = event else {
        batch.rescan_all = true;
        return;
    };
    batch.rescan_all |= event.need_rescan();
    for path in &event.paths {
        let Ok(rel) = path.strip_prefix(root) else {
            continue;
        };
        // The changed entry. A name that isn't valid ends the path early: the folder above is
        // rescanned (the root, for an event on the root itself).
        let entry = relpath_prefix(rel);
        if !entry.is_root() && entry.depth() == rel.components().count() {
            batch.entries.insert(entry);
        } else {
            batch.dirs.insert(entry);
        }
    }
}

/// A watcher's bell, kept for a watcher started again.
struct Ringer(Option<Bell>);

impl std::fmt::Debug for Ringer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(if self.0.is_some() {
            "Ringer(Some)"
        } else {
            "Ringer(None)"
        })
    }
}

/// All local observation for one sync root: catch-up at start, then live batches.
#[derive(Debug)]
pub struct LocalObserver {
    root: PathBuf,
    opts: ScanOptions,
    journal: Option<Box<dyn ChangeJournal>>,
    watcher: Option<LiveWatcher>,
    /// Why live watching isn't available (the caller then rescans periodically, and asks for
    /// it again: [`LocalObserver::rewatch`]).
    pub watcher_error: Option<String>,
    /// What a watcher rings, and how it lets files being written settle: kept for one started
    /// again.
    bell: Ringer,
    /// How its watcher stands to others ([`Feed`]); `None`: its own, neither giving nor
    /// taking.
    feed: Option<Feed>,
    settle: Settle,
    /// A batch was recorded without storing the journal position (see [`LocalObserver::poll`]).
    unsaved: bool,
    /// While `unsaved`: a position taken, stored if no change came until the instant, with
    /// the watcher that told then and what it had handled ([`LiveWatcher::from`]).
    settling: Option<(String, Instant, (u64, u64))>,
    /// From when a journal whose positions get old ([`ChangeJournal::ages`]) is asked whether
    /// the stored one is, at the next poll then ([`AGING_ASKED`]).
    aging_due: Instant,
    /// `unsaved` only for the journal's saying so: where the new position can't be stored
    /// after one quiet period, it is given up until the journal is asked again.
    aged: bool,
    /// The last batch was cut off by `max_delay`: events may still be queued.
    more: bool,
    /// When to look into new folders once more, and which (see [`RECHECK`]).
    recheck: Option<(Instant, Vec<RelPath>)>,
    /// Large files left unhashed while they are written ([`Settle`]), each
    /// looked at again once it may have been quiet long enough.
    young: BTreeMap<RelPath, Waiting>,
    /// Folders the state DB's owner moved itself ([`StateDb::moved`]), to read in full with
    /// the next batch.
    moved: Vec<RelPath>,
}

/// A file being written, to look at again.
#[derive(Debug, Clone, Copy)]
struct Waiting {
    at: Instant,
    /// The wait after a look that finds it written to since the last ([`FIRST_WAIT`],
    /// doubling up to [`MAX_WAIT`]).
    wait: Duration,
    /// Its modification time when last seen.
    mtime_ns: i64,
    /// Since when it has been left (or since it was last read anyway, [`READ_ANYWAY`]).
    since: Instant,
}

impl Waiting {
    /// A file's first look, `at`.
    fn first(at: Instant, mtime_ns: i64) -> Self {
        Waiting {
            at,
            wait: FIRST_WAIT,
            mtime_ns,
            since: Instant::now(),
        }
    }
}

/// A file still being written when it is looked at again waits this long for the next look,
/// twice as long each time it is still written to, up to [`MAX_WAIT`]: a file written for
/// minutes is looked at a few times, not at every batch, and is read at most this long after
/// it went quiet.
const FIRST_WAIT: Duration = Duration::from_secs(3);
const MAX_WAIT: Duration = Duration::from_secs(60);

/// A file written to without a quiet moment for this long is read all the same, at its next
/// look, and again after as long each time: one that is never quiet (a log, a running VM's
/// disk) still syncs where its upload fits between two writes.
const READ_ANYWAY: Duration = Duration::from_secs(600);

/// How long after a new folder is found it is rescanned once more. A watcher that watches
/// folder by folder (inotify) starts watching a new one only after its creation event: what is
/// written into it before that sends no event, and the rescan that found the folder may have
/// come too early to see it. By then the watch is long in place. Done on every OS: one more
/// listing of a new folder is cheap, and it covers any watcher that drops an event.
const RECHECK: Duration = Duration::from_secs(1);

/// How far apart a quiet folder's journal is asked whether the stored position is getting old
/// ([`ChangeJournal::aging`]), at the least: at a poll, which whoever runs the folder makes
/// when something happens and now and then besides (the daemon's loop, 10 min at most), so no
/// wake-up is added for it. One question of the OS an hour, only of a journal whose positions
/// get old, and a position stored (one small commit) only when the answer is yes. A volume
/// written so much that its journal turns over in less (a build: minutes, measured for
/// filesync #604) passes the position by all the same, and the start-up after it walks.
const AGING_ASKED: Duration = Duration::from_secs(3600);

impl LocalObserver {
    /// Starts watching. Call [`LocalObserver::catch_up`] next.
    pub fn start(root: &Path, opts: ScanOptions) -> Self {
        Self::watching(root, opts, None, None)
    }

    /// [`LocalObserver::start`], ringing `bell` when there is something to record
    /// ([`LocalObserver::poll`]), the ignore rules' file was touched
    /// ([`LocalObserver::rules_touched`]) or a folder of shares may have come or gone
    /// ([`LocalObserver::shared_touched`]). Poll at [`LocalObserver::deadline`] too. Its
    /// watcher stands to others as `feed` says: giving to those of folders in its own, or
    /// taking from the one of the folder it is in (`None`: neither).
    ///
    /// With a watcher, large files being written are hashed once they are quiet
    /// ([`ScanOptions::settle`]: `opts`' own, else the default), and looked at again for it.
    pub fn watching(
        root: &Path,
        mut opts: ScanOptions,
        bell: Option<Bell>,
        feed: Option<Feed>,
    ) -> Self {
        let filter = Arc::clone(&opts.filter);
        let started = LiveWatcher::start(root, filter, bell.clone(), feed.as_ref());
        let (watcher, watcher_error) = match started {
            Ok(w) => (Some(w), None),
            // inotify's limits: its watches on very large trees, its instances (128 a user)
            // when other programs hold them.
            Err(e) => (None, Some(e.to_string())),
        };
        let settle = opts.settle.unwrap_or_default();
        // Without a watcher, the caller's periodic scans hash what they find.
        opts.settle = watcher.as_ref().map(|_| settle);
        LocalObserver {
            root: root.to_path_buf(),
            journal: open_journal(root, opts.fs_family),
            opts,
            watcher,
            watcher_error,
            bell: Ringer(bell),
            feed,
            settle,
            unsaved: false,
            settling: None,
            // (Start-up's catch-up stores one first.)
            aging_due: Instant::now() + AGING_ASKED,
            aged: false,
            more: false,
            recheck: None,
            young: BTreeMap::new(),
            moved: Vec::new(),
        }
    }

    /// Brings the rows up to date with the disk ([`catch_up`]), reading every changed file it
    /// finds, being written or not: a run that catches up, syncs once and stops leaves none
    /// behind. The files left unhashed before (being written when the client stopped, locked)
    /// that it didn't try to read are looked at again at the first poll: a journal names only
    /// what changed since, and nothing else would.
    pub fn catch_up(&mut self, db: &mut StateDb) -> Result<CatchUp, StateError> {
        let opts = ScanOptions {
            settle: None,
            ..self.opts.clone()
        };
        let caught = catch_up(db, &self.root, self.journal.as_deref_mut(), &opts)?;
        let tried: HashSet<&RelPath> = caught.report.unhashed.iter().map(|(p, _)| p).collect();
        let unhashed = db.read(|s| {
            let mut rows = Vec::new();
            for node in s.unhashed_files()? {
                rows.extend(s.local_by_node(node)?);
            }
            Ok(rows)
        })?;
        let now = Instant::now();
        for row in unhashed.into_iter().filter(|r| !tried.contains(&r.path)) {
            self.young
                .entry(row.path)
                .or_insert(Waiting::first(now, row.fingerprint.mtime_ns));
        }
        Ok(caught)
    }

    /// Waits up to `timeout` for live changes and records them. `None` if nothing happened
    /// (or there is no watcher; then [`LocalObserver::catch_up`] should run periodically).
    /// With a zero `timeout` it only takes what is queued, and costs nothing when nothing is.
    /// It doesn't wait either where folders are due for another look.
    pub fn poll(
        &mut self,
        db: &mut StateDb,
        timeout: Duration,
        debounce: Debounce,
    ) -> Result<Option<ScanReport>, StateError> {
        // Before draining: an event queued from now on rings again.
        if let Some(w) = &self.watcher {
            w.told.rung.store(false, Ordering::SeqCst);
        }
        self.more = false;
        // Files being written, due for another look (none without a watcher, but those a
        // watcher that stopped left).
        let now = Instant::now();
        let due = self.young.iter().filter(|(_, w)| now >= w.at);
        // Those left for long are read now, whether quiet or not (the rest at the next poll).
        let forced: Vec<RelPath> = due
            .clone()
            .filter(|(_, w)| now.duration_since(w.since) >= READ_ANYWAY)
            .map(|(path, _)| path.clone())
            .collect();
        let forcing = !forced.is_empty();
        let anyway;
        let (files, opts) = match forcing {
            false => (due.map(|(path, _)| path.clone()).collect(), &self.opts),
            true => {
                anyway = ScanOptions {
                    settle: self.opts.settle.map(|s| Settle {
                        quiet: Duration::ZERO,
                        ..s
                    }),
                    ..self.opts.clone()
                };
                (forced, &anyway)
            }
        };
        if !files.is_empty() {
            let report = rescan_entries(db, &self.root, &[], &files, opts)?;
            self.note_new_folders(&report);
            self.note_young(&report, &files);
            if forcing {
                self.more = true;
                for path in &files {
                    if let Some(w) = self.young.get_mut(path) {
                        w.since = now;
                    }
                }
            }
            if report.added + report.removed + report.modified + report.moved > 0 {
                // The queue wasn't looked at: poll again at once.
                self.more = true;
                return Ok(Some(report));
            }
        }
        // Folders due for another look (new ones, those asked of: `look_at`) are looked at
        // with what the watcher has queued, in one pass: by themselves they show a folder
        // moved since as gone from its place, and only the events say where it is now (sync
        // semantics §3). Alone where nothing is queued, and then without the wait.
        let again = self
            .recheck
            .take_if(|(at, _)| now >= *at)
            .map(|(_, dirs)| dirs)
            .unwrap_or_default();
        let Some(watcher) = &self.watcher else {
            // (Walked now and then by the caller: no events name a moved folder's old path.)
            db.take_moved();
            self.moved.clear();
            if !again.is_empty() {
                return self.look_into(db, &again);
            }
            std::thread::sleep(timeout);
            return Ok(None);
        };
        // A batch's journal position is taken when its first change came, before the rest is
        // collected. Once the queue has been drained (a quiet period longer than the OS takes
        // to deliver an event), every change made before that position has been delivered and
        // recorded, in this batch or an earlier one, so the position can be stored; anything
        // later is replayed after a crash. A batch cut off by `max_delay` may leave events
        // queued: it stores nothing. Then a position taken while nothing is recorded is stored
        // once no change came for a quiet period after it (`settling`), as the OS has
        // delivered everything before it by then. Nothing is taken while nothing changes,
        // but where the journal says the stored one is getting old (below).
        // Only while one watcher tells throughout: one that takes its events from another
        // folder's is told nothing while that one doesn't watch, and what changes then is
        // found by walking (the position stored stays older, which is safe). And its events
        // wait behind that folder's own on the one watcher thread: a quiet queue here says
        // nothing while that thread is busy. So its position is stored only by settling, and
        // only if that thread handled nothing in the quiet period (it is idle then, and
        // what was made before the position has come).
        let from = watcher.from();
        let fed = matches!(watcher.source, Source::Fed(..));
        // Where the journal says the stored position is getting old ([`AGING_ASKED`]), a new
        // one is taken and stored as an unsaved batch's is, below (filesync #607).
        if !self.unsaved
            && now >= self.aging_due
            && from.0 != 0
            && let Some(journal) = self.journal.as_mut().filter(|j| j.ages())
        {
            self.aging_due = now + AGING_ASKED;
            let stored = db.read(|s| s.get_kv(keys::JOURNAL_CURSOR))?;
            // (None stored: the next start-up walks anyway, unless one is taken.)
            self.unsaved = stored.is_none_or(|cursor| journal.aging(&cursor));
            self.aged = self.unsaved;
        }
        if self.unsaved
            && self.settling.is_none()
            && from.0 != 0
            && let Some(journal) = self.journal.as_mut()
        {
            match journal.now() {
                Ok(position) => {
                    self.settling = Some((position, Instant::now() + debounce.quiet, from));
                }
                // An older position is always safe: it only replays more.
                Err(_) => self.unsaved = false,
            }
        }
        let mut position = None;
        let journal = &mut self.journal;
        let first = || position = journal.as_mut().and_then(|j| j.now().ok());
        let wait = match again.is_empty() {
            true => timeout,
            false => Duration::ZERO,
        };
        let Some(batch) = watcher.next_batch(wait, debounce, first) else {
            if let Some((_, at, _)) = &self.settling
                && Instant::now() >= *at
                && let Some((position, _, told_by)) = self.settling.take()
            {
                if told_by == watcher.from() {
                    db.write(|s| s.folder().set_kv(keys::JOURNAL_CURSOR, &position))?;
                    self.unsaved = false;
                } else if self.aged {
                    // The watcher thread it takes from was busy meanwhile: a position only
                    // the journal's age asked for isn't taken again every quiet period (a
                    // batch's is: it holds changes a start-up would replay).
                    self.unsaved = false;
                }
                self.aged = false;
            }
            if !again.is_empty() {
                return self.look_into(db, &again);
            }
            return Ok(None);
        };
        self.settling = None;
        self.aged = false;
        self.more = !batch.drained;
        let one_told = from.0 != 0 && !fed;
        #[cfg(feature = "testkit")]
        let stopped = testkit::take(&testkit::STOP, &self.root);
        #[cfg(not(feature = "testkit"))]
        let stopped = false;
        if stopped || watcher.gone.load(Ordering::Relaxed) {
            // Left to the look's rescans from now on, as without a watcher.
            self.watcher_error = Some("the live watcher stopped".to_owned());
            self.watcher = None;
            self.opts.settle = None;
            self.more = false;
            // No position is stored without a watcher; the one stored is older, which is safe.
            self.unsaved = false;
        }
        let mut dirs = batch.dirs;
        dirs.extend(again);
        let mut entries: Vec<RelPath> = batch.entries.into_iter().collect();
        // A batch cut off by `max_delay` may hold half of a rename: its folders are listed,
        // which sees the whole of it.
        if !batch.drained {
            dirs.extend(entries.drain(..).map(|e| e.parent().unwrap_or_default()));
        }
        let dirs: Vec<RelPath> = dirs.into_iter().collect();
        // What the owner moved since the last batch is read in full with this one: events
        // from before a move name the path the folder had (kept if the rescan fails).
        self.moved.extend(db.take_moved());
        let report = if batch.rescan_all {
            scan(db, &self.root, &self.opts)?
        } else {
            rescan(db, &self.root, &dirs, &entries, &self.moved, &self.opts)?
        };
        self.moved.clear();
        // Before anything else can fail: the scan's rows are written.
        self.note_young(&report, &[]);
        match position {
            // (Not for a watcher that takes from another's, as above: left to settle.)
            Some(position) if batch.drained && one_told => {
                db.write(|s| s.folder().set_kv(keys::JOURNAL_CURSOR, &position))?;
                self.unsaved = false;
            }
            _ => self.unsaved = true,
        }
        self.note_new_folders(&report);
        Ok(Some(report))
    }

    /// Looks into the new folders of `report` once more after [`RECHECK`].
    fn note_new_folders(&mut self, report: &ScanReport) {
        if !report.new_folders.is_empty() {
            self.recheck
                .get_or_insert_with(|| (Instant::now() + RECHECK, Vec::new()))
                .1
                .extend(report.new_folders.iter().cloned());
        }
    }

    /// Looks into `dirs` once more [`RECHECK`] from now, with what the watcher tells by
    /// then: the folders a look of the engine's left as they were, something gone from them
    /// that it couldn't place ([`crate::look_again`]).
    pub fn look_at(&mut self, dirs: impl IntoIterator<Item = RelPath>) {
        let mut dirs = dirs.into_iter().peekable();
        if dirs.peek().is_some() {
            // (From now: the folders that wait already wait with these.)
            let at = Instant::now() + RECHECK;
            let (due, again) = self.recheck.get_or_insert_with(|| (at, Vec::new()));
            *due = at;
            again.extend(dirs);
        }
    }

    /// [`LocalObserver::poll`]'s look at folders by themselves, nothing queued.
    fn look_into(
        &mut self,
        db: &mut StateDb,
        dirs: &[RelPath],
    ) -> Result<Option<ScanReport>, StateError> {
        let report = rescan_dirs(db, &self.root, dirs, &self.opts)?;
        self.note_new_folders(&report);
        self.note_young(&report, &[]);
        let changed = report.added + report.removed + report.modified + report.moved > 0;
        // (What it found may have rung: poll again at once.)
        self.more |= changed;
        Ok(changed.then_some(report))
    }

    /// Keeps the files `report` left unhashed while they are written ([`ScanReport::young`])
    /// for another look, and lets go of those of `looked` (the ones due, just looked at) it
    /// read or found gone. One found written to since it was last seen waits longer
    /// ([`Waiting::wait`]); one found quiet waits only till it has been quiet long enough, and
    /// one first found waits that long. One a batch saw keeps the look it has.
    fn note_young(&mut self, report: &ScanReport, looked: &[RelPath]) {
        let now = Instant::now();
        let still: HashSet<&RelPath> = report.young.iter().map(|y| &y.path).collect();
        self.young
            .retain(|path, _| !looked.contains(path) || still.contains(path));
        for young in &report.young {
            match self.young.get_mut(&young.path) {
                Some(w) if looked.contains(&young.path) => {
                    if young.mtime_ns == w.mtime_ns {
                        w.at = now + young.left;
                    } else {
                        w.at = now + w.wait.max(young.left);
                        w.wait = (w.wait * 2).min(MAX_WAIT);
                        w.mtime_ns = young.mtime_ns;
                    }
                }
                Some(w) => w.mtime_ns = young.mtime_ns,
                None => {
                    let first = Waiting::first(now + young.left, young.mtime_ns);
                    self.young.insert(young.path.clone(), first);
                }
            }
        }
    }

    /// Whether changes are told as they come: by a watcher of its own, or by the one of the
    /// folder it is in while that one watches ([`Feed::Takes`]). Without, the caller walks
    /// the folder now and then.
    pub fn has_watcher(&self) -> bool {
        self.watcher.as_ref().is_some_and(LiveWatcher::live)
    }

    /// For how long it has been without a watcher that may be back in a moment
    /// ([`Feed::Takes`]: the folder it takes from is opened again, or isn't open yet); `None`
    /// with one, or without one of its own. A caller that walks a folder without a watcher
    /// now and then needn't for one away this briefly: what changed meanwhile is told as
    /// lost events once it is back.
    pub fn unwatched_for(&self) -> Option<Duration> {
        self.watcher.as_ref().and_then(LiveWatcher::away_for)
    }

    /// Without a watcher (it couldn't start, or it stopped), tries to start one again: whether
    /// there is one now. What changed meanwhile is the caller's rescan's, after this.
    pub fn rewatch(&mut self) -> bool {
        // (One that takes has none while none gives, and nothing to start: no error either,
        // as the giving folder's observer has it.)
        if let Some(watcher) = &self.watcher {
            return watcher.live();
        }
        let filter = Arc::clone(&self.opts.filter);
        match LiveWatcher::start(&self.root, filter, self.bell.0.clone(), self.feed.as_ref()) {
            Ok(w) => {
                let live = w.live();
                self.watcher = Some(w);
                self.watcher_error = None;
                self.opts.settle = Some(self.settle);
                live
            }
            Err(e) => {
                self.watcher_error = Some(e.to_string());
                false
            }
        }
    }

    /// When to [`LocalObserver::poll`] even if the bell didn't ring: a recheck of new
    /// folders or of a file being written, a journal position to store, or events a cut-off
    /// batch left queued.
    pub fn deadline(&self) -> Option<Instant> {
        let journal_due =
            self.unsaved && self.journal.is_some() && self.has_watcher() && self.settling.is_none();
        [
            self.recheck.as_ref().map(|(at, _)| *at),
            self.young.values().map(|w| w.at).min(),
            self.settling.as_ref().map(|(_, at, _)| *at),
            (self.more || journal_due).then(Instant::now),
        ]
        .into_iter()
        .flatten()
        .min()
    }

    /// Whether the ignore rules' file was touched since the last call (only seen with a
    /// watcher).
    pub fn rules_touched(&self) -> bool {
        self.watcher
            .as_ref()
            .is_some_and(|w| w.told.rules.swap(false, Ordering::SeqCst))
    }

    /// Whether a folder that holds what other identities share may have come or gone since
    /// the last call (only seen with a watcher): nothing of it is half written, so the filter
    /// can be read again at once ([`Filter::load`]).
    pub fn shared_touched(&self) -> bool {
        self.watcher
            .as_ref()
            .is_some_and(|w| w.told.shared.swap(false, Ordering::SeqCst))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{DataChange, RenameMode};
    use std::collections::HashMap;
    use std::fs;
    use std::sync::{Arc, Mutex};

    fn rp(s: &str) -> RelPath {
        RelPath::new(s).expect("valid path")
    }

    /// The OS watcher answers with nothing happening on disk: watching, configuring,
    /// unwatching, and dropping it. On Windows its thread waits without a timeout
    /// (`vendor/notify/PATCHED.md`), so a call it isn't woken for would hang here.
    #[test]
    fn an_idle_watcher_answers_every_call() {
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let dir = tempfile::tempdir().expect("temp dir");
            let mut watcher =
                notify::recommended_watcher(|_: notify::Result<Event>| {}).expect("a watcher");
            watcher
                .watch(dir.path(), RecursiveMode::Recursive)
                .expect("watched");
            let _ = watcher.configure(notify::Config::default());
            watcher.unwatch(dir.path()).expect("unwatched");
            drop(watcher);
            let _ = done_tx.send(());
        });
        done_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("every call answered");
    }

    /// A burst the OS watcher's buffer can't hold: Windows drops what it couldn't keep and
    /// answers with nothing. The watcher must say so (a rescan), not pass it by (#424). Its
    /// handler is held at its first event while the files are made, as a busy daemon's is
    /// for a moment, so the changes outrun its reads for sure: some 200 KiB of records
    /// against two buffers of 16 KiB. And it watches on: a file made after the rescan is
    /// told of.
    #[cfg(windows)]
    #[test]
    fn a_burst_the_watcher_cant_hold_asks_for_a_rescan() {
        const FILES: usize = 500;
        let dir = tempfile::tempdir().expect("temp dir");
        let (tx, rx) = std::sync::mpsc::channel();
        let (first_tx, first_rx) = std::sync::mpsc::channel();
        let (go_tx, go_rx) = std::sync::mpsc::channel::<()>();
        let mut held = false;
        let mut watcher = notify::recommended_watcher(move |res: notify::Result<Event>| {
            // Held at the first event until the burst is made (its sender dropped).
            if !std::mem::replace(&mut held, true) {
                let _ = first_tx.send(());
                let _ = go_rx.recv();
            }
            let _ = tx.send(res);
        })
        .expect("a watcher");
        watcher
            .watch(dir.path(), RecursiveMode::Recursive)
            .expect("watched");
        // (Long names: a record holds its name, and the buffer few of them.)
        let name = |i: usize| format!("{i:04}-{}", "a-long-name-".repeat(8));
        fs::write(dir.path().join(name(0)), b"x").expect("written");
        first_rx
            .recv_timeout(Duration::from_secs(20))
            .expect("the first event");
        for i in 1..FILES {
            fs::write(dir.path().join(name(i)), b"x").expect("written");
        }
        drop(go_tx);
        let mut rescan = false;
        while !rescan && let Ok(res) = rx.recv_timeout(Duration::from_secs(5)) {
            rescan = res.expect("an event").need_rescan();
        }
        assert!(
            rescan,
            "no rescan asked for, though {FILES} files outran the buffer"
        );
        let after = dir.path().join("after");
        fs::write(&after, b"x").expect("written");
        let mut told = false;
        while !told && let Ok(res) = rx.recv_timeout(Duration::from_secs(5)) {
            told = res.expect("an event").paths.contains(&after);
        }
        assert!(told, "not watched after the rescan");
    }

    fn event(kind: EventKind, paths: &[&str]) -> Event {
        Event {
            kind,
            paths: paths.iter().map(PathBuf::from).collect(),
            attrs: Default::default(),
        }
    }

    /// A marker's event below the top is junk by its name, and dropped; kept where an id is
    /// on record for the folder of shares, which may be the folder it is in.
    #[test]
    fn a_markers_event_below_the_top_is_kept_where_an_id_is_on_record() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let marker = root.join("Work/Shared").join(crate::layout::SHARED_MARKER);
        let made = || Ok(Event::new(EventKind::Create(CreateKind::File)).add_path(marker.clone()));
        assert!(keep(root, &Filter::default(), made()).is_none());
        crate::shares::make(root, "Shared")?;
        let filter = Filter::load(root, false).map_err(std::io::Error::other)?;
        assert_eq!(
            keep(root, &filter, made()).is_some(),
            filter.knows_shares_by_id()
        );
        let other =
            Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("Work/.DS_Store"));
        assert!(keep(root, &filter, Ok(other)).is_none());
        Ok(())
    }

    /// What may make or unmake a folder of shares: its marker made, removed or renamed in a
    /// folder at the top, and an entry of the top made, removed or renamed. Not a write to a
    /// file there, a read, or anything deeper.
    #[test]
    fn a_marker_or_an_entry_at_the_top_touches_the_folders_of_shares() {
        let root = Path::new("/sync");
        let touches = |kind, paths: &[&str]| touches_shared(root, &event(kind, paths));
        let created = EventKind::Create(CreateKind::Any);
        let renamed = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        let written = EventKind::Modify(ModifyKind::Data(DataChange::Any));
        let closed = EventKind::Access(AccessKind::Close(AccessMode::Write));
        let opened = EventKind::Access(AccessKind::Open(AccessMode::Any));
        assert!(touches(created, &["/sync/Shared/.hbsync-shared"]));
        assert!(touches(written, &["/sync/Shared/.HBSYNC-SHARED"]));
        let removed = EventKind::Remove(RemoveKind::Any);
        assert!(touches(removed, &["/sync/Shared/.hbsync-shared"]));
        assert!(touches(created, &["/sync/Shared"]));
        assert!(touches(removed, &["/sync/Shared"]));
        assert!(touches(renamed, &["/sync/a/b/c", "/sync/Shared-2"]));
        assert!(touches(EventKind::Any, &["/sync/Shared"]));
        let folder = EventKind::Create(CreateKind::Folder);
        assert!(touches(folder, &["/sync/Shared"]));
        assert!(touches(
            EventKind::Remove(RemoveKind::Folder),
            &["/sync/Shared"]
        ));

        // A file isn't a folder of shares, where the OS tells the two apart.
        let file = EventKind::Create(CreateKind::File);
        assert!(!touches(file, &["/sync/notes.txt"]));
        assert!(!touches(
            EventKind::Remove(RemoveKind::File),
            &["/sync/notes.txt"]
        ));
        assert!(touches(file, &["/sync/Shared/.hbsync-shared"]));
        assert!(!touches(written, &["/sync/notes.txt"]));
        assert!(!touches(closed, &["/sync/notes.txt"]));
        assert!(!touches(opened, &["/sync/Shared/.hbsync-shared"]));
        assert!(!touches(created, &["/sync/a/b/.hbsync-shared"]));
        assert!(!touches(created, &["/sync/a/b"]));
        assert!(!touches(created, &["/elsewhere/Shared"]));
        assert!(!touches(created, &["/sync"]));
    }

    #[test]
    fn events_name_their_entries() {
        let root = Path::new("/sync");
        let mut batch = WatchBatch::default();
        let excl = Filter::from_rules("node_modules/\n", false).expect("valid rules");
        let ev = |kind, paths: &[&str]| Ok(event(kind, paths));
        add_event(
            root,
            &excl,
            &mut batch,
            ev(EventKind::Create(CreateKind::File), &["/sync/a/b/new.txt"]),
        );
        add_event(
            root,
            &excl,
            &mut batch,
            ev(
                EventKind::Modify(ModifyKind::Name(RenameMode::Both)),
                &["/sync/x/f", "/sync/y/f"],
            ),
        );
        add_event(
            root,
            &excl,
            &mut batch,
            ev(EventKind::Create(CreateKind::File), &["/sync/top.txt"]),
        );
        // The client's own state, junk, ignored folders, paths elsewhere, and reads (such as
        // the rescan's own) touch nothing and don't count; a finished write does.
        for ignored in [
            ev(EventKind::Any, &["/sync/.hbsync/state.db"]),
            ev(EventKind::Any, &["/sync/a/old/.hbsync/state.db"]),
            ev(EventKind::Any, &["/sync/a/.DS_Store"]),
            ev(EventKind::Any, &["/sync/a/.notes.txt.swp"]),
            ev(EventKind::Any, &["/sync/app/node_modules/x/y.js"]),
            ev(EventKind::Any, &["/elsewhere/z"]),
            ev(
                EventKind::Access(AccessKind::Open(AccessMode::Read)),
                &["/sync/r/f"],
            ),
            ev(
                EventKind::Access(AccessKind::Close(AccessMode::Read)),
                &["/sync/r/f"],
            ),
        ] {
            assert!(!add_event(root, &excl, &mut batch, ignored));
        }
        add_event(
            root,
            &excl,
            &mut batch,
            ev(
                EventKind::Access(AccessKind::Close(AccessMode::Write)),
                &["/sync/w/f"],
            ),
        );
        // The root itself, and a name that isn't valid: their folders.
        add_event(
            root,
            &excl,
            &mut batch,
            ev(EventKind::Modify(ModifyKind::Any), &["/sync"]),
        );
        let long = format!("/sync/v/{}", "n".repeat(300));
        add_event(
            root,
            &excl,
            &mut batch,
            ev(EventKind::Create(CreateKind::File), &[long.as_str()]),
        );
        let entries: BTreeSet<_> = [
            rp("a/b/new.txt"),
            rp("x/f"),
            rp("y/f"),
            rp("top.txt"),
            rp("w/f"),
        ]
        .into();
        assert_eq!(
            batch,
            WatchBatch {
                dirs: [RelPath::root(), rp("v")].into(),
                entries,
                rescan_all: false,
                drained: false,
            }
        );
    }

    #[test]
    fn overflow_and_errors_ask_for_full_rescan() {
        let mut batch = WatchBatch::default();
        let overflow = events_lost();
        add_event(
            Path::new("/r"),
            &Filter::default(),
            &mut batch,
            Ok(overflow),
        );
        assert!(batch.rescan_all);
        let mut batch = WatchBatch::default();
        add_event(
            Path::new("/r"),
            &Filter::default(),
            &mut batch,
            Err(notify::Error::generic("lost")),
        );
        assert!(batch.rescan_all);
    }

    /// A watcher of a folder in another watched folder takes its events from that one's (it
    /// holds no OS watcher of its own): what lies in its folder, and nothing else. While none
    /// gives it has no watcher, and is woken as the giving one goes; once one gives again it
    /// is told that events were lost, and goes on.
    #[test]
    fn a_watcher_in_a_watched_folder_takes_its_events_from_that_one()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let theirs = root.join("Shared/tom");
        std::fs::create_dir_all(&theirs)?;
        let feeds = Feeds::default();
        let (gives, takes) = (Feed::Gives(feeds.clone()), Feed::Takes(feeds.clone()));
        let rings = Arc::new(AtomicUsize::new(0));
        let bell: Bell = {
            let rings = Arc::clone(&rings);
            Arc::new(move || {
                rings.fetch_add(1, Ordering::SeqCst);
            })
        };
        let share = LiveWatcher::start(&theirs, Arc::default(), Some(bell), Some(&takes))?;
        assert!(matches!(share.source, Source::Fed(..)));
        assert!(
            !share.live() && share.away_for().is_some(),
            "none gives yet"
        );
        let debounce = Debounce {
            quiet: Duration::from_millis(200),
            max_delay: Duration::from_secs(2),
        };
        let wait = Duration::from_secs(10);
        let next = |watcher: &LiveWatcher| {
            watcher.told.rung.store(false, Ordering::SeqCst);
            watcher.next_batch(wait, debounce, || {}).ok_or("no batch")
        };

        // One gives: what changed before isn't known.
        let main = LiveWatcher::start(&root, Arc::default(), None, Some(&gives))?;
        assert!(share.live() && rings.load(Ordering::SeqCst) == 1);
        assert_eq!(share.away_for(), None);
        assert!(next(&share)?.rescan_all);
        std::fs::write(root.join("mine.txt"), "m")?;
        std::fs::write(theirs.join("theirs.txt"), "t")?;
        let got = next(&share)?;
        let named: Vec<_> = got.entries.iter().chain(&got.dirs).collect();
        assert!(
            !got.rescan_all && named.iter().any(|p| **p == rp("theirs.txt")),
            "{got:?}"
        );
        assert!(
            named.iter().all(|p| !p.as_str().contains("mine")),
            "{got:?}"
        );
        assert!(next(&main)?.entries.contains(&rp("mine.txt")));

        // The folder opened again, the new watcher there before the old one is let go: it
        // gives on, and what may have been lost is told.
        let again = LiveWatcher::start(&root, Arc::default(), None, Some(&gives))?;
        drop(main);
        assert!(share.live() && !share.gone.load(Ordering::Relaxed));
        assert!(next(&share)?.rescan_all);
        std::fs::write(theirs.join("more.txt"), "t")?;
        assert!(next(&share)?.entries.contains(&rp("more.txt")));

        // None gives any more: no watcher, and woken to find so. (Once what the last write
        // still sends has come.)
        std::thread::sleep(Duration::from_millis(300));
        // (Read before the bell may ring again: nothing rings between the two.)
        let rang = rings.load(Ordering::SeqCst);
        share.told.rung.store(false, Ordering::SeqCst);
        drop(again);
        assert!(!share.live());
        assert_eq!(rings.load(Ordering::SeqCst), rang + 1);
        // (Away since that one went, not since it began taking.)
        assert!(share.away_for().is_some_and(|d| d < Duration::from_secs(1)));
        drop(share);
        assert_eq!(feeds.0.taking.load(Ordering::SeqCst), 0);
        Ok(())
    }

    /// Links to a folder that takes its events from the watcher around it don't take them
    /// away: the watcher follows no link. (inotify names a folder by the path it was reached
    /// by last: reached through a link too, its events came under the link's path, which is
    /// in no such folder.)
    #[cfg(unix)]
    #[test]
    fn a_link_to_a_folder_that_takes_doesnt_take_its_events_away()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let theirs = root.join("Shared/tom");
        // (Whatever order a folder is listed in, by name, by age or by neither: links made
        // before the folder and after it, of names before and after its own.)
        let link = |at: &str| {
            std::fs::create_dir_all(root.join(at))?;
            std::os::unix::fs::symlink(&theirs, root.join(at).join("to tom"))
        };
        ["early", "0", "zz/first"].into_iter().try_for_each(link)?;
        std::fs::create_dir_all(theirs.join("docs"))?;
        ["a", "m/n", "z", "Shared/a", "Shared/z"]
            .into_iter()
            .try_for_each(link)?;
        let feeds = Feeds::default();
        let (gives, takes) = (Feed::Gives(feeds.clone()), Feed::Takes(feeds.clone()));
        let _main = LiveWatcher::start(&root, Arc::default(), None, Some(&gives))?;
        let share = LiveWatcher::start(&theirs, Arc::default(), None, Some(&takes))?;
        std::fs::write(theirs.join("docs/plan.txt"), "t")?;
        let debounce = Debounce {
            quiet: Duration::from_millis(200),
            max_delay: Duration::from_secs(2),
        };
        let got = (share.next_batch(Duration::from_secs(10), debounce, || {})).ok_or("no batch")?;
        let named: Vec<_> = got.entries.iter().chain(&got.dirs).collect();
        assert!(
            named.iter().any(|p| p.as_str().starts_with("docs")),
            "{got:?}"
        );
        Ok(())
    }

    /// Reads all the time (a user's viewer, a backup tool) must not hold a batch open: the
    /// sync loop waits on `next_batch` and can't react to anything else meanwhile.
    #[test]
    fn events_that_change_nothing_neither_start_nor_extend_a_batch()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut watcher = LiveWatcher::start(&root, Arc::default(), None, None)?;
        let (tx, rx) = channel();
        watcher.rx = rx;
        let reading = Arc::new(std::sync::atomic::AtomicBool::new(true));
        let reader = {
            let (tx, reading, path) = (tx.clone(), reading.clone(), root.join("viewed.txt"));
            let root_in_thread = root.clone();
            std::thread::spawn(move || {
                while reading.load(std::sync::atomic::Ordering::Relaxed) {
                    let read = Event::new(EventKind::Access(AccessKind::Open(AccessMode::Read)))
                        .add_path(path.clone());
                    let own = Event::new(EventKind::Modify(ModifyKind::Any))
                        .add_path(path.parent().unwrap_or(&path).join(".hbsync/state.db"));
                    // As the OS callback queues them.
                    let filter = Filter::default();
                    let mut queue = [Ok(read), Ok(own)]
                        .into_iter()
                        .filter_map(|e| keep(&root_in_thread, &filter, e));
                    if queue.any(|e| tx.send(e).is_err()) {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(10));
                }
            })
        };
        let debounce = Debounce {
            quiet: Duration::from_millis(100),
            max_delay: Duration::from_secs(5),
        };
        let started = Instant::now();
        assert_eq!(
            watcher.next_batch(Duration::from_millis(200), debounce, || {}),
            None
        );
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );

        // A real change closes after the quiet period, reads or not.
        let created = Event::new(EventKind::Create(CreateKind::File)).add_path(root.join("new"));
        tx.send(Ok(created))?;
        let started = Instant::now();
        let batch = watcher
            .next_batch(Duration::from_millis(200), debounce, || {})
            .ok_or("no batch")?;
        assert!(
            started.elapsed() < Duration::from_secs(1),
            "{:?}",
            started.elapsed()
        );
        assert!(batch.drained);
        assert_eq!(batch.entries, [rp("new")].into());

        reading.store(false, std::sync::atomic::Ordering::Relaxed);
        let _ = reader.join();
        Ok(())
    }

    /// A batch is only drained when the queue is empty: a change queued behind a backlog of
    /// events that don't count must land in this batch, or the stored journal position could
    /// pass it.
    #[test]
    fn a_change_behind_a_backlog_of_reads_is_not_left_out() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut watcher = LiveWatcher::start(&root, Arc::default(), None, None)?;
        let (tx, rx) = channel();
        watcher.rx = rx;
        // As the OS callback queues them.
        let filter = Filter::default();
        let send = |kind, path: &str| -> Result<(), Box<dyn std::error::Error>> {
            let event = Ok(Event::new(kind).add_path(root.join(path)));
            if let Some(event) = keep(&root, &filter, event) {
                tx.send(event)?;
            }
            Ok(())
        };
        send(EventKind::Create(CreateKind::File), "a/first")?;
        for _ in 0..200_000 {
            send(
                EventKind::Access(AccessKind::Open(AccessMode::Read)),
                "r/read",
            )?;
        }
        send(EventKind::Create(CreateKind::File), "b/behind")?;
        // A quiet period far shorter than working through the backlog.
        let debounce = Debounce {
            quiet: Duration::from_micros(100),
            max_delay: Duration::from_secs(30),
        };
        let batch = watcher
            .next_batch(Duration::from_secs(1), debounce, || {})
            .ok_or("no batch")?;
        assert_eq!(batch.entries, [rp("a/first"), rp("b/behind")].into());
        assert!(batch.drained);
        Ok(())
    }

    /// Rules for folders only decide on a path whose kind an event doesn't tell: the event
    /// is kept if the path syncs as a folder or as a file.
    #[test]
    fn an_event_for_a_folder_only_rules_let_through_is_kept() -> Result<(), crate::FilterError> {
        let root = Path::new("/sync");
        let filter = Filter::from_rules("/*\n!/docs/\n", false)?;
        let event =
            |p: &str| Ok(Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join(p)));
        assert!(keep(root, &filter, event("docs")).is_some());
        assert!(keep(root, &filter, event("docs/a.txt")).is_some());
        assert!(keep(root, &filter, event("other")).is_none());
        assert!(keep(root, &filter, event("other/a.txt")).is_none());
        Ok(())
    }

    /// A file written into a folder just created, before the watcher watches the folder,
    /// sends no event; the folder is looked into once more a moment later.
    #[test]
    fn a_file_written_into_a_new_folder_before_its_watch_is_found()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        observer.catch_up(&mut db)?;
        // Only the events this test sends arrive.
        let (tx, rx) = channel();
        observer.watcher.as_mut().ok_or("no watcher")?.rx = rx;

        fs::create_dir(root.join("new"))?;
        let created = Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("new"));
        tx.send(Ok(created))?;
        let quick = Debounce {
            quiet: Duration::from_millis(10),
            max_delay: Duration::from_secs(1),
        };
        let report = observer
            .poll(&mut db, Duration::from_secs(1), quick)?
            .ok_or("no batch")?;
        assert_eq!(report.new_folders, [rp("new")]);
        // Written before the watch: no event.
        fs::write(root.join("new/early.txt"), "early")?;

        let until = Instant::now() + Duration::from_secs(10);
        while db.read(|s| s.get_local(&rp("new/early.txt")))?.is_none() {
            assert!(Instant::now() < until, "new/early.txt was never found");
            observer.poll(&mut db, Duration::from_millis(100), quick)?;
        }
        Ok(())
    }

    /// A new folder moved elsewhere before its second look, the move's events still queued
    /// (a sync ran meanwhile), stays the folder it was, with what is in it.
    #[test]
    fn a_new_folder_moved_before_its_second_look_stays_the_folder()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir(root.join("q"))?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        observer.catch_up(&mut db)?;
        // Only the events this test sends arrive.
        let (tx, rx) = channel();
        observer.watcher.as_mut().ok_or("no watcher")?.rx = rx;

        fs::create_dir(root.join("new"))?;
        fs::write(root.join("new/f.txt"), "f")?;
        let created = Event::new(EventKind::Create(CreateKind::Folder)).add_path(root.join("new"));
        tx.send(Ok(created))?;
        let quick = Debounce {
            quiet: Duration::from_millis(10),
            max_delay: Duration::from_secs(1),
        };
        let report = observer
            .poll(&mut db, Duration::from_secs(1), quick)?
            .ok_or("no batch")?;
        assert_eq!(report.new_folders, [rp("new")]);
        let node_at =
            |db: &mut StateDb, path: &str| -> Result<Option<hbsync_types::NodeId>, StateError> {
                Ok(db.read(|s| s.get_local(&rp(path)))?.map(|row| row.node))
            };
        let folder = node_at(&mut db, "new")?.ok_or("no row")?;
        let file = node_at(&mut db, "new/f.txt")?.ok_or("no row")?;

        fs::rename(root.join("new"), root.join("q/new"))?;
        let renamed = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        let renamed = Event::new(renamed)
            .add_path(root.join("new"))
            .add_path(root.join("q/new"));
        tx.send(Ok(renamed))?;
        std::thread::sleep(RECHECK + Duration::from_millis(50));
        let until = Instant::now() + Duration::from_secs(10);
        while node_at(&mut db, "q/new")?.is_none() {
            assert!(Instant::now() < until, "q/new was never found");
            observer.poll(&mut db, Duration::from_millis(100), quick)?;
        }
        assert_eq!(node_at(&mut db, "q/new")?, Some(folder));
        assert_eq!(node_at(&mut db, "q/new/f.txt")?, Some(file));
        Ok(())
    }

    /// Folders asked of ([`LocalObserver::look_at`]) are looked at a moment later: a file
    /// gone from one with no event is gone then. A move's events queued meanwhile are taken
    /// with or before the look, and the folder moved out of one stays the folder it was.
    #[test]
    fn folders_asked_of_are_looked_at_after_the_queue() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join("d/sub"))?;
        fs::create_dir_all(root.join("x"))?;
        fs::create_dir(root.join("q"))?;
        fs::write(root.join("d/sub/f.txt"), "f")?;
        fs::write(root.join("x/lost.txt"), "lost")?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        observer.catch_up(&mut db)?;
        // Only the events this test sends arrive.
        let (tx, rx) = channel();
        observer.watcher.as_mut().ok_or("no watcher")?.rx = rx;
        let node_at = |db: &mut StateDb, path: &str| -> Result<_, StateError> {
            Ok(db.read(|s| s.get_local(&rp(path)))?.map(|row| row.node))
        };
        let folder = node_at(&mut db, "d/sub")?.ok_or("no row")?;
        let file = node_at(&mut db, "d/sub/f.txt")?.ok_or("no row")?;

        // A delete whose event never comes, and a move whose events are queued.
        fs::remove_file(root.join("x/lost.txt"))?;
        fs::rename(root.join("d/sub"), root.join("q/sub"))?;
        let renamed = EventKind::Modify(ModifyKind::Name(RenameMode::Both));
        let renamed = Event::new(renamed)
            .add_path(root.join("d/sub"))
            .add_path(root.join("q/sub"));
        tx.send(Ok(renamed))?;
        observer.look_at([rp("d"), rp("x")]);
        let quick = Debounce {
            quiet: Duration::from_millis(10),
            max_delay: Duration::from_secs(1),
        };
        let until = Instant::now() + Duration::from_secs(10);
        while node_at(&mut db, "x/lost.txt")?.is_some() {
            assert!(Instant::now() < until, "x/lost.txt was never found gone");
            observer.poll(&mut db, Duration::from_millis(100), quick)?;
        }
        assert_eq!(node_at(&mut db, "q/sub")?, Some(folder));
        assert_eq!(node_at(&mut db, "q/sub/f.txt")?, Some(file));
        Ok(())
    }

    /// A large file being written is left unhashed at each batch, and read by a look of the
    /// observer's own once it has been quiet long enough: no event comes for that.
    #[test]
    fn a_file_being_written_is_read_once_it_is_quiet() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        opts.settle = Some(Settle {
            from_size: 1,
            quiet: Duration::from_millis(500),
        });
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        observer.catch_up(&mut db)?;
        // Only the events this test sends arrive.
        let (tx, rx) = channel();
        observer.watcher.as_mut().ok_or("no watcher")?.rx = rx;
        let quick = Debounce {
            quiet: Duration::from_millis(10),
            max_delay: Duration::from_secs(1),
        };
        let path = root.join("big");
        let mut file = fs::File::create(&path)?;
        for step in 0..3 {
            std::io::Write::write_all(&mut file, b"some more bytes")?;
            let event = Event::new(EventKind::Modify(ModifyKind::Any)).add_path(path.clone());
            tx.send(Ok(event))?;
            let report = observer
                .poll(&mut db, Duration::from_secs(1), quick)?
                .ok_or("no batch")?;
            assert_eq!(report.hashed, 0, "step {step}: {report:?}");
            assert_eq!(report.young.len(), 1, "step {step}: {report:?}");
            assert!(observer.deadline().is_some());
        }
        let row = db.read(|s| s.get_local(&rp("big")))?.ok_or("no row")?;
        assert_eq!(row.hash, None);

        // No more writes, and no event: read by the observer's look.
        let until = Instant::now() + Duration::from_secs(10);
        let mut hashed = 0;
        while db
            .read(|s| s.get_local(&rp("big")))?
            .and_then(|r| r.hash)
            .is_none()
        {
            assert!(Instant::now() < until, "never read");
            if let Some(report) = observer.poll(&mut db, Duration::from_millis(50), quick)? {
                hashed += report.hashed;
            }
        }
        assert_eq!(hashed, 1);
        assert!(observer.young.is_empty());
        Ok(())
    }

    /// The looks at a file being written: the first once it may have been quiet long enough;
    /// one finding it written to since waits 3, 6, 12 … 60 s for the next, one finding it
    /// unchanged only till it has been quiet long enough, and a batch moves none. Read or gone,
    /// it is let go.
    #[test]
    fn a_look_that_finds_a_file_still_written_waits_longer()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let opts = ScanOptions::for_root(dir.path(), hbsync_fileio::HashAlgorithm::Blake3);
        let mut observer = LocalObserver::start(dir.path(), opts);
        let a = rp("a");
        let seen = |mtime_ns: i64, left: u64| ScanReport {
            young: vec![crate::scan::Young {
                path: rp("a"),
                mtime_ns,
                left: Duration::from_secs(left),
            }],
            ..ScanReport::default()
        };
        let batch: &[RelPath] = &[];
        let looked = [a.clone()];
        // How long till the next look, in whole seconds, and the wait after it.
        let next = |o: &LocalObserver| -> Option<(u64, u64)> {
            let w = o.young.get(&rp("a"))?;
            let left = w.at.saturating_duration_since(Instant::now());
            Some((
                (left + Duration::from_millis(500)).as_secs(),
                w.wait.as_secs(),
            ))
        };
        observer.note_young(&seen(1, 4), batch);
        assert_eq!(next(&observer), Some((4, 3)));
        // A batch sees it again, written to: its look stays.
        observer.note_young(&seen(2, 5), batch);
        assert_eq!(next(&observer), Some((4, 3)));
        observer.note_young(&seen(3, 5), &looked);
        assert_eq!(next(&observer), Some((5, 6)));
        observer.note_young(&seen(4, 5), &looked);
        assert_eq!(next(&observer), Some((6, 12)));
        observer.note_young(&seen(5, 5), &looked);
        assert_eq!(next(&observer), Some((12, 24)));
        // Unchanged since the last look: only till it is quiet.
        observer.note_young(&seen(5, 2), &looked);
        assert_eq!(next(&observer), Some((2, 24)));
        // A batch saw it written to; quiet since: only till it is quiet.
        observer.note_young(&seen(6, 5), batch);
        observer.note_young(&seen(6, 3), &looked);
        assert_eq!(next(&observer), Some((3, 24)));
        for mtime in 7..11 {
            observer.note_young(&seen(mtime, 5), &looked);
        }
        assert_eq!(next(&observer), Some((60, 60)));
        // Read (or gone): let go.
        observer.note_young(&ScanReport::default(), &looked);
        assert_eq!(next(&observer), None);
        Ok(())
    }

    #[test]
    fn observer_picks_up_live_changes() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join("a/b"))?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        assert!(observer.has_watcher(), "{:?}", observer.watcher_error);
        observer.catch_up(&mut db)?;

        fs::write(root.join("a/b/live.txt"), b"hello")?;
        let debounce = Debounce {
            quiet: Duration::from_millis(200),
            max_delay: Duration::from_secs(2),
        };
        let mut added = 0;
        let deadline = Instant::now() + Duration::from_secs(20);
        while added == 0 && Instant::now() < deadline {
            if let Some(report) = observer.poll(&mut db, Duration::from_secs(2), debounce)? {
                added += report.added;
            }
        }
        assert_eq!(added, 1);
        let path = rp("a/b/live.txt");
        assert!(db.read(|s| s.get_local(&path))?.is_some());
        Ok(())
    }

    /// Tagging a file (in Finder, in Dolphin) changes nothing but an attribute: the watcher
    /// still reports it, and the rescan reads the new tags and marks the node dirty.
    #[test]
    fn observer_picks_up_a_tag_change() -> Result<(), Box<dyn std::error::Error>> {
        use hbsync_platform::tags::{self, Tag, Tags};
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join("a"))?;
        fs::write(root.join("a/doc.txt"), b"hello")?;
        if !tags::CAN_TAG || tags::write(&root.join("a"), &Tags::default())?.is_none() {
            eprintln!("no tags here; skipped");
            return Ok(());
        }
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        assert!(observer.has_watcher(), "{:?}", observer.watcher_error);
        observer.catch_up(&mut db)?;
        let path = rp("a/doc.txt");
        let node = db
            .read(|s| s.get_local(&path))?
            .map(|r| r.node)
            .ok_or("not scanned")?;
        db.write(|s| s.folder().clear_dirty(node))?;

        std::thread::sleep(Duration::from_millis(20)); // past a coarse clock tick
        let red = Tags::new([Tag::new("Red", 6)]);
        tags::write(&root.join("a/doc.txt"), &red)?;
        let debounce = Debounce {
            quiet: Duration::from_millis(200),
            max_delay: Duration::from_secs(2),
        };
        let deadline = Instant::now() + Duration::from_secs(20);
        while !db.read(|s| s.is_dirty(node))? && Instant::now() < deadline {
            observer.poll(&mut db, Duration::from_secs(2), debounce)?;
        }
        assert!(
            db.read(|s| s.is_dirty(node))?,
            "the tag change went unnoticed"
        );
        let read = db.read(|s| s.get_local(&path))?.and_then(|r| r.tags);
        assert_eq!(
            read.map(|t| t.iter().map(|t| t.name.clone()).collect::<Vec<_>>()),
            Some(vec!["Red".to_owned()])
        );
        Ok(())
    }

    /// Idle, the observer neither rings nor asks to be polled; a change rings once however
    /// many follow before the poll, and so does a touch of the ignore rules.
    #[test]
    fn the_bell_rings_once_per_poll_and_never_while_idle() -> Result<(), Box<dyn std::error::Error>>
    {
        use std::sync::atomic::AtomicUsize;
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join(".hbsync"))?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let rang = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&rang);
        let bell: Bell = Arc::new(move || {
            counter.fetch_add(1, Ordering::SeqCst);
        });
        let mut observer = LocalObserver::watching(&root, opts, Some(bell), None);
        observer.journal = None;
        observer.catch_up(&mut db)?;
        let quick = Debounce {
            quiet: Duration::from_millis(50),
            max_delay: Duration::from_secs(1),
        };
        let wait_for = |what: &str, done: &dyn Fn() -> bool| -> Result<(), String> {
            let until = Instant::now() + Duration::from_secs(10);
            while !done() {
                if Instant::now() > until {
                    return Err(format!("timed out waiting until {what}"));
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(())
        };
        // Whatever starting the watch delivered.
        std::thread::sleep(Duration::from_millis(300));
        while observer.poll(&mut db, Duration::ZERO, quick)?.is_some() {}
        rang.store(0, Ordering::SeqCst);

        std::thread::sleep(Duration::from_millis(500));
        assert_eq!(rang.load(Ordering::SeqCst), 0, "idle: no ring");
        assert_eq!(observer.deadline(), None, "idle: nothing to poll for");
        assert!(observer.poll(&mut db, Duration::ZERO, quick)?.is_none());

        fs::write(root.join("a.txt"), "a")?;
        wait_for("a change rings", &|| rang.load(Ordering::SeqCst) == 1)?;
        fs::write(root.join("b.txt"), "b")?;
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(rang.load(Ordering::SeqCst), 1, "once until the poll");
        assert!(observer.poll(&mut db, Duration::ZERO, quick)?.is_some());
        for name in ["a.txt", "b.txt"] {
            assert!(db.read(|s| s.get_local(&rp(name)))?.is_some(), "{name}");
        }
        // FSEvents can deliver `.hbsync`'s creation late, or fold it into a rescan, so on
        // macOS a stray touch may show here (it costs one read of the rules, no sync). Taken
        // either way, so the rules' own write below is what sets it.
        let touched = observer.rules_touched();
        if !cfg!(target_os = "macos") {
            assert!(!touched, "a file's change touched the rules");
        }

        fs::write(root.join(".hbsync").join("ignore"), "*.tmp\n")?;
        wait_for("the rules ring", &|| rang.load(Ordering::SeqCst) == 2)?;
        assert!(observer.rules_touched());
        assert!(!observer.rules_touched(), "taken");

        // Reading them (as the runner does to compare them) is no change. The write's last
        // events may still come first.
        std::thread::sleep(Duration::from_millis(300));
        while observer.poll(&mut db, Duration::ZERO, quick)?.is_some() {}
        observer.rules_touched();
        let before = rang.load(Ordering::SeqCst);
        fs::read_to_string(root.join(".hbsync").join("ignore"))?;
        std::thread::sleep(Duration::from_millis(300));
        assert_eq!(rang.load(Ordering::SeqCst), before, "a read rang");
        assert!(!observer.rules_touched());

        // A marker made in a folder at the top rings too, though nothing of it is recorded
        // (it is junk): the folder of shares that gets its own back holds what other
        // identities share again.
        fs::create_dir(root.join("Shared"))?;
        wait_for("the folder is seen", &|| observer.shared_touched())?;
        std::thread::sleep(Duration::from_millis(300));
        while observer.poll(&mut db, Duration::ZERO, quick)?.is_some() {}
        observer.shared_touched();
        let before = rang.load(Ordering::SeqCst);
        fs::write(crate::layout::shared_marker(&root.join("Shared")), "")?;
        wait_for("the marker rings", &|| rang.load(Ordering::SeqCst) > before)?;
        wait_for("the marker is seen", &|| observer.shared_touched())?;
        Ok(())
    }

    /// A watcher of its own whose OS watcher went (its thread ended) has its queue closed,
    /// which is how it is found gone: nothing else holds the sending end.
    #[test]
    fn the_queue_closes_as_the_os_watcher_goes() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let feeds = Feeds::default();
        let gives = Feed::Gives(feeds.clone());
        let mut watcher = LiveWatcher::start(&root, Arc::default(), None, Some(&gives))?;
        // (The OS watcher let go, with the handler it holds; what is put in its place takes
        // from nobody.)
        let nobody = Source::Fed(Feeds::default(), 0, Instant::now());
        drop(std::mem::replace(&mut watcher.source, nobody));
        let batch = watcher.next_batch(Duration::from_secs(10), Debounce::default(), || {});
        assert!(batch.is_some_and(|batch| batch.rescan_all));
        assert!(watcher.gone.load(Ordering::Relaxed));
        Ok(())
    }

    /// A watcher whose OS side stopped is dropped after one full rescan: the folder is left
    /// to the look, not rescanned in a loop.
    #[test]
    fn a_watcher_that_stopped_is_dropped() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        // As on macOS and Windows: a journal.
        observer.journal = Some(Box::new(ClockJournal(Instant::now())));
        observer.watcher.as_mut().ok_or("no watcher")?.rx = channel().1;
        assert!(
            observer
                .poll(&mut db, Duration::ZERO, Debounce::default())?
                .is_some()
        );
        assert!(!observer.has_watcher());
        assert!(observer.watcher_error.is_some());
        assert_eq!(observer.deadline(), None);
        Ok(())
    }

    /// A batch whose journal position wasn't stored asks to be polled: a position is taken
    /// then, and stored once a quiet period has passed with no change. Polled as the runner
    /// does, at the deadline the observer gives; only the events the test sends arrive (an OS
    /// may still deliver some of its own, FSEvents a moment late).
    #[test]
    fn an_unsaved_position_is_stored_after_a_quiet_period() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        observer.journal = Some(Box::new(ClockJournal(Instant::now())));
        let (_tx, rx) = channel();
        observer.watcher.as_mut().ok_or("no watcher")?.rx = rx;
        let quiet = Debounce {
            quiet: Duration::from_millis(50),
            max_delay: Duration::from_secs(1),
        };
        let stored = |db: &mut StateDb| db.read(|s| s.get_kv(keys::JOURNAL_CURSOR));
        observer.unsaved = true;
        assert!(observer.deadline().is_some_and(|at| at <= Instant::now()));
        let taken = Instant::now();
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        let at = observer.deadline().ok_or("no deadline")?;
        assert!(at >= taken + quiet.quiet, "a quiet period later");
        // Until it is stored, as the runner polls: never before the quiet period.
        let until = Instant::now() + Duration::from_secs(10);
        while stored(&mut db)?.is_none() {
            assert!(Instant::now() < until, "never stored");
            let polled = Instant::now();
            assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
            if stored(&mut db)?.is_some() {
                assert!(polled >= at, "stored before the quiet period");
                break;
            }
            let next = observer.deadline().ok_or("no deadline while unsaved")?;
            std::thread::sleep(next.saturating_duration_since(Instant::now()));
        }
        assert_eq!(observer.deadline(), None, "nothing more to do");
        Ok(())
    }

    /// An observer that takes its events from another folder's watcher stores no position
    /// while that one doesn't watch (it is told nothing then, and a position stored would
    /// pass over what changed), nor one taken under a watcher that another has replaced
    /// since; and it isn't polled for one meanwhile.
    #[test]
    fn no_position_is_stored_while_the_watcher_it_takes_from_is_away()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let theirs = root.join("Shared/tom");
        std::fs::create_dir_all(&theirs)?;
        let feeds = Feeds::default();
        let (gives, takes) = (Feed::Gives(feeds.clone()), Feed::Takes(feeds.clone()));
        let opts = ScanOptions::for_root(&theirs, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::watching(&theirs, opts, None, Some(takes));
        observer.journal = Some(Box::new(ClockJournal(Instant::now())));
        let quiet = Debounce {
            quiet: Duration::from_millis(50),
            max_delay: Duration::from_secs(1),
        };
        let stored = |db: &mut StateDb| db.read(|s| s.get_kv(keys::JOURNAL_CURSOR));

        // None gives: nothing taken, and no poll asked for it.
        observer.unsaved = true;
        assert!(!observer.has_watcher());
        assert_eq!(observer.deadline(), None);
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert!(observer.settling.is_none() && stored(&mut db)?.is_none());

        // One gives (its events put aside: only what the test sends comes), a position is
        // taken; another gives in its place before the quiet period ends: not stored.
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let main = LocalObserver::watching(&root, opts.clone(), None, Some(gives.clone()));
        assert!(observer.has_watcher());
        let (_tx, rx) = channel();
        observer.watcher.as_mut().ok_or("no watcher")?.rx = rx;
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert!(observer.settling.is_some());
        let again = LocalObserver::watching(&root, opts, None, Some(gives));
        drop(main);
        std::thread::sleep(quiet.quiet * 2);
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert!(stored(&mut db)?.is_none() && observer.unsaved);

        // Under the one that gives now, but its thread handled something meanwhile (what
        // was made before the position may wait behind more): not stored.
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert!(observer.settling.is_some());
        feeds.0.handled.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(quiet.quiet * 2);
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert!(stored(&mut db)?.is_none() && observer.unsaved);

        // Under it throughout, its thread idle: stored.
        let until = Instant::now() + Duration::from_secs(10);
        while stored(&mut db)?.is_none() {
            assert!(Instant::now() < until, "never stored");
            assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
            std::thread::sleep(Duration::from_millis(20));
        }
        drop(again);
        Ok(())
    }

    /// A quiet folder's stored position is given up for a newer one when its journal says it
    /// is getting old (#607): the journal is asked now and then, not right after start-up,
    /// and a new position is taken and stored only on a yes, after a quiet period like any
    /// other. With none stored, one is taken.
    #[test]
    fn a_position_getting_old_is_replaced_while_the_folder_is_quiet()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        let (old, asked) = (
            Arc::new(AtomicBool::new(false)),
            Arc::new(AtomicUsize::new(0)),
        );
        observer.journal = Some(Box::new(AgingJournal {
            clock: ClockJournal(Instant::now()),
            old: Arc::clone(&old),
            asked: Arc::clone(&asked),
        }));
        let (_tx, rx) = channel();
        observer.watcher.as_mut().ok_or("no watcher")?.rx = rx;
        let quiet = Debounce {
            quiet: Duration::from_millis(50),
            max_delay: Duration::from_secs(1),
        };
        let stored = |db: &mut StateDb| db.read(|s| s.get_kv(keys::JOURNAL_CURSOR));
        db.write(|s| s.folder().set_kv(keys::JOURNAL_CURSOR, "start-up's"))?;

        // Nothing is asked before long (start-up has just stored one), and no deadline is
        // given for the asking: it comes with a poll made for another reason.
        assert!(observer.aging_due > Instant::now() + AGING_ASKED / 2);
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 0);
        assert_eq!(observer.deadline(), None);
        // Asked then, and not getting old: nothing is taken, and it is asked again later.
        observer.aging_due = Instant::now();
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 1);
        assert!(!observer.unsaved && observer.settling.is_none());
        assert_eq!(stored(&mut db)?.as_deref(), Some("start-up's"));
        assert!(observer.aging_due > Instant::now() + AGING_ASKED / 2);
        assert_eq!(observer.deadline(), None);

        // Getting old: a new one is taken and, a quiet period later, stored (the poll for
        // that has its deadline, as an unsaved batch's).
        old.store(true, Ordering::SeqCst);
        observer.aging_due = Instant::now();
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert!(observer.deadline().is_some(), "polled again to store it");
        let until = Instant::now() + Duration::from_secs(10);
        while stored(&mut db)?.as_deref() == Some("start-up's") {
            assert!(Instant::now() < until, "never replaced");
            std::thread::sleep(quiet.quiet);
            assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        }
        assert_eq!(asked.load(Ordering::SeqCst), 2, "asked once for it");
        assert!(!observer.unsaved);

        // None stored (start-up couldn't): one is taken at the next asking, unasked.
        db.write(|s| s.folder().delete_kv(keys::JOURNAL_CURSOR))?;
        old.store(false, Ordering::SeqCst);
        observer.aging_due = Instant::now();
        let until = Instant::now() + Duration::from_secs(10);
        while stored(&mut db)?.is_none() {
            assert!(Instant::now() < until, "never stored");
            assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
            std::thread::sleep(quiet.quiet);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// A folder that takes its events from another's watcher gives a position taken for the
    /// journal's age up when that watcher's thread was busy in the quiet period: it isn't
    /// taken again every quiet period (as a batch's is, which holds changes), only when the
    /// journal is asked again.
    #[test]
    fn an_aging_position_is_given_up_while_the_giving_watcher_is_busy()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let theirs = root.join("Shared/tom");
        std::fs::create_dir_all(&theirs)?;
        let feeds = Feeds::default();
        let (gives, takes) = (Feed::Gives(feeds.clone()), Feed::Takes(feeds.clone()));
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let main = LocalObserver::watching(&root, opts, None, Some(gives));
        let opts = ScanOptions::for_root(&theirs, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::watching(&theirs, opts, None, Some(takes));
        let asked = Arc::new(AtomicUsize::new(0));
        observer.journal = Some(Box::new(AgingJournal {
            clock: ClockJournal(Instant::now()),
            old: Arc::new(AtomicBool::new(true)),
            asked: Arc::clone(&asked),
        }));
        let (_tx, rx) = channel();
        observer.watcher.as_mut().ok_or("no watcher")?.rx = rx;
        let quiet = Debounce {
            quiet: Duration::from_millis(50),
            max_delay: Duration::from_secs(1),
        };
        let stored = |db: &mut StateDb| db.read(|s| s.get_kv(keys::JOURNAL_CURSOR));
        db.write(|s| s.folder().set_kv(keys::JOURNAL_CURSOR, "start-up's"))?;

        // Getting old: one is taken; the giving thread handles something meanwhile.
        observer.aging_due = Instant::now();
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert!(observer.settling.is_some() && observer.unsaved);
        feeds.0.handled.fetch_add(1, Ordering::Relaxed);
        std::thread::sleep(quiet.quiet * 2);
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        // Given up: nothing stored, nothing taken again, no poll asked for.
        assert_eq!(stored(&mut db)?.as_deref(), Some("start-up's"));
        assert!(!observer.unsaved && observer.settling.is_none());
        assert_eq!(observer.deadline(), None);
        assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
        assert_eq!(asked.load(Ordering::SeqCst), 1);

        // Asked again later, that thread idle: stored.
        observer.aging_due = Instant::now();
        let until = Instant::now() + Duration::from_secs(10);
        while stored(&mut db)?.as_deref() == Some("start-up's") {
            assert!(Instant::now() < until, "never replaced");
            assert!(observer.poll(&mut db, Duration::ZERO, quiet)?.is_none());
            std::thread::sleep(quiet.quiet);
        }
        assert_eq!(asked.load(Ordering::SeqCst), 2);
        drop(main);
        Ok(())
    }

    /// A journal whose positions get old ([`ChangeJournal::ages`]) when `old` says, counting
    /// how often it is asked.
    #[derive(Debug)]
    struct AgingJournal {
        clock: ClockJournal,
        old: Arc<AtomicBool>,
        asked: Arc<AtomicUsize>,
    }

    impl ChangeJournal for AgingJournal {
        fn now(&mut self) -> Result<String, hbsync_platform::journal::JournalError> {
            self.clock.now()
        }
        fn since(
            &mut self,
            cursor: &str,
        ) -> Result<hbsync_platform::journal::JournalDelta, hbsync_platform::journal::JournalError>
        {
            self.clock.since(cursor)
        }
        fn ages(&self) -> bool {
            true
        }
        fn aging(&mut self, _: &str) -> bool {
            self.asked.fetch_add(1, Ordering::SeqCst);
            self.old.load(Ordering::SeqCst)
        }
    }

    /// A journal whose position is the time since the test started.
    #[derive(Debug)]
    struct ClockJournal(Instant);

    impl ChangeJournal for ClockJournal {
        fn now(&mut self) -> Result<String, hbsync_platform::journal::JournalError> {
            Ok(format!("{:020}", self.0.elapsed().as_nanos()))
        }
        fn since(
            &mut self,
            _: &str,
        ) -> Result<hbsync_platform::journal::JournalDelta, hbsync_platform::journal::JournalError>
        {
            Err(hbsync_platform::journal::JournalError::Unusable(
                "test".into(),
            ))
        }
    }

    /// A file never quiet long enough is read all the same once it has been left for
    /// [`READ_ANYWAY`], and left as long again before the next such read.
    #[test]
    fn a_file_never_quiet_is_read_anyway() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        opts.settle = Some(Settle {
            from_size: 1,
            quiet: Duration::from_secs(3600),
        });
        let mut db = StateDb::open_in_memory()?;
        fs::write(root.join("log"), b"appended all the time")?;
        let mut observer = LocalObserver::start(&root, opts.clone());
        assert_eq!(scan(&mut db, &root, &opts)?.young.len(), 1);
        let mtime_ns = hbsync_platform::stat(&root.join("log"))?.mtime_ns;
        let long_ago = Instant::now()
            .checked_sub(READ_ANYWAY + Duration::from_secs(1))
            .ok_or("clock")?;
        let mut waiting = Waiting::first(Instant::now(), mtime_ns);
        waiting.since = long_ago;
        observer.young.insert(rp("log"), waiting);
        let report = observer
            .poll(&mut db, Duration::ZERO, Debounce::default())?
            .ok_or("not read")?;
        assert_eq!((report.hashed, report.young.len()), (1, 0), "{report:?}");
        assert!(observer.young.is_empty());
        Ok(())
    }

    /// A journal that names nothing: no change since the stored position.
    #[derive(Debug)]
    struct StillJournal;

    impl ChangeJournal for StillJournal {
        fn now(&mut self) -> Result<String, hbsync_platform::journal::JournalError> {
            Ok("still".into())
        }
        fn since(
            &mut self,
            _: &str,
        ) -> Result<hbsync_platform::journal::JournalDelta, hbsync_platform::journal::JournalError>
        {
            Ok(hbsync_platform::journal::JournalDelta {
                cursor: "still".into(),
                ..Default::default()
            })
        }
    }

    /// A file a scan left unhashed while it was written, the client stopped before it looked
    /// again: the catch-up after a restart reads only what the journal names, which isn't it
    /// (its last change came before the stored position). The observer looks at it again
    /// itself, at its first poll.
    #[test]
    fn a_file_left_unhashed_before_a_restart_is_looked_at_again()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let mut opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        fs::write(root.join("big"), b"being written")?;
        opts.settle = Some(Settle {
            from_size: 1,
            quiet: Duration::from_secs(60),
        });
        let report = scan(&mut db, &root, &opts)?;
        assert_eq!(report.young.len(), 1, "{report:?}");
        db.write(|s| s.folder().set_kv(keys::JOURNAL_CURSOR, "still"))?;
        // Quiet since.
        let old =
            hbsync_platform::meta::system_time_ns(std::time::SystemTime::now()) - 120_000_000_000;
        hbsync_platform::ops::set_mtime(&root.join("big"), old)?;

        let mut observer = LocalObserver::start(&root, opts);
        observer.journal = Some(Box::new(StillJournal));
        let caught = observer.catch_up(&mut db)?;
        assert_eq!(caught.tier, crate::Tier::Journal { dirs: 0 });
        assert!(observer.deadline().is_some_and(|at| at <= Instant::now()));
        let report = observer
            .poll(&mut db, Duration::ZERO, Debounce::default())?
            .ok_or("not looked at")?;
        assert_eq!(report.hashed, 1, "{report:?}");
        let row = db.read(|s| s.get_local(&rp("big")))?.ok_or("no row")?;
        assert!(row.hash.is_some());
        Ok(())
    }

    /// The stored journal position must never pass a change that isn't recorded yet: after a
    /// crash, catch-up replays only what comes after it.
    #[test]
    fn stored_position_never_passes_an_unrecorded_change() -> Result<(), Box<dyn std::error::Error>>
    {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        let opts = ScanOptions::for_root(&root, hbsync_fileio::HashAlgorithm::Blake3);
        let mut db = StateDb::open_in_memory()?;
        let mut observer = LocalObserver::start(&root, opts);
        let clock = Instant::now();
        observer.journal = Some(Box::new(ClockJournal(clock)));
        // The OS events come from a delay line instead: each one arrives DELAY after its
        // change, as FSEvents-style delivery can. That is longer than a busy batch lasts
        // (MAX_DELAY), so batches are cut off with older events still queued, and only the
        // drained rule keeps the position back; and shorter than the quiet period, the bound
        // the guarantee rests on. When the delay line itself falls behind by a whole quiet
        // period (a stalled thread on a busy machine), the OS it plays broke that bound, and a
        // change whose event came that late proves nothing.
        const DELAY: Duration = Duration::from_millis(60);
        const MAX_DELAY: Duration = Duration::from_millis(30);
        const QUIET: Duration = Duration::from_millis(100);
        let (tx, rx) = channel();
        let _keep_connected = tx.clone();
        if let Some(w) = observer.watcher.as_mut() {
            w.rx = rx;
        }
        // Known folders, so each event leads to a rescan of its own folder only.
        for i in 0..400 {
            fs::create_dir(root.join(format!("d{i}")))?;
        }
        scan(&mut db, &root, &observer.opts)?;

        let (to_delay, delayed) = channel::<(Instant, PathBuf, String)>();
        // When each change's event was actually delivered.
        let delivered: Arc<Mutex<HashMap<String, u128>>> = Arc::default();
        let sent = delivered.clone();
        let delay_line = std::thread::spawn(move || {
            for (at, path, rel) in delayed {
                std::thread::sleep((at + DELAY).saturating_duration_since(Instant::now()));
                if let Ok(mut sent) = sent.lock() {
                    sent.insert(rel, clock.elapsed().as_nanos());
                }
                let event = Event::new(EventKind::Create(CreateKind::File)).add_path(path);
                let _ = tx.send(Ok(event));
            }
        });
        // A busy writer: a new file every 2 ms, each in another folder, for about a second.
        let written: Arc<Mutex<Vec<(u128, String)>>> = Arc::default();
        let (writer_root, log) = (root.clone(), written.clone());
        let writer = std::thread::spawn(move || -> std::io::Result<()> {
            for i in 0..400 {
                let rel = format!("d{i}/f");
                let before = clock.elapsed().as_nanos();
                fs::write(writer_root.join(&rel), b"x")?;
                log.lock()
                    .map_err(|_| std::io::Error::other("poisoned"))?
                    .push((before, rel.clone()));
                let _ = to_delay.send((Instant::now(), writer_root.join(&rel), rel.clone()));
                std::thread::sleep(Duration::from_millis(2));
            }
            Ok(())
        });
        // Checked after every poll: the process could die at any of those points.
        let late = std::cell::RefCell::new(std::collections::HashSet::new());
        let check = |db: &mut StateDb| -> Result<(), String> {
            let Some(stored) = db
                .read(|s| s.get_kv(keys::JOURNAL_CURSOR))
                .map_err(|e| e.to_string())?
            else {
                return Ok(());
            };
            let stored: u128 = stored.parse().map_err(|_| "bad position")?;
            let written = written.lock().map_err(|_| "poisoned")?.clone();
            for (at, rel) in written.iter().filter(|(at, _)| *at < stored) {
                let path = rp(rel);
                if db
                    .read(|s| s.get_local(&path))
                    .map_err(|e| e.to_string())?
                    .is_none()
                {
                    let arrived = delivered.lock().map_err(|_| "poisoned")?.get(rel).copied();
                    let latency = arrived.unwrap_or_else(|| clock.elapsed().as_nanos()) - at;
                    if latency >= QUIET.as_nanos() {
                        late.borrow_mut().insert(rel.clone());
                        continue;
                    }
                    return Err(format!(
                        "{rel} (written at {at}) is before {stored}, unrecorded"
                    ));
                }
            }
            Ok(())
        };
        // While the writer runs, batches are cut off by max_delay.
        let busy = Debounce {
            quiet: QUIET,
            max_delay: MAX_DELAY,
        };
        while !writer.is_finished() {
            observer.poll(&mut db, Duration::from_millis(500), busy)?;
            check(&mut db)?;
        }
        writer.join().map_err(|_| "writer panicked")??;
        // Then the queue drains and the position catches up.
        let _ = delay_line.join();
        let quiet = Debounce {
            quiet: QUIET,
            max_delay: Duration::from_secs(5),
        };
        while observer
            .poll(&mut db, Duration::from_millis(300), quiet)?
            .is_some()
        {
            check(&mut db)?;
        }
        check(&mut db)?;
        assert_eq!(
            db.read(|s| s.local_count())?,
            800,
            "every folder and file recorded"
        );
        assert!(
            db.read(|s| s.get_kv(keys::JOURNAL_CURSOR))?.is_some(),
            "a position was stored"
        );
        let late = late.borrow().len();
        if late > 0 {
            eprintln!(
                "{late} events came later than the quiet period (a busy machine): not counted"
            );
        }
        Ok(())
    }
}

/// Tests: a watcher that can't start, or stops (per folder: tests run side by side).
#[cfg(feature = "testkit")]
pub mod testkit {
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicBool, Ordering};

    pub(crate) static FAIL: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    pub(crate) static STOP: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());
    /// Whether any is asked for: the hook costs a batch nothing otherwise.
    static ANY: AtomicBool = AtomicBool::new(false);

    /// The next watcher started on `root` fails as out of inotify instances (`EMFILE`).
    pub fn fail_next_start(root: &Path) {
        add(&FAIL, root);
    }

    /// The watcher on `root` stops at its next batch, as one whose thread ended.
    pub fn stop(root: &Path) {
        add(&STOP, root);
    }

    fn add(list: &Mutex<Vec<PathBuf>>, root: &Path) {
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        list.lock().unwrap_or_else(|e| e.into_inner()).push(root);
        ANY.store(true, Ordering::SeqCst);
    }

    pub(crate) fn take(list: &Mutex<Vec<PathBuf>>, root: &Path) -> bool {
        if !ANY.load(Ordering::SeqCst) {
            return false;
        }
        let root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
        let mut list = list.lock().unwrap_or_else(|e| e.into_inner());
        match list.iter().position(|r| *r == root) {
            Some(i) => {
                list.swap_remove(i);
                true
            }
            None => false,
        }
    }
}
