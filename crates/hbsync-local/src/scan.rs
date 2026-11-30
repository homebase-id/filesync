//! Merging a walk into the state DB: the local half of catch-up.
//!
//! 1. **Streaming merge** of the walk against the `local` rows, both in [`RelPath`] order (the
//!    DB side is read folder by folder, depth first). Unchanged entries cost one comparison;
//!    only differences are kept in memory.
//! 2. **Identity** (sync-semantics §3): a vanished path whose file id or (for files) content
//!    hash shows up at a new path is a move and keeps its node id, and so is a vanished file's
//!    id showing up at a known path (moved onto that name); everything else new gets a fresh
//!    node id.
//! 3. **Hashing** only for files whose fingerprint changed (never at start for unchanged files),
//!    and, where the caller looks again ([`ScanOptions::settle`]), not while a large one is
//!    still being written.
//! 4. **Tags** are read with the metadata of every new or changed item (a tag change moves the
//!    change time).
//! 5. **One transaction** updates the `local` rows and marks every node whose local state changed
//!    as dirty.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use hbsync_fileio::{FileIoError, HashAlgorithm, hash_file};
use hbsync_platform::meta::system_time_ns;
use hbsync_platform::{EntryKind, FileId, FsFamily, LocalMeta, RelPath, tags};
use hbsync_state::{LocalRow, StateDb, StateError};
use hbsync_types::{ContentHash, NodeId, NodeKind, Tags};

use crate::filter::Filter;
use crate::layout;
use crate::walk::{SkipReason, WalkEvent, Walker};

#[derive(Debug, Clone)]
pub struct ScanOptions {
    pub algorithm: HashAlgorithm,
    /// Decides whether file ids can be trusted for move detection.
    pub fs_family: FsFamily,
    /// What is never synced (the client's own state folder, junk, ignored items).
    pub filter: Arc<Filter>,
    /// The volume tells names apart byte for byte (case-sensitive, no normalization folding),
    /// so a path names one entry whatever else is in its folder: a watcher's event is looked at
    /// by itself ([`rescan_entries`]). Otherwise only what a look at one path can't mistake.
    pub exact_names: bool,
    /// Large files being written are left unhashed till they are quiet ([`Settle`]); `None`
    /// hashes every changed file at once. Only for a caller that looks at what a scan left so
    /// again ([`ScanReport::young`]), as the live observer does.
    pub settle: Option<Settle>,
    /// A new file with nothing it may be (no vanished file of its size), of at least
    /// [`SEND_HASH_FROM`] bytes, isn't read: it is hashed as it is sent (sync semantics §3,
    /// Hash on send; [`LocalRow::send_hash`]). Off, every such file is hashed, and so is one
    /// that was left to be hashed on send (a file something waits for).
    pub hash_on_send: bool,
}

/// The size from which a new file is hashed as it is sent, not by the scan
/// ([`ScanOptions::hash_on_send`]): every size, as one read beats two whatever the size.
pub const SEND_HASH_FROM: u64 = 0;

/// Files being written: a large file changed a moment ago isn't hashed at every look while it
/// is written (each would read all of it, from the start, and each hash found would start an
/// upload), but once it has been quiet for a while. Left unhashed, it waits as any file not
/// hashed yet does (sync semantics §6.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Settle {
    /// Files from this size on: a smaller one is read again in a few milliseconds, and waiting
    /// would hold every save of a document.
    pub from_size: u64,
    /// A file modified less than this long ago (by its mtime) is being written.
    pub quiet: Duration,
}

impl Default for Settle {
    fn default() -> Self {
        Settle {
            from_size: 8 << 20,
            quiet: Duration::from_secs(5),
        }
    }
}

impl Settle {
    /// How long till `meta`, a file modified `now_ns`, has been quiet long enough; `None` if it
    /// has been already, or is too small to wait. A modification time ahead of the clock (set
    /// by an app, or another computer's clock) isn't recent: it would never get old.
    fn wait(&self, meta: &LocalMeta, now_ns: i64) -> Option<Duration> {
        let age = now_ns.checked_sub(meta.mtime_ns)?;
        let quiet = i64::try_from(self.quiet.as_nanos()).unwrap_or(i64::MAX);
        (meta.size >= self.from_size && (0..quiet).contains(&age))
            .then(|| Duration::from_nanos(u64::try_from(quiet - age).unwrap_or_default()))
    }
}

impl ScanOptions {
    /// The options for a sync root: its file system family (`Other` if it can't be told) and
    /// only the built-in filter (the client's state folder and junk).
    pub fn for_root(root: &Path, algorithm: HashAlgorithm) -> Self {
        ScanOptions {
            algorithm,
            fs_family: hbsync_platform::fskind::detect(root).unwrap_or(FsFamily::Other),
            filter: Arc::default(),
            exact_names: false,
            settle: None,
            hash_on_send: false,
        }
    }
}

/// What a scan found and did.
#[derive(Debug, Default)]
pub struct ScanReport {
    pub added: usize,
    pub removed: usize,
    pub modified: usize,
    pub moved: usize,
    pub hashed: usize,
    /// Nodes marked dirty.
    pub dirty: usize,
    /// Files that couldn't be hashed (locked, changing). They stay dirty and unhashed.
    pub unhashed: Vec<(RelPath, String)>,
    /// Large files left unhashed for now, being written ([`ScanOptions::settle`]): changed a
    /// moment ago, or while being read. Dirty and unhashed till a scan reads them.
    pub young: Vec<Young>,
    /// Folders whose contents are unknown this time; their DB rows were left alone.
    pub unreadable: Vec<RelPath>,
    pub skipped: Vec<(std::path::PathBuf, SkipReason)>,
    /// Folders seen for the first time.
    pub new_folders: Vec<RelPath>,
}

impl ScanReport {
    /// Takes in what another look found and did.
    pub fn add(&mut self, other: ScanReport) {
        self.added += other.added;
        self.removed += other.removed;
        self.modified += other.modified;
        self.moved += other.moved;
        self.hashed += other.hashed;
        self.dirty += other.dirty;
        self.unhashed.extend(other.unhashed);
        self.young.extend(other.young);
        self.unreadable.extend(other.unreadable);
        self.skipped.extend(other.skipped);
        self.new_folders.extend(other.new_folders);
    }
}

