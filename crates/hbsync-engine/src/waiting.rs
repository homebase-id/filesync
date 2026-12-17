//! The files here not hashed yet (sync semantics §6.3, [`crate::Plan::unhashed`]), as one
//! folder's engine reads them again and tells them.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use hbsync_fileio::FileIoError;
use hbsync_local::{ENTRIES_PER_FOLDER, ScanOptions, Settle, rescan_entries};
use hbsync_platform::RelPath;
use hbsync_state::{LocalRow, ReadTx, StateDb, StateError};
use hbsync_types::NodeId;

use crate::view;

/// A file here that a sync tried to read and couldn't, unchanged since the scan that couldn't
/// either (locked, unreadable): it isn't synced till it can be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    pub node: NodeId,
    /// The path the user knows it by.
    pub path: String,
    pub why: String,
    /// Something else waits for it, and is told with it ([`crate::SyncReport::waiting`]).
    pub waited_for: bool,
}

/// What one sync pass read of the files not hashed yet, and what it tells.
#[derive(Debug, Default)]
pub(crate) struct Waited {
    /// The files not hashed yet that this sync pass looked at already, each once a pass; of
    /// one it tried to read in vain, the path the user knows it by and why it couldn't.
    read_once: HashMap<NodeId, Option<(String, String)>>,
    /// The files the current sweep found something waiting for, that couldn't be read
    /// ([`crate::SyncReport::waiting`]).
    waiting: Vec<(String, String)>,
    /// The files read in vain that the current sweep's plans left as they were
    /// ([`crate::SyncReport::unread`]), and whether something else waits for each.
    unread: HashMap<NodeId, bool>,
}

impl Waited {
    /// A new sync pass: each file not hashed yet is read once more.
    pub(crate) fn new_pass(&mut self) {
        self.waiting.clear();
        self.unread.clear();
        self.read_once.clear();
    }

    /// What is told of the current sweep so far, taken: what something waits for, and what
    /// was read in vain (by path).
    pub(crate) fn take_told(&mut self) -> (Vec<(String, String)>, Vec<Unread>) {
        let mut unread: Vec<Unread> = std::mem::take(&mut self.unread)
            .into_iter()
            .filter_map(|(node, waited_for)| {
                let (path, why) = self.read_once.get(&node)?.clone()?;
                Some(Unread {
                    node,
                    path,
                    why,
                    waited_for,
                })
            })
            .collect();
        unread.sort_by(|a, b| a.path.cmp(&b.path));
        (std::mem::take(&mut self.waiting), unread)
    }

    /// A plan leaves the files here not hashed yet `unhashed` as they are (sync semantics
    /// §6.3): those unchanged since the scan that couldn't read them (locked, unreadable: one
    /// still changing is read by the scan its change brings) are read now, each once a sync
    /// pass. Of those nothing asks for (`asked`: what something waits for, or is compared),
    /// not a large one written a moment ago: the observer's look reads it once quiet
    /// ([`Settle`]), as it would have had it been left at a batch. True when that hashed one
    /// or found another change: the plan is to be made again. Costs nothing where no file is
    /// left so; then a row and a stat a file, an open (or a read) and a small write of each
    /// unchanged one, and, if that hashed or found a change, one more plan.
    pub(crate) fn read(
        &mut self,
        db: &mut StateDb,
        root: &Path,
        scan_opts: &ScanOptions,
        asked: &[NodeId],
        unhashed: &[NodeId],
    ) -> Result<bool, StateError> {
        let fresh: Vec<NodeId> = (asked.iter().chain(unhashed).copied())
            .filter(|n| !self.read_once.contains_key(n))
            .collect();
        if fresh.is_empty() {
            return Ok(false);
        }
        let rows = db.read(|s| rows_of(s, &fresh))?;
        let mut unchanged: HashMap<RelPath, (NodeId, RelPath)> = rows
            .into_iter()
            .filter(|(row, _)| {
                // Its bytes as the scan saw them: size and mtime (a lock, or a mode change,
                // moves ctime at most).
                hbsync_platform::meta::stat(&row.path.to_native(root))
                    .is_ok_and(|m| row.fingerprint.same_after_rename(&m))
            })
            .map(|(row, shown)| (row.path, (row.node, shown)))
            .collect();
        for node in fresh {
            self.read_once.insert(node, None);
        }
        let asked: HashSet<NodeId> = asked.iter().copied().collect();
        let (mut as_asked, mut alone) = (Vec::new(), Vec::new());
        for (path, (node, _)) in &unchanged {
            match asked.contains(node) {
                true => as_asked.push(path.clone()),
                false => alone.push(path.clone()),
            }
        }
        let settling = ScanOptions {
            settle: scan_opts.settle.or(Some(Settle::default())),
            ..scan_opts.clone()
        };
        // One that changed as it was read is being written: its change's scan reads it.
        let changing = FileIoError::ChangedWhileReading.to_string();
        let mut again = false;
        for (paths, opts) in [(as_asked, scan_opts), (alone, &settling)] {
            // A few at a time: more of one folder would have the scan list all of it, and read
            // every file there that is still to be hashed as it is sent.
            for paths in paths.chunks(ENTRIES_PER_FOLDER) {
                let scan = rescan_entries(db, root, &[], paths, opts)?;
                // A read that failed again marks its node dirty again and records nothing
                // new: planned again only for a hash or another change found.
                again |= scan.hashed > 0 || scan.dirty > scan.unhashed.len();
                for (path, why) in scan.unhashed {
                    if let Some((node, shown)) = unchanged.remove(&path)
                        && why != changing
                    {
                        self.read_once.insert(node, Some((shown.to_string(), why)));
                    }
                }
            }
        }
        Ok(again)
    }

    /// Tells what a plan leaves waiting (after [`Waited::read`]), by name: of its files not
    /// hashed yet (`unhashed`), those this pass read in vain; and of those something else
    /// waits for (`waited`, among them), each, with why it couldn't be read (one being
    /// written that nothing waits for is read once it is quiet, and says nothing meanwhile).
    pub(crate) fn tell(
        &mut self,
        db: &mut StateDb,
        waited: &[NodeId],
        unhashed: &[NodeId],
    ) -> Result<(), StateError> {
        for node in unhashed {
            if let Some(Some(_)) = self.read_once.get(node) {
                self.unread.entry(*node).or_insert(false);
            }
        }
        if waited.is_empty() {
            return Ok(());
        }
        let rows = db.read(|s| rows_of(s, waited))?;
        for (row, shown) in rows {
            let why = match self.read_once.get(&row.node) {
                Some(Some((_, why))) => {
                    self.unread.insert(row.node, true);
                    why.clone()
                }
                _ => "being written".into(),
            };
            let told = (shown.to_string(), why);
            if !self.waiting.contains(&told) {
                self.waiting.push(told);
            }
        }
        Ok(())
    }
}

/// The rows of `nodes` here, each with the path the user knows it by (a parked item's
/// original one).
fn rows_of(s: &ReadTx<'_>, nodes: &[NodeId]) -> Result<Vec<(LocalRow, RelPath)>, StateError> {
    let mut rows = Vec::new();
    for &node in nodes {
        if let Some(row) = s.local_by_node(node)? {
            let shown = view::place(s, &row)?;
            rows.push((row, shown));
        }
    }
    Ok(rows)
}
