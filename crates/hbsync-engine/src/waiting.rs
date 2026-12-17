//! The files here not hashed yet (sync semantics §6.3): those something waits for
//! ([`crate::Plan::waiting`]) and those only their own sync waits for, as one folder's engine
//! reads them again and tells them.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use hbsync_local::{ScanOptions, rescan_entries};
use hbsync_platform::RelPath;
use hbsync_state::{LocalRow, ReadTx, StateDb, StateError};
use hbsync_types::NodeId;

use crate::view;

/// A file here that a sync tried to read and couldn't, unchanged since the scan that couldn't
/// either (locked, unreadable), which nothing else waits for: it isn't synced till it can be.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Unread {
    pub node: NodeId,
    /// The path the user knows it by.
    pub path: String,
    pub why: String,
}

/// What one sync pass read of the files not hashed yet, and what it tells.
#[derive(Debug, Default)]
pub(crate) struct Waited {
    /// The files not hashed yet that this sync pass read already, and why those it couldn't
    /// read couldn't: each read once a pass.
    read_once: HashMap<NodeId, Option<String>>,
    /// The files the current sweep found something waiting for, that couldn't be read
    /// ([`crate::SyncReport::waiting`]).
    waiting: Vec<(String, String)>,
    /// The files the current sweep tried to read in vain that nothing else waits for
    /// ([`crate::SyncReport::unread`]).
    unread: Vec<Unread>,
}

impl Waited {
    /// A new sync pass: each file waited for is read once more.
    pub(crate) fn new_pass(&mut self) {
        self.waiting.clear();
        self.unread.clear();
        self.read_once.clear();
    }

    /// What is told of the current sweep so far, taken: what something waits for, and what
    /// only its own sync does.
    pub(crate) fn take_told(&mut self) -> (Vec<(String, String)>, Vec<Unread>) {
        (
            std::mem::take(&mut self.waiting),
            std::mem::take(&mut self.unread),
        )
    }

    /// Whether this sync pass tried to read a file and couldn't: work left, tried again (no
    /// event tells of a file let go unchanged, or of one that can be read again).
    pub(crate) fn in_vain(&self) -> bool {
        self.read_once.values().any(Option::is_some)
    }

    /// A plan leaves the files here not hashed yet `waited` as they are (sync semantics §6.3;
    /// something waits for them, or only their own sync does): those unchanged since the scan
    /// that couldn't read them (locked, unreadable: one still changing is read by the scan its
    /// change brings) are read now, each once a sync pass. True when that hashed one or found
    /// another change: the plan is to be made again. Costs nothing where no file is left so;
    /// then a row and a stat a file, an open (or a read) and a small write of each unchanged
    /// one, and, if that hashed or found a change, one more plan.
    pub(crate) fn read(
        &mut self,
        db: &mut StateDb,
        root: &Path,
        scan_opts: &ScanOptions,
        waited: &[NodeId],
    ) -> Result<bool, StateError> {
        if waited.is_empty() {
            return Ok(false);
        }
        let fresh: Vec<NodeId> = waited
            .iter()
            .copied()
            .filter(|n| !self.read_once.contains_key(n))
            .collect();
        if fresh.is_empty() {
            return Ok(false);
        }
        let rows = db.read(|s| rows_of(s, &fresh))?;
        let unchanged: Vec<(NodeId, RelPath)> = rows
            .into_iter()
            .filter(|(row, _)| {
                // Its bytes as the scan saw them: size and mtime (a lock, or a mode change,
                // moves ctime at most).
                hbsync_platform::meta::stat(&row.path.to_native(root))
                    .is_ok_and(|m| row.fingerprint.same_after_rename(&m))
            })
            .map(|(row, _)| (row.node, row.path))
            .collect();
        for node in fresh {
            self.read_once.insert(node, None);
        }
        if unchanged.is_empty() {
            return Ok(false);
        }
        let paths: Vec<RelPath> = unchanged.iter().map(|(_, p)| p.clone()).collect();
        let scan = rescan_entries(db, root, &[], &paths, scan_opts)?;
        // A read that failed again marks its node dirty again and records nothing new:
        // planned again only for a hash or another change found.
        let again = scan.hashed > 0 || scan.dirty > scan.unhashed.len();
        let nodes: HashMap<RelPath, NodeId> = unchanged.into_iter().map(|(n, p)| (p, n)).collect();
        for (path, why) in scan.unhashed {
            if let Some(node) = nodes.get(&path) {
                self.read_once.insert(*node, Some(why));
            }
        }
        Ok(again)
    }

    /// Tells what still waits (after [`Waited::read`]), by name: the path the user knows each
    /// file by, and why it couldn't be read. Of the files `waited`, which something else waits
    /// for, each; of `alone`, which only their own sync waits for, those this pass tried in
    /// vain (one being written is read once it is quiet, and says nothing meanwhile).
    pub(crate) fn tell(
        &mut self,
        db: &mut StateDb,
        waited: &[NodeId],
        alone: &[NodeId],
    ) -> Result<(), StateError> {
        let in_vain = |node: &NodeId| self.read_once.get(node).cloned().flatten();
        // Tried in vain this pass, not waited for, not told this sweep.
        let skip: HashSet<NodeId> = (waited.iter().copied())
            .chain(self.unread.iter().map(|u| u.node))
            .collect();
        let alone: Vec<NodeId> = (alone.iter().copied())
            .filter(|n| !skip.contains(n) && in_vain(n).is_some())
            .collect();
        if waited.is_empty() && alone.is_empty() {
            return Ok(());
        }
        let (waited, alone) = db.read(|s| Ok((rows_of(s, waited)?, rows_of(s, &alone)?)))?;
        for (row, shown) in waited {
            let told = (
                shown.to_string(),
                in_vain(&row.node).unwrap_or_else(|| "being written".into()),
            );
            if !self.waiting.contains(&told) {
                self.waiting.push(told);
            }
        }
        for (row, shown) in alone {
            if let Some(why) = in_vain(&row.node) {
                self.unread.push(Unread {
                    node: row.node,
                    path: shown.to_string(),
                    why,
                });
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