/// A file a scan left unhashed while it is written ([`ScanReport::young`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Young {
    pub path: RelPath,
    /// Its modification time as seen: one that moved since was written to meanwhile.
    pub mtime_ns: i64,
    /// How long till it has been quiet long enough to be read.
    pub left: Duration,
}

/// Runs a full tier-C scan of `root` and records the result in `db`.
pub fn scan(db: &mut StateDb, root: &Path, opts: &ScanOptions) -> Result<ScanReport, StateError> {
    let mut report = ScanReport::default();
    let diff = merge(
        db,
        Walker::new(root, &opts.filter),
        DbRows::tree(),
        opts,
        &mut report,
    )?;
    let plan = resolve(db, root, diff, opts, &mut report)?;
    apply(db, plan, &mut report)?;
    // (Everything was read: what was noted as moved too.)
    db.take_moved();
    Ok(report)
}

/// Rescans only the given folders: their direct entries, plus the full contents of any child
/// folder that is new or was replaced. This is what a journal or watcher event leads to.
///
/// A folder that no longer exists, or that the DB doesn't know yet, is replaced by its nearest
/// known ancestor. Moves between the rescanned folders are detected, since all of them go
/// through one identity pass.
pub fn rescan_dirs(
    db: &mut StateDb,
    root: &Path,
    dirs: &[RelPath],
    opts: &ScanOptions,
) -> Result<ScanReport, StateError> {
    rescan_entries(db, root, dirs, &[], opts)
}

/// [`rescan_dirs`] for one who has no word of what happened in `dirs` (the engine, after an
/// operation found an item not as recorded): what the folders show is taken, but where one
/// end of a move may be among it (a row gone that this look doesn't find, or something new
/// that a row elsewhere holds) nothing of the look is (`None`): the observer's pass, which
/// sees both ends, tells where it went (sync semantics §3).
pub fn look_again(
    db: &mut StateDb,
    root: &Path,
    dirs: &[RelPath],
    opts: &ScanOptions,
) -> Result<Option<ScanReport>, StateError> {
    let mut report = ScanReport::default();
    let diff = rescan_diff(db, root, dirs, &[], opts, &mut report)?;
    // The other end of a move: what is new here but held by a row elsewhere (one this look
    // doesn't find gone) is that row's item, which the pass that sees it gone there tells.
    if opts.fs_family.has_stable_file_ids() {
        let gone: HashSet<FileId> = (diff.removed.iter())
            .map(|r| r.fingerprint.file_id)
            .collect();
        let new = diff.added.iter().map(|(_, meta)| meta.file_id);
        let held = db.read(|s| {
            for id in new.filter(|id| !gone.contains(id)) {
                if !s.local_by_file_id(&id)?.is_empty() {
                    return Ok(true);
                }
            }
            Ok(false)
        })?;
        if held {
            return Ok(None);
        }
    }
    let plan = resolve(db, root, diff, opts, &mut report)?;
    if report.removed > 0 {
        return Ok(None);
    }
    apply(db, plan, &mut report)?;
    Ok(Some(report))
}

/// [`rescan_dirs`] for `dirs`, and a look at each of `entries` by itself (what a watcher's
/// events name, all of them: both names of a rename): one `stat` and one row instead of the
/// whole folder. An entry is looked at alone only where that can't mistake anything: a file
/// the filter lets through, in a known folder that is still the one recorded. Where the
/// folder's names are byte-exact ([`ScanOptions::exact_names`], and not a casefold folder) a
/// new name too, if no other row holds its file id; elsewhere only the same file still at its
/// row's path, or a row's name with nothing there. Anything else, and a folder with many
/// entries, rescans the folder.
pub fn rescan_entries(
    db: &mut StateDb,
    root: &Path,
    dirs: &[RelPath],
    entries: &[RelPath],
    opts: &ScanOptions,
) -> Result<ScanReport, StateError> {
    rescan(db, root, dirs, entries, &[], opts)
}

