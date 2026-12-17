//! The files here not hashed yet (sync semantics §6.3, [`crate::Plan::unhashed`]), as one
//! folder's engine reads them again and tells them.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::SystemTime;

use hbsync_local::{ENTRIES_PER_FOLDER, ScanOptions, Settle, rescan_entries};
use hbsync_platform::{Fingerprint, RelPath};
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

/// What a sync pass did about a file not hashed yet.
#[derive(Debug)]
enum Looked {
    /// Nothing more: it changed since the scan that left it (the scan its change brings reads
    /// it), or its read went through.
    Left,
    /// Not read: a large file written a moment ago, which nothing else waits for.
    Young,
    /// Read in vain, its bytes as the scan saw them: the path the user knows it by, and why.
    InVain(String, String),
}

/// What one sync pass read of the files not hashed yet, and what it tells.
#[derive(Debug, Default)]
pub(crate) struct Waited {
    /// The files not hashed yet that this sync pass looked at already: each once a pass.
    looked: HashMap<NodeId, Looked>,
    /// The files the current sweep found something waiting for, that couldn't be read
    /// ([`crate::SyncReport::waiting`]).
    waiting: Vec<(String, String)>,
    /// The files read in vain that the current sweep's plans left as they were
    /// ([`crate::SyncReport::unread`]), and whether something else waits for each.
    unread: HashMap<NodeId, bool>,
    /// The files too young to read that the current sweep's plans left as they were
    /// ([`crate::SyncReport::young`]).
    young: HashSet<NodeId>,
}

/// What a sweep tells of the files not hashed yet ([`Waited::take_told`]).
#[derive(Debug, Default)]
pub(crate) struct Told {
    pub waiting: Vec<(String, String)>,
    pub unread: Vec<Unread>,
    pub young: Vec<NodeId>,
}

impl Told {
    /// With what the same sync told before (a sweep cut short tells the rest of it): each
    /// file once.
    pub(crate) fn add_to(self, report: &mut crate::SyncReport) {
        for told in self.waiting {
            if !report.waiting.contains(&told) {
                report.waiting.push(told);
            }
        }
        let had: HashSet<NodeId> = report.unread.iter().map(|u| u.node).collect();
        (report.unread).extend(self.unread.into_iter().filter(|u| !had.contains(&u.node)));
        let had: HashSet<NodeId> = report.young.iter().copied().collect();
        (report.young).extend(self.young.into_iter().filter(|n| !had.contains(n)));
    }
}

impl Waited {
    /// A new sync pass: each file not hashed yet is looked at once more.
    pub(crate) fn new_pass(&mut self) {
        self.waiting.clear();
        self.unread.clear();
        self.young.clear();
        self.looked.clear();
    }

    /// What is told of the current sweep so far, taken (the files read in vain by path).
    pub(crate) fn take_told(&mut self) -> Told {
        let mut unread: Vec<Unread> = std::mem::take(&mut self.unread)
            .into_iter()
            .filter_map(|(node, waited_for)| match self.looked.get(&node)? {
                Looked::InVain(path, why) => Some(Unread {
                    node,
                    path: path.clone(),
                    why: why.clone(),
                    waited_for,
                }),
                _ => None,
            })
            .collect();
        unread.sort_by(|a, b| a.path.cmp(&b.path));
        let mut young: Vec<NodeId> = std::mem::take(&mut self.young).into_iter().collect();
        young.sort();
        Told {
            waiting: std::mem::take(&mut self.waiting),
            unread,
            young,
        }
    }