/// [`rescan_entries`], and everything below each of `trees` read again: folders their owner
/// itself just moved on disk, their rows with them. What changed below one shortly before
/// its move is told by the watcher under the path it had then, where nothing is any more,
/// and a listing of the folder it is in now doesn't go into it (still the folder on
/// record): so all of it is walked once, one look an entry, nothing read but what changed.
/// In the one identity pass with what the events name, as an item moved out of the tree
/// or into it is told by them. One that isn't at its path any more is left out.
pub fn rescan(
    db: &mut StateDb,
    root: &Path,
    dirs: &[RelPath],
    entries: &[RelPath],
    trees: &[RelPath],
    opts: &ScanOptions,
) -> Result<ScanReport, StateError> {
    let mut dirs: BTreeSet<RelPath> = dirs.iter().cloned().collect();
    // A folder with many entries is listed instead: one bulk listing beats a stat each.
    let mut per_folder: HashMap<RelPath, usize> = HashMap::new();
    for entry in entries {
        *per_folder
            .entry(entry.parent().unwrap_or_default())
            .or_default() += 1;
    }
    dirs.extend(
        per_folder
            .into_iter()
            .filter(|(_, n)| *n > ENTRIES_PER_FOLDER)
            .map(|(folder, _)| folder),
    );
    let entries: BTreeSet<&RelPath> = entries
        .iter()
        .filter(|e| !dirs.contains(&e.parent().unwrap_or_default()))
        .collect();
    // Each entry's row and its folder's file id, if the folder is a known one (else it is
    // rescanned), and for an entry without a row whether another one there has a name of the
    // same sibling hash (another spelling of it, maybe), in one read.
    let rows = db.read(|s| {
        let mut folders: HashMap<RelPath, Option<Option<FileId>>> = HashMap::new();
        let mut rows = Vec::with_capacity(entries.len());
        for &entry in &entries {
            let parent = entry.parent().unwrap_or_default();
            let folder = match folders.get(&parent) {
                Some(f) => *f,
                None => {
                    let f = known_folder(s, &parent)?;
                    folders.insert(parent.clone(), f);
                    f
                }
            };
            rows.push(match folder {
                Some(id) => {
                    let row = s.get_local(entry)?;
                    let spelled = match (&row, entry.name()) {
                        (None, Some(name)) => {
                            let key = hbsync_namemap::sibling_hash(name);
                            !s.local_named(&parent, key)?.is_empty()
                        }
                        _ => false,
                    };
                    Some((id, row, spelled))
                }
                None => None,
            });
        }
        Ok(rows)
    })?;
    // What the entries looked at alone show. Each folder is looked at once: still the one
    // recorded there (not moved or replaced meanwhile, its contents with it; the root not
    // gone, as with a volume unmounted), a real folder (not a link to elsewhere), and whether
    // its names are byte-exact.
    let mut alone = Diff::default();
    let mut here: HashMap<RelPath, Option<bool>> = HashMap::new();
    for (&entry, row) in entries.iter().zip(rows) {
        let parent = entry.parent().unwrap_or_default();
        let exact = match row {
            Some((folder_id, _, _)) => *here.entry(parent.clone()).or_insert_with(|| {
                let dir = parent.to_native(root);
                match hbsync_platform::meta::stat(&dir) {
                    Ok(m)
                        if m.kind == EntryKind::Dir
                            && folder_id.is_none_or(|id| m.file_id == id) =>
                    {
                        Some(opts.exact_names && !hbsync_platform::fskind::folds_case(&dir))
                    }
                    _ => None,
                }
            }),
            None => None,
        };
        let looked = match (exact, row) {
            (Some(exact), Some((_, row, spelled))) => {
                let names = Names { exact, spelled };
                look_alone(root, entry, row, names, opts, &mut alone)
            }
            _ => false,
        };
        if !looked {
            dirs.insert(entry.parent().unwrap_or_default());
        }
    }
    // A new name whose file id another row holds (one not gone in this batch) was moved or
    // is another spelling of that row: both folders are rescanned together.
    if !alone.added.is_empty() {
        let gone: HashSet<FileId> = alone
            .removed
            .iter()
            .map(|r| r.fingerprint.file_id)
            .collect();
        let held = db.read(|s| {
            let mut held = Vec::new();
            for (path, meta) in &alone.added {
                if gone.contains(&meta.file_id) {
                    continue;
                }
                for row in s.local_by_file_id(&meta.file_id)? {
                    held.push(path.parent().unwrap_or_default());
                    held.push(row.path.parent().unwrap_or_default());
                }
            }
            Ok(held)
        })?;
        dirs.extend(held);
    }
    // What a folder's rescan sees is its own.
    alone.retain(|p| !dirs.contains(&p.parent().unwrap_or_default()));
    let dirs: Vec<RelPath> = dirs.into_iter().collect();
    let mut report = ScanReport::default();
    let mut diff = rescan_diff(db, root, &dirs, trees, opts, &mut report)?;
    if !alone.is_empty() {
        // An entry below a folder the rescan walked in full (or found gone) is its too. So
        // is a new one below a folder whose row the rescan takes away (left out now: the
        // folder of shares with its marker back), which has no row to be in.
        let mine: HashSet<&RelPath> = alone.paths().collect();
        let walked: HashSet<RelPath> = diff.paths().filter(|p| mine.contains(p)).cloned().collect();
        let folders = diff.removed.iter().filter(|r| r.kind == NodeKind::Folder);
        let gone: HashSet<RelPath> = folders.map(|r| r.path.clone()).collect();
        let below_gone = |path: &RelPath| {
            // (Nothing is built to ask where no folder is taken away.)
            if gone.is_empty() {
                return false;
            }
            let mut dir = path.parent();
            while let Some(at) = dir {
                if gone.contains(&at) {
                    return true;
                }
                dir = at.parent();
            }
            false
        };
        alone.retain(|p| !walked.contains(p) && !below_gone(p));
        diff.append(alone);
    }
    let plan = resolve(db, root, diff, opts, &mut report)?;
    apply(db, plan, &mut report)?;
    Ok(report)
}

/// Past this many entries in one folder, [`rescan_entries`] lists the folder.
const ENTRIES_PER_FOLDER: usize = 64;

/// Whether `path` is the root or a folder with a row: `Some` with the folder's file id (`None`
/// for the root), else `None`.
fn known_folder(
    s: &hbsync_state::ReadTx<'_>,
    path: &RelPath,
) -> Result<Option<Option<FileId>>, StateError> {
    if path.is_root() {
        return Ok(Some(None));
    }
    Ok(s.get_local(path)?
        .filter(|r| r.kind == NodeKind::Folder)
        .map(|r| Some(r.fingerprint.file_id)))
}

/// What is known of the names in an entry's folder ([`look_alone`]).
#[derive(Clone, Copy)]
struct Names {
    /// The folder's names are byte-exact.
    exact: bool,
    /// Another row there has a name of the entry's sibling hash.
    spelled: bool,
}

/// Looks at `entry` by itself (`row`: its row, if any), as [`rescan_entries`] says, adding
/// what it finds to `diff`; `false` if its folder must be rescanned instead.
fn look_alone(
    root: &Path,
    entry: &RelPath,
    row: Option<LocalRow>,
    names: Names,
    opts: &ScanOptions,
    diff: &mut Diff,
) -> bool {
    // A file the filter lets through (the walk's verdict); anything else is its folder's to
    // judge, and so is a folder.
    if !opts.filter.path(entry, false).is_sync()
        || row.as_ref().is_some_and(|r| r.kind != NodeKind::File)
    {
        return false;
    }
    let meta = match hbsync_platform::meta::stat(&entry.to_native(root)) {
        Ok(meta) if meta.kind == EntryKind::File => Some(meta),
        Ok(_) => return false,
        Err(e) if hbsync_platform::meta::nothing_there(&e) => None,
        Err(_) => return false,
    };
    // Where names aren't byte-exact, only what no other spelling can be: the same file still
    // at its row's path (a rename to another spelling names that spelling too, which rescans
    // the folder); nothing of any spelling where a row was; nothing, or a new file, where no
    // row has a name of its sibling hash (case and normalization; Windows' short names have
    // another, so there an event under a name without a row rescans the folder). A new file
    // whose id a row holds is looked at with that row's folder (`rescan_entries`).
    let Names { exact, spelled } = names;
    let unspelled = exact || !spelled;
    match (row, meta) {
        (None, None) => return unspelled && (exact || !cfg!(windows)),
        (Some(row), None) => diff.removed.push(row),
        (None, Some(meta)) => {
            if !unspelled || !opts.fs_family.has_stable_file_ids() {
                return false;
            }
            diff.added.push((entry.clone(), meta));
        }
        (Some(row), Some(meta)) => {
            if !exact && row.fingerprint.file_id != meta.file_id {
                return false;
            }
            if differs(&row, &meta, opts) {
                diff.changed.push((row, meta));
            }
        }
    }
    true
}

/// The differences a rescan of `dirs` ([`rescan_dirs`]) finds, and of `trees`, each walked in
/// full ([`rescan`]).
fn rescan_diff(
    db: &mut StateDb,
    root: &Path,
    dirs: &[RelPath],
    trees: &[RelPath],
    opts: &ScanOptions,
    report: &mut ScanReport,
) -> Result<Diff, StateError> {
    // Each folder to look at, and whether all of it is walked.
    let mut targets: BTreeMap<RelPath, bool> = BTreeMap::new();
    let all = dirs.iter().map(|d| (d, false));
    for (dir, whole) in all.chain(trees.iter().map(|t| (t, true))) {
        // Never look inside filtered folders (the client's own state, junk, ignored folders),
        // whoever reported them. Their parent's rescan notices one that just became filtered.
        if !opts.filter.path(dir, true).is_sync() {
            continue;
        }
        // A folder the DB doesn't know yet is new: its parent's rescan finds it and walks it in
        // full (its own creation event may come in a later batch, or never).
        let mut at = real_dir_prefix(root, dir, &opts.filter);
        while db.read(|s| known_folder(s, &at))?.is_none() {
            at = at.parent().unwrap_or_default();
        }
        // One to walk in full that isn't there any more is left to what moved it since: the
        // folder above it isn't read for it.
        if whole && at != *dir {
            continue;
        }
        *targets.entry(at).or_default() |= whole;
    }

    let mut diff = Diff::default();
    // Subtrees already walked in full; targets inside them are covered.
    let mut covered: Vec<RelPath> = Vec::new();
    for (dir, whole) in targets {
        if covered.iter().any(|c| dir.starts_with(c)) {
            continue;
        }
        // Only the direct children are loaded up front; deeper rows only for the folders
        // that are walked in full or gone (a rescan of the root must not read the whole DB).
        let children = db.read(|s| s.local_children(&dir))?;
        let is_child = |p: &RelPath| p.parent().as_ref() == Some(&dir);
        let known_children: HashMap<RelPath, (NodeKind, FileId)> = children
            .iter()
            .map(|r| (r.path.clone(), (r.kind, r.fingerprint.file_id)))
            .collect();

        let mut descended: Vec<RelPath> = Vec::new();
        let mut present: std::collections::HashSet<RelPath> = std::collections::HashSet::new();
        let events: Vec<WalkEvent> = {
            let descend = |path: &RelPath, meta: &LocalMeta| {
                if !is_child(path) {
                    return true; // inside a folder we already decided to walk in full
                }
                let unchanged =
                    !whole && known_children.get(path) == Some(&(NodeKind::Folder, meta.file_id));
                if !unchanged {
                    descended.push(path.clone());
                }
                !unchanged
            };
            let walker = Walker::at(root, dir.clone(), &opts.filter, Some(Box::new(descend)));
            walker
                .inspect(|e| {
                    if let WalkEvent::Entry { path, .. } = e
                        && is_child(path)
                    {
                        present.insert(path.clone());
                    }
                })
                .collect()
        };
        let gone = known_children.keys().filter(|p| !present.contains(*p));
        let mut rows = children;
        for deep in descended.iter().chain(gone) {
            let below = db.read(|s| s.local_subtree(deep))?;
            rows.extend(below.into_iter().filter(|r| r.path != *deep));
        }
        rows.sort_by(|a, b| a.path.cmp(&b.path)); // walk order
        diff.append(merge(
            db,
            events.into_iter(),
            DbRows::fixed(rows),
            opts,
            report,
        )?);
        covered.extend(descended);
    }
    Ok(diff)
}

/// The longest leading part of `dir` that is a real folder: a folder that no longer exists, or
/// that a symlink (or junction) now stands in for, is replaced by its nearest real ancestor.
/// Links are never followed, so a rescan can't reach outside the root through one. Nor does
/// it start in a folder with a file id on record for the folder of shares (moved below the
/// top, which the DB may know from a time it wasn't one) or below it: it starts in the folder
/// that one is in, whose listing leaves it out (the id comes with the look at each folder on
/// the way: nothing more is read but for one that has an id on record).
fn real_dir_prefix(root: &Path, dir: &RelPath, filter: &Filter) -> RelPath {
    let mut real = RelPath::default();
    for name in dir.components() {
        let Ok(next) = real.join(name) else { break };
        let at = next.to_native(root);
        // One look a folder: a link isn't one. Where an id is on record for the folder of
        // shares the look gives the folder's id too (on Windows that look costs more: not
        // made where none is on record).
        let id = match filter.knows_shares_by_id() {
            true => match hbsync_platform::meta::stat(&at) {
                Ok(m) if m.kind == EntryKind::Dir => Some(m.file_id),
                _ => break,
            },
            false => match std::fs::symlink_metadata(&at) {
                Ok(m) if m.is_dir() => None,
                _ => break,
            },
        };
        // (One with such an id that holds no marker is a folder of the user's own: gone
        // through. Where that can't be told, the walk of the folder it is in says so.)
        let shares = id.is_some_and(|id| {
            filter.is_shares_id(id.file)
                && filter
                    .shares_record(root)
                    .and_then(|record| record.holds(id, &at))
                    .unwrap_or(true)
        });
        if shares {
            break;
        }
        real = next;
    }
    real
}

/// The differences between the walk and the DB.
#[derive(Debug, Default)]
struct Diff {
    added: Vec<(RelPath, LocalMeta)>,
    removed: Vec<LocalRow>,
    changed: Vec<(LocalRow, LocalMeta)>,
    /// Folders whose contents couldn't be read this time.
    unknown: Vec<RelPath>,
}

impl Diff {
    fn is_empty(&self) -> bool {
        self.added.is_empty() && self.removed.is_empty() && self.changed.is_empty()
    }

    /// The paths of the entries it holds.
    fn paths(&self) -> impl Iterator<Item = &RelPath> {
        let added = self.added.iter().map(|(p, _)| p);
        let removed = self.removed.iter().map(|r| &r.path);
        added
            .chain(removed)
            .chain(self.changed.iter().map(|(r, _)| &r.path))
    }

    /// Keeps the entries whose paths `keep` says.
    fn retain(&mut self, mut keep: impl FnMut(&RelPath) -> bool) {
        self.added.retain(|(p, _)| keep(p));
        self.removed.retain(|r| keep(&r.path));
        self.changed.retain(|(r, _)| keep(&r.path));
    }