    /// A plan leaves the files here not hashed yet `unhashed` as they are (sync semantics
    /// §6.3): those unchanged since the scan that couldn't read them (locked, unreadable: one
    /// still changing is read by the scan its change brings) are read now, each once a sync
    /// pass. But a large one written a moment ago that nothing asks for (`asked`: what
    /// something waits for, or is compared): it may still be written, a read of it now would
    /// be one at every sync, and a later sync reads it ([`crate::SyncReport::young`]). True
    /// when a read hashed one or found another change: the plan is to be made again. Costs
    /// nothing where no file is left so; then a row and a stat a file, an open (or a read)
    /// and a small write of each unchanged one, and, if that hashed or found a change, one
    /// more plan.
    pub(crate) fn read(
        &mut self,
        db: &mut StateDb,
        root: &Path,
        scan_opts: &ScanOptions,
        asked: &[NodeId],
        unhashed: &[NodeId],
    ) -> Result<bool, StateError> {
        let asked: HashSet<NodeId> = asked.iter().copied().collect();
        // Not looked at yet this pass; or left as too young, and asked for by now.
        let mut fresh: Vec<NodeId> = (asked.iter().chain(unhashed).copied())
            .filter(|n| match self.looked.get(n) {
                None => true,
                Some(Looked::Young) => asked.contains(n),
                Some(_) => false,
            })
            .collect();
        fresh.sort();
        fresh.dedup();
        if fresh.is_empty() {
            return Ok(false);
        }
        // A large file written a moment ago, as the observer leaves one at a batch.
        let now_ns = hbsync_platform::meta::system_time_ns(SystemTime::now());
        let young = |m: &hbsync_platform::LocalMeta| Settle::default().wait(m, now_ns).is_some();
        // Looked at from here on (one asked for now isn't too young any more).
        for node in &fresh {
            self.looked.insert(*node, Looked::Left);
            self.young.remove(node);
        }
        // Those to read, by path: unchanged, and not too young.
        let mut read: HashMap<RelPath, (NodeId, RelPath, Fingerprint)> = HashMap::new();
        for (row, shown) in db.read(|s| rows_of(s, &fresh))? {
            // Its bytes as the scan saw them: size and mtime (a lock, or a mode change, moves
            // ctime at most).
            let unchanged = hbsync_platform::meta::stat(&row.path.to_native(root))
                .ok()
                .filter(|m| row.fingerprint.same_after_rename(m));
            match unchanged {
                Some(m) if !asked.contains(&row.node) && young(&m) => {
                    self.looked.insert(row.node, Looked::Young);
                }
                Some(_) => {
                    read.insert(row.path, (row.node, shown, row.fingerprint));
                }
                None => {}
            }
        }
        let paths: Vec<RelPath> = read.keys().cloned().collect();
        let mut again = false;
        // A few at a time: more of one folder would have the scan list all of it, and read
        // every file there that is still to be hashed as it is sent.
        for paths in paths.chunks(ENTRIES_PER_FOLDER) {
            let scan = rescan_entries(db, root, &[], paths, scan_opts)?;
            // A read that failed again marks its node dirty again and records nothing new:
            // planned again only for a hash or another change found.
            again |= scan.hashed > 0 || scan.dirty > scan.unhashed.len();
            for (path, why) in scan.unhashed {
                let Some((node, shown, seen)) = read.remove(&path) else {
                    continue;
                };
                // In vain if it is still as the scan saw it. One written meanwhile (it
                // changed as it was read, say) is left to the scan that brings.
                let same = hbsync_platform::meta::stat(&path.to_native(root))
                    .is_ok_and(|m| seen.same_after_rename(&m));
                if same {
                    self.looked
                        .insert(node, Looked::InVain(shown.to_string(), why));
                }
            }
        }
        Ok(again)
    }

    /// Tells what a plan leaves waiting (after [`Waited::read`]): of its files not hashed yet
    /// (`unhashed`), those this pass read in vain and those it found too young to read; and
    /// of those something else waits for (`waited`, among them), each by name, with why it
    /// couldn't be read (one being written that nothing waits for says nothing).
    pub(crate) fn tell(
        &mut self,
        db: &mut StateDb,
        waited: &[NodeId],
        unhashed: &[NodeId],
    ) -> Result<(), StateError> {
        for node in unhashed {
            match self.looked.get(node) {
                Some(Looked::InVain(..)) => {
                    self.unread.entry(*node).or_insert(false);
                }
                Some(Looked::Young) => {
                    self.young.insert(*node);
                }
                Some(Looked::Left) | None => {}
            }
        }
        if waited.is_empty() {
            return Ok(());
        }
        let rows = db.read(|s| rows_of(s, waited))?;
        for (row, shown) in rows {
            let why = match self.looked.get(&row.node) {
                Some(Looked::InVain(_, why)) => {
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