    fn append(&mut self, other: Diff) {
        self.added.extend(other.added);
        self.removed.extend(other.removed);
        self.changed.extend(other.changed);
        self.unknown.extend(other.unknown);
    }
}

fn merge(
    db: &mut StateDb,
    events: impl Iterator<Item = WalkEvent>,
    mut rows: DbRows,
    opts: &ScanOptions,
    report: &mut ScanReport,
) -> Result<Diff, StateError> {
    let mut diff = Diff::default();
    let mut unknown: Vec<RelPath> = Vec::new();
    // (The folder's own row too: one the walk couldn't tell anything of comes without an
    // entry, and its row stays as it is; one that came with its entry has had its row taken.)
    let under_unknown = |unknown: &[RelPath], p: &RelPath| unknown.iter().any(|u| p.starts_with(u));

    for event in events {
        let (path, meta) = match event {
            WalkEvent::Entry { path, meta } => (path, meta),
            WalkEvent::Unreadable { path, .. } => {
                report.unreadable.push(path.clone());
                unknown.push(path);
                continue;
            }
            WalkEvent::Skipped { path, reason } => {
                report.skipped.push((path, reason));
                continue;
            }
        };
        // DB rows before this path are gone from disk (unless their subtree was unreadable).
        while let Some(row) = rows.peek(db)? {
            if row.path >= path {
                break;
            }
            let row = rows.take(db)?;
            if !under_unknown(&unknown, &row.path) {
                diff.removed.push(row);
            }
        }
        match rows.peek(db)? {
            Some(row) if row.path == path => {
                let row = rows.take(db)?;
                if differs(&row, &meta, opts) {
                    diff.changed.push((row, meta));
                }
            }
            _ => diff.added.push((path, meta)),
        }
    }
    while let Some(row) = rows.next(db)? {
        if !under_unknown(&unknown, &row.path) {
            diff.removed.push(row);
        }
    }
    diff.unknown = unknown;
    Ok(diff)
}

/// The known paths another synced file now stands at (§3 rule 1): a file at a known path
/// whose new file id is that of a synced file which left its own path (gone from it, a folder
/// there now, moved onto yet another name, or swapped with this one) was moved onto this
/// name. Where file ids are recycled, only with the bytes it had. Anything else at the same
/// path is the node that was there: an editor's save through a temp file brings a new id (and
/// the temp file, if a scan saw it, was never synced), one keeping a backup by renaming leaves
/// the path. `hash` hashes what is at a path now; `changed` are the rows changed in place that
/// kept their kind (`removed` holds the others).
fn moved_onto(
    db: &mut StateDb,
    removed: &[LocalRow],
    changed: &[(LocalRow, LocalMeta)],
    opts: &ScanOptions,
    hash: &mut dyn FnMut(&RelPath, &LocalMeta) -> Option<ContentHash>,
) -> Result<HashSet<RelPath>, StateError> {
    debug_assert!(changed.iter().all(|(r, m)| kind_of(m) == r.kind));
    let mut onto = HashSet::new();
    let switched: Vec<&(LocalRow, LocalMeta)> = changed
        .iter()
        .filter(|(r, m)| r.kind == NodeKind::File && m.file_id != r.fingerprint.file_id)
        .collect();
    if switched.is_empty() || !opts.fs_family.has_stable_file_ids() {
        return Ok(onto);
    }
    // Files that left their path, by the id they had there.
    let mut left: HashMap<FileId, &LocalRow> = removed
        .iter()
        .filter(|r| r.kind == NodeKind::File)
        .map(|r| (r.fingerprint.file_id, r))
        .collect();
    // Known paths that hold another file now, by the id they had: two holding each other's
    // file swapped.
    let held: HashMap<FileId, &(LocalRow, LocalMeta)> = switched
        .iter()
        .map(|&pair| (pair.0.fingerprint.file_id, pair))
        .collect();
    loop {
        let mut more = false;
        for &(row, meta) in &switched {
            if onto.contains(&row.path) {
                continue;
            }
            let from = left.get(&meta.file_id).copied().or_else(|| {
                held.get(&meta.file_id)
                    .filter(|(_, m)| m.file_id == row.fingerprint.file_id)
                    .map(|(r, _)| r)
            });
            let Some(from) = from else {
                continue;
            };
            let synced = db.read(|s| s.get_base(from.node))?.is_some();
            let same = !opts.fs_family.reuses_file_ids() || {
                let h = hash(&row.path, meta);
                h.is_some() && h == from.hash
            };
            if synced && same {
                onto.insert(row.path.clone());
                left.insert(row.fingerprint.file_id, row);
                more = true;
            }
        }
        if !more {
            return Ok(onto);
        }
    }
}

fn differs(row: &LocalRow, meta: &LocalMeta, opts: &ScanOptions) -> bool {
    kind_of(meta) != row.kind
        || row.fingerprint != meta.fingerprint()
        || x_changed(row, meta)
        // A file that couldn't be hashed last time gets another try (not one to be hashed on
        // send), and so do tags.
        || (row.kind == NodeKind::File && row.hash.is_none() && !sends_hash(row, opts))
        || (tags::CAN_TAG && row.tags.is_none())
}

/// Whether a new file of `size` bytes is large enough to be hashed on send.
#[allow(clippy::absurd_extreme_comparisons)] // Every size today: the floor is 0.
fn large_enough_to_send_unread(size: u64) -> bool {
    size >= SEND_HASH_FROM
}

/// Whether `row` stays a file hashed on send (not hashed by this scan, unless something tells
/// by its hash). The store keeps the mark on files not hashed yet alone.
fn sends_hash(row: &LocalRow, opts: &ScanOptions) -> bool {
    row.send_hash && opts.hash_on_send
}

/// Whether the file `meta` is being written ([`Settle`]), as of `now_ns`.
fn being_written(opts: &ScanOptions, meta: &LocalMeta, now_ns: i64) -> bool {
    opts.settle.and_then(|s| s.wait(meta, now_ns)).is_some()
}

/// The node kind of an entry the scan keeps (a folder, else a file).
pub fn kind_of(meta: &LocalMeta) -> NodeKind {
    if meta.kind == EntryKind::Dir {
        NodeKind::Folder
    } else {
        NodeKind::File
    }
}

/// The DB's rows in walk order: the whole tree depth first, a folder's children loaded when
/// the folder is reached (memory grows with depth times width, not with the tree), or a fixed,
/// already sorted set of rows.
///
/// Depth first with children sorted by name is walk order: `/` sorts below every other byte,
/// so everything under `a` comes before a sibling such as `a-b`.
struct DbRows {
    /// One level per open folder; the front of the last level is next.
    levels: Vec<std::collections::VecDeque<LocalRow>>,
    /// Load each folder's children when it is taken (the full walk); off for fixed rows.
    descend: bool,
    started: bool,
}

impl DbRows {
    fn tree() -> Self {
        DbRows {
            levels: Vec::new(),
            descend: true,
            started: false,
        }
    }

    fn fixed(rows: Vec<LocalRow>) -> Self {
        DbRows {
            levels: vec![rows.into()],
            descend: false,
            started: true,
        }
    }

    fn fill(&mut self, db: &mut StateDb) -> Result<(), StateError> {
        if !self.started {
            self.started = true;
            let top = db.read(|s| s.local_children(&RelPath::root()))?;
            self.levels.push(top.into());
        }
        while self.levels.last().is_some_and(|l| l.is_empty()) {
            self.levels.pop();
        }
        Ok(())
    }

    fn peek(&mut self, db: &mut StateDb) -> Result<Option<&LocalRow>, StateError> {
        self.fill(db)?;
        Ok(self.levels.last().and_then(|l| l.front()))
    }

    fn next(&mut self, db: &mut StateDb) -> Result<Option<LocalRow>, StateError> {
        if self.peek(db)?.is_none() {
            return Ok(None);
        }
        Ok(Some(self.take(db)?))
    }

    /// Takes the next row (after a successful peek); a folder's children come next.
    fn take(&mut self, db: &mut StateDb) -> Result<LocalRow, StateError> {
        let row = self
            .levels
            .last_mut()
            .and_then(|l| l.pop_front())
            .unwrap_or_else(|| unreachable!("take after a successful peek"));
        if self.descend && row.kind == NodeKind::Folder {
            let children = db.read(|s| s.local_children_of(&row))?;
            if !children.is_empty() {
                self.levels.push(children.into());
            }
        }
        Ok(row)
    }
}

/// The writes a scan will make.
#[derive(Debug, Default)]
struct Plan {
    /// Rows to delete, by their old path (moved nodes get theirs back in `put_rows`).
    delete: Vec<(RelPath, NodeId)>,
    put_rows: Vec<LocalRow>,
    dirty: Vec<NodeId>,
}

fn resolve(
    db: &mut StateDb,
    root: &Path,
    diff: Diff,
    opts: &ScanOptions,
    report: &mut ScanReport,
) -> Result<Plan, StateError> {
    let mut plan = Plan::default();
    let now_ns = system_time_ns(SystemTime::now());
    // The hash of what is at `path` now. A large file being written ([`Settle`]) is left
    // unhashed and said so, for a later look, if it `may_wait`: where nothing in this scan
    // depends on its hash (not a hash that tells a move, nor a moved file's bytes).
    let hash_now = |path: &RelPath,
                    meta: &LocalMeta,
                    may_wait: bool,
                    report: &mut ScanReport|
     -> Option<ContentHash> {
        let young = |left| Young {
            path: path.clone(),
            mtime_ns: meta.mtime_ns,
            left,
        };
        if let Some(left) = opts
            .settle
            .filter(|_| may_wait)
            .and_then(|s| s.wait(meta, now_ns))
        {
            report.young.push(young(left));
            return None;
        }
        let changed = match hash_file(&path.to_native(root), opts.algorithm) {
            Ok(h) if h.meta.fingerprint() == meta.fingerprint() => {
                report.hashed += 1;
                return Some(h.hash);
            }
            Ok(_) | Err(FileIoError::ChangedWhileReading) => FileIoError::ChangedWhileReading,
            Err(e) => e,
        };
        if let (FileIoError::ChangedWhileReading, Some(settle)) = (&changed, opts.settle)
            && meta.size >= settle.from_size
        {
            report.young.push(young(settle.quiet));
        }
        report.unhashed.push((path.clone(), changed.to_string()));
        None
    };

    // A row for what the walk found at `path`, with its tags (carried over from `old` when
    // they can't have changed or can't be read now), and whether its tags or its executable
    // bit changed: what a row's item may have changed besides its bytes, wherever it is found
    // (in place, or moved: a file that moved with its folder is no change of its own, and its
    // row's new change time hides the bit from every later scan, #529).
    let row_from = |path: &RelPath,
                    meta: &LocalMeta,
                    hash: Option<ContentHash>,
                    node: NodeId,
                    old: Option<&LocalRow>| {
        let tags = match old {
            // A tag write moves the change time; inside a moved folder, nothing does.
            Some(o) if o.tags.is_some() && o.fingerprint.ctime_ns == meta.ctime_ns => {
                o.tags.clone()
            }
            _ => tags::read(&path.to_native(root)).or_else(|| old.and_then(|o| o.tags.clone())),
        };
        let changed = old.is_some_and(|o| tags_changed(&o.tags, &tags) || x_changed(o, meta));
        (row_from(path, node, meta, hash, tags), changed)
    };

    // Changed in place. A kind change (file ↔ folder) is a delete plus a create, and so is a
    // known path another synced file was moved onto (§3 rule 1, see `moved_onto`).
    let mut removed = diff.removed;
    // What a delete moved aside (sync semantics §7) isn't gone yet: the check after the move,
    // or the next sync's recovery after a crash, may put it back where it was. Its rows stay as
    // they are, for it to come back to, till the delete's commit takes them.
    let aside = match removed.is_empty() {
        true => HashSet::new(),
        false => aside_nodes(root),
    };
    if !aside.is_empty() {
        // Where the DB has them (a rescan below one sees only what is below).
        let mut tops = Vec::new();
        for node in aside {
            if let Some(row) = db.read(|s| s.local_by_node(node))? {
                tops.push(row.path);
            }
        }
        // With what is below, and the folders it is in (gone too, say): a row isn't let go above
        // one kept.
        removed.retain(|r| {
            !tops
                .iter()
                .any(|t| r.path.starts_with(t) || t.starts_with(&r.path))
        });
    }
    let mut added = diff.added;
    let mut changed = diff.changed;
    for (row, meta) in changed.extract_if(.., |(row, meta)| kind_of(meta) != row.kind) {
        added.push((row.path.clone(), meta));
        removed.push(row);
    }
    // Hashes taken to tell, used again below.
    let mut hashed = HashMap::new();
    let onto = moved_onto(db, &removed, &changed, opts, &mut |p, m| {
        *hashed
            .entry(p.clone())
            .or_insert_with(|| hash_now(p, m, false, report))
    })?;
    for (row, meta) in changed {
        if onto.contains(&row.path) {
            added.push((row.path.clone(), meta));
            removed.push(row);
            continue;
        }
        let (mut new, meta_changed) = row_from(&row.path, &meta, row.hash, row.node, Some(&row));
        let mut content_changed = false;
        // Still new: still sent as it is then (changed, it is sent again), unless it is being
        // written (then it waits, as a file not hashed yet).
        let edited = row.fingerprint != meta.fingerprint();
        if sends_hash(&row, opts)
            && !hashed.contains_key(&row.path)
            && !(edited && being_written(opts, &meta, now_ns))
        {
            new.send_hash = true;
            content_changed = edited;
        } else if row.kind == NodeKind::File
            && (row.fingerprint != meta.fingerprint() || row.hash.is_none())
        {
            // Changed in place: its identity is settled, only its bytes are asked.
            new.hash = match hashed.remove(&row.path) {
                Some(hash) => hash,
                None => hash_now(&row.path, &meta, true, report),
            };
            content_changed = new.hash.is_none() || new.hash != row.hash;
        }
        if content_changed || meta_changed {
            report.modified += 1;
            plan.dirty.push(row.node);
        }
        // Tags that still can't be read leave the row as it was.
        if new != row {
            plan.put_rows.push(new);
        }
    }

    let mut hash_of = |p: &RelPath, m: &LocalMeta, report: &mut ScanReport| {
        hashed
            .remove(p)
            .unwrap_or_else(|| hash_now(p, m, false, report))
    };

    // Moves by file id.
    let mut removed_by_id: HashMap<FileId, usize> = HashMap::new();
    if opts.fs_family.has_stable_file_ids() {
        for (i, row) in removed.iter().enumerate() {
            removed_by_id.insert(row.fingerprint.file_id, i);
        }
    }
    let mut matched = vec![false; removed.len()];
    // New entries without an identity yet, with their hash if one was already computed.
    let mut fresh: Vec<(RelPath, LocalMeta, Option<Option<ContentHash>>)> = Vec::new();
    // (old row, new path) for every node matched by file id, to decide which moves are real.
    let mut moved: Vec<(LocalRow, RelPath)> = Vec::new();
    // Folders matched by id, old path → new path. Walk order puts a folder before its contents.
    let mut moved_folders: HashMap<RelPath, RelPath> = HashMap::new();
    for (path, meta) in added {
        let hit = removed_by_id
            .get(&meta.file_id)
            .copied()
            .filter(|&i| !matched[i] && removed[i].kind == kind_of(&meta));
        let Some(i) = hit else {
            fresh.push((path, meta, None));
            continue;
        };
        let old = &removed[i];
        let (mut new, meta_changed) = row_from(&path, &meta, old.hash, old.node, Some(old));
        if old.kind == NodeKind::File {
            let same = old.fingerprint.same_after_rename(&meta);
            // Where inode numbers get recycled, a matching id plus size and mtime is still not
            // proof (an extracted or rsynced file can match all three). It is when the file
            // moved together with its folder: same name inside a folder that moved as well.
            let moved_with_parent = old.path.name() == path.name()
                && old.path.parent().and_then(|p| moved_folders.get(&p)) == path.parent().as_ref();
            let trusted = same && (!opts.fs_family.reuses_file_ids() || moved_with_parent);
            if trusted && sends_hash(old, opts) {
                // Moved before it was sent: still new.
                new.send_hash = true;
            } else if !(trusted && old.hash.is_some()) {
                new.hash = hash_of(&path, &meta, report);
                let content_changed = new.hash.is_none() || new.hash != old.hash;
                if content_changed && opts.fs_family.reuses_file_ids() {
                    // Probably a recycled inode, not the same file: no identity from the id.
                    fresh.push((path, meta, Some(new.hash)));
                    continue;
                }
                if content_changed {
                    report.modified += 1;
                    plan.dirty.push(old.node);
                }
            }
        }
        // The row's item it is: what changed of its tags or its bit is its own.
        matched[i] = true;
        if meta_changed {
            plan.dirty.push(old.node);
        }
        if old.kind == NodeKind::Folder {
            moved_folders.insert(old.path.clone(), path.clone());
        }
        moved.push((old.clone(), path));
        plan.put_rows.push(new);
    }

    // A folder that moved to where it can't be read now took its contents along: they aren't
    // gone, they follow it unchanged (the next readable scan checks them).
    let unreadable = |p: &RelPath| diff.unknown.iter().any(|u| p.starts_with(u));
    for (i, row) in removed.iter().enumerate() {
        if matched[i] {
            continue;
        }
        let Some((old_dir, new_dir)) = moved_folders
            .iter()
            .filter(|(old, new)| row.path.starts_with(old) && row.path != **old && unreadable(new))
            .max_by_key(|(old, _)| old.as_str().len())
        else {
            continue;
        };
        let rest = &row.path.as_str()[old_dir.as_str().len() + 1..];
        let Ok(new_path) = RelPath::new(&format!("{new_dir}/{rest}")) else {
            continue;
        };
        matched[i] = true;
        moved.push((row.clone(), new_path.clone()));
        plan.put_rows.push(LocalRow {
            path: new_path,
            ..row.clone()
        });
    }

    // Moves by content hash (rule 3): a new file whose hash matches exactly one vanished file.
    let mut by_hash: HashMap<ContentHash, Vec<usize>> = HashMap::new();
    for (i, row) in removed.iter().enumerate() {
        if let (false, NodeKind::File, Some(h)) = (matched[i], row.kind, row.hash) {
            by_hash.entry(h).or_default().push(i);
        }
    }
    // The sizes of the vanished files a new one may be (some may be matched meanwhile: those
    // only cost a hash).
    let sizes: HashSet<u64> = by_hash
        .values()
        .flatten()
        .map(|&i| removed[i].fingerprint.size)
        .collect();
    // Where a download was put in place without its commit (a crash): what is there is read,
    // for recovery to tell whether it is that node. Hardly ever any.
    let placed: HashSet<RelPath> = match opts.hash_on_send && !fresh.is_empty() {
        true => db.read(|s| Ok(s.all_placing()?.into_iter().map(|p| p.target).collect()))?,
        false => HashSet::new(),
    };
    let mut new_nodes = Vec::new();
    for (path, meta, known_hash) in fresh {
        let kind = kind_of(&meta);
        // Hashed as it is sent where nothing it may be (a vanished file moved, a placement).
        let mut send_hash = false;
        let hash = match known_hash {
            Some(h) => h,
            // Nothing it may be, and not being written (then it waits, below).
            None if kind == NodeKind::File
                && opts.hash_on_send
                && large_enough_to_send_unread(meta.size)
                && !sizes.contains(&meta.size)
                && !placed.contains(&path)
                && !being_written(opts, &meta, now_ns) =>
            {
                send_hash = true;
                None
            }
            // One that may be a vanished one moved is hashed even while it is written: its
            // hash tells.
            None if kind == NodeKind::File => {
                hash_now(&path, &meta, !sizes.contains(&meta.size), report)
            }
            None => None,
        };
        let candidate = hash
            .and_then(|h| by_hash.get(&h))
            .filter(|c| c.len() == 1)
            .map(|c| c[0])
            .filter(|&i| !matched[i] && removed[i].fingerprint.size == meta.size);
        if let Some(i) = candidate {
            matched[i] = true;
            let old = &removed[i];
            moved.push((old.clone(), path.clone()));
            let (new, meta_changed) = row_from(&path, &meta, hash, old.node, Some(old));
            if meta_changed {
                plan.dirty.push(old.node);
            }
            plan.put_rows.push(new);
            continue;
        }
        let node = NodeId::new();
        report.added += 1;
        if kind_of(&meta) == NodeKind::Folder {
            report.new_folders.push(path.clone());
        }
        plan.dirty.push(node);
        new_nodes.push((path.clone(), node));
        let (mut row, _) = row_from(&path, &meta, hash, node, None);
        row.send_hash = send_hash;
        plan.put_rows.push(row);
    }

    // Unmatched vanished rows are local deletes.
    for (i, row) in removed.iter().enumerate() {
        plan.delete.push((row.path.clone(), row.node));
        if !matched[i] {
            report.removed += 1;
            plan.dirty.push(row.node);
        }
    }

    // A move is only a change for the node if its parent node or its name changed. Children of
    // a moved folder keep both, so they aren't dirtied one by one.
    let mut new_path_node: HashMap<RelPath, NodeId> = moved
        .iter()
        .map(|(old, new)| (new.clone(), old.node))
        .collect();
    new_path_node.extend(new_nodes);
    let old_path_node: HashMap<RelPath, NodeId> =
        removed.iter().map(|r| (r.path.clone(), r.node)).collect();
    for (old, new_path) in &moved {
        let old_parent = parent_node(db, &old.path, &old_path_node)?;
        let new_parent = parent_node(db, new_path, &new_path_node)?;
        if old.path.name() != new_path.name() || old_parent != new_parent {
            report.moved += 1;
            plan.dirty.push(old.node);
        }
    }
    Ok(plan)
}

/// The nodes whose items a delete has aside in the folder at `root` ([`layout::aside_dir`]).
fn aside_nodes(root: &Path) -> HashSet<NodeId> {
    layout::aside_entries(root)
        .filter_map(|(_, e)| Some(e?.node()))
        .collect()
}

/// The node of `path`'s parent folder, preferring this scan's view over the DB's.
fn parent_node(
    db: &mut StateDb,
    path: &RelPath,
    overrides: &HashMap<RelPath, NodeId>,
) -> Result<Option<NodeId>, StateError> {
    let Some(parent) = path.parent() else {
        return Ok(None);
    };
    if let Some(node) = overrides.get(&parent) {
        return Ok(Some(*node));
    }
    db.read(|s| s.local_node_at(&parent))
}

/// Whether the file of `row` has another executable bit on disk (`meta`) than its row: a
/// change to sync, at its place or moved (where the OS has such a bit).
fn x_changed(row: &LocalRow, meta: &LocalMeta) -> bool {
    row.kind == NodeKind::File && meta.executable.is_some() && meta.executable != row.executable
}

/// Whether tags read as `new` differ from `old`. No tags where none were known (no tags on this
/// system, or the read failed) aren't a change. Tags that can't be read now are the ones known
/// before, so that removing every tag later is still seen.
fn tags_changed(old: &Option<Tags>, new: &Option<Tags>) -> bool {
    match (old, new) {
        (None, new) => new.as_ref().is_some_and(|t| !t.is_empty()),
        (Some(old), new) => new.as_ref() != Some(old),
    }
}

/// The row of the item at `path` the scan keeps, as `node`, with what was read of it.
pub fn row_from(
    path: &RelPath,
    node: NodeId,
    meta: &LocalMeta,
    hash: Option<ContentHash>,
    tags: Option<Tags>,
) -> LocalRow {
    let kind = kind_of(meta);
    LocalRow {
        path: path.clone(),
        node,
        kind,
        fingerprint: meta.fingerprint(),
        // The x bit is synced for files only; a folder's search bit means nothing remotely.
        executable: if kind == NodeKind::File {
            meta.executable
        } else {
            None
        },
        hash: if kind == NodeKind::File { hash } else { None },
        tags,
        send_hash: false,
    }
}

fn apply(db: &mut StateDb, mut plan: Plan, report: &mut ScanReport) -> Result<(), StateError> {
    let mut dirty = plan.dirty;
    dirty.sort();
    dirty.dedup();
    report.dirty = dirty.len();
    // Nothing to write (a sync's own writes, looked at again): no transaction.
    if plan.delete.is_empty() && plan.put_rows.is_empty() && dirty.is_empty() {
        return Ok(());
    }
    // Deletes first, so a node that moved can take its new place, and contents before their
    // folder; then new rows parents first (walk order).
    plan.delete.sort_by(|a, b| b.0.cmp(&a.0));
    plan.put_rows.sort_by(|a, b| a.path.cmp(&b.path));
    db.write(|s| {
        for (_, node) in &plan.delete {
            s.folder().delete_local(*node)?;
        }
        for row in &plan.put_rows {
            s.folder().put_local(row)?;
        }
        for node in &dirty {
            s.folder().mark_dirty(*node)?;
        }
        Ok(())
    })
}
