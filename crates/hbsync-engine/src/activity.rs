//! The "recently synced" list: what the executor did, worded as paths for people, with many
//! changes of one kind in one folder taken together.

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, Ordering};

use hbsync_state::{ReadTx, StateError};
use hbsync_types::activity::{Progress, Synced, SyncedKind};
use hbsync_types::{NodeId, NodeKind};

use crate::reconcile::Op;

/// More than this many changes of one kind in one folder, in one run, become one entry.
pub(crate) const GROUP_OVER: usize = 10;

/// Entries kept in the state DB.
pub(crate) const KEEP: usize = 500;

/// Entries of a run kept while it goes on, each by itself ([`GROUP_OVER`] counts at its end):
/// more than anyone shows at once, and few enough to leave the older ones in the list.
pub(crate) const LIVE: usize = 50;

/// A run puts what it did on the list this far apart at most, and not before it has run
/// this long: about 11 kB written to the state DB each time (measured: three pages and a
/// commit), which a run of many small files would otherwise pay per file, and a sync that is
/// over sooner not at all.
pub(crate) const TOLD_EVERY: std::time::Duration = std::time::Duration::from_secs(2);

/// How far a sync is, counted as it goes ([`Progress`] when read). Shared with whoever shows
/// it; started over at each sync that doesn't go on where the last one stopped
/// ([`crate::Engine::goes_on`]), but for `listed`.
#[derive(Debug, Default)]
pub struct Counters {
    pub files_done: AtomicU64,
    pub files_total: AtomicU64,
    pub bytes_done: AtomicU64,
    pub bytes_total: AtomicU64,
    /// What the totals hold that isn't done, by node ([`Counted`]): started over with them.
    pub(crate) counted: Mutex<Counted>,
    /// Moves whenever the recent list changes, for as long as these counters live (never
    /// started over; no count of anything: an entry listed by itself and again in a group
    /// moves it twice): whoever shows the list reads it again then, while a sync runs too.
    pub listed: AtomicU64,
}

impl Counters {
    pub fn reset(&self) {
        for n in [
            &self.files_done,
            &self.files_total,
            &self.bytes_done,
            &self.bytes_total,
        ] {
            n.store(0, Ordering::Relaxed);
        }
        self.forget();
    }

    /// Frees what the totals are counted by: for a sync's end, when the next one won't go on
    /// with them (it starts them over).
    pub(crate) fn forget(&self) {
        *crate::lock(&self.counted) = Counted::default();
    }

    pub fn get(&self) -> Progress {
        let get = |n: &AtomicU64| n.load(Ordering::Relaxed);
        Progress {
            files_done: get(&self.files_done),
            files_total: get(&self.files_total),
            bytes_done: get(&self.bytes_done),
            bytes_total: get(&self.bytes_total),
        }
    }
}

/// What a sync's totals hold and isn't done yet, by node, with whether its bytes are in
/// them: each file and its bytes once, however many rounds plan it (a sync plans its dirty
/// nodes page by page, round after round, and what a round leaves undone is planned again by
/// a later one: filesync #588). A node done is forgotten: planned again after that, it is
/// new work, counted again. So it holds what is planned and not done: a page's nodes and
/// what is stuck, 17 bytes a node in a table up to half empty.
#[derive(Debug, Default)]
pub(crate) struct Counted(HashMap<NodeId, bool>);

impl Counted {
    /// Whether `node`, planned now, is one more file for the total: not in it, or done
    /// since it was counted.
    pub(crate) fn file(&mut self, node: NodeId) -> bool {
        match self.0.entry(node) {
            Entry::Vacant(new) => {
                new.insert(false);
                true
            }
            Entry::Occupied(_) => false,
        }
    }

    /// Whether `node`'s bytes are still to be added to the total. Not those of a node that
    /// isn't counted as a file ([`Counted::file`] comes first: every transfer shows,
    /// [`kind_of`]): it was done since, by another operation of the same plan, and its bytes
    /// were counted with the plan.
    pub(crate) fn bytes(&mut self, node: NodeId) -> bool {
        self.0
            .get_mut(&node)
            .is_some_and(|bytes| !std::mem::replace(bytes, true))
    }

    /// Whether `node`, done now, is one more file done: counted, and not done since.
    pub(crate) fn done(&mut self, node: NodeId) -> bool {
        self.0.remove(&node).is_some()
    }
}

/// What `op` shows as in the list, if anything: transfers, moves and deletes.
pub(crate) fn kind_of(op: &Op) -> Option<SyncedKind> {
    Some(match op {
        Op::RemoteCreate {
            kind: NodeKind::File,
            ..
        }
        | Op::RemoteUpdate { upload: true, .. } => SyncedKind::Uploaded,
        Op::LocalDownload { .. } => SyncedKind::Downloaded,
        Op::RemoteUpdate { upload: false, .. } => SyncedKind::MovedRemotely,
        Op::LocalMove { .. } => SyncedKind::MovedLocally,
        Op::RemoteDelete { .. } => SyncedKind::DeletedRemotely,
        Op::LocalDelete { .. } => SyncedKind::DeletedLocally,
        _ => return None,
    })
}

/// Where `node` is, for people: its local path, or else the path it had when last synced (a
/// node deleted here). `None` for a node this device never had.
pub(crate) fn path_of(s: &ReadTx<'_>, node: NodeId) -> Result<Option<String>, StateError> {
    match s.local_by_node(node)? {
        Some(row) => Ok(Some(row.path.as_str().to_owned())),
        None => synced_path_of(s, node),
    }
}

/// [`path_of`], an item parked for the one that takes its name at the place it had
/// ([`crate::view::parked_place`]): people never gave it its temporary name.
pub(crate) fn shown_path_of(s: &ReadTx<'_>, node: NodeId) -> Result<Option<String>, StateError> {
    match s.local_by_node(node)? {
        Some(row) => {
            let place = crate::view::parked_place(s, &row)?.unwrap_or(row.path);
            Ok(Some(place.as_str().to_owned()))
        }
        None => synced_path_of(s, node),
    }
}

/// The path `node` had when last synced: where one with no local row was.
pub(crate) fn synced_path_of(s: &ReadTx<'_>, node: NodeId) -> Result<Option<String>, StateError> {
    joined_up(node, |at| {
        Ok(s.get_base(at)?
            .map(|b| (b.local_name.unwrap_or(b.state.name), b.state.parent)))
    })
}

/// [`path_of`] as the mirror has it: where `node` is on the drive, in the folder's coordinates.
pub(crate) fn drive_path_of(s: &ReadTx<'_>, node: NodeId) -> Result<Option<String>, StateError> {
    joined_up(node, |at| Ok(s.get_mirror(at)?.map(|m| (m.name, m.parent))))
}

/// The names from the top down to `node`, `/`-separated, as `step` gives each node's name and
/// folder: only a path that reaches the top is one (a gap or a cycle gives none).
fn joined_up(
    node: NodeId,
    step: impl FnMut(NodeId) -> Result<Option<(String, NodeId)>, StateError>,
) -> Result<Option<String>, StateError> {
    let up = crate::walk::up::<_, StateError>(node, step)?;
    if up.end != crate::walk::End::Top {
        return Ok(None);
    }
    let mut names = up.items;
    names.reverse();
    Ok(Some(names.join("/")))
}

fn folder_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

/// Takes the changes of one kind in one folder together when there are more than `over`:
/// one entry for the folder, at the place of the first, with their count and sizes added up.
pub(crate) fn group(entries: Vec<Synced>, over: usize) -> Vec<Synced> {
    let key = |e: &Synced| (e.kind, folder_of(&e.path).to_owned());
    let mut counts: HashMap<(SyncedKind, String), usize> = HashMap::new();
    for e in &entries {
        *counts.entry(key(e)).or_default() += 1;
    }
    // Where each group's entry is in `out`.
    let mut at: HashMap<(SyncedKind, String), usize> = HashMap::new();
    let mut out: Vec<Synced> = Vec::new();
    for e in entries {
        let k = key(&e);
        if counts[&k] <= over {
            out.push(e);
            continue;
        }
        match at.get(&k) {
            Some(&i) => {
                let g = &mut out[i];
                g.files += e.files;
                g.bytes += e.bytes;
                g.at = g.at.max(e.at);
            }
            None => {
                at.insert(k.clone(), out.len());
                out.push(Synced { path: k.1, ..e });
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A node is one file and its bytes once, however often it is planned, till it is done;
    /// planned after that, it is new work.
    #[test]
    fn a_node_counts_once_till_it_is_done() {
        let mut counted = Counted::default();
        let node = NodeId::ROOT;
        assert!(counted.file(node) && !counted.file(node));
        assert!(counted.bytes(node) && !counted.bytes(node));
        assert!(counted.done(node) && !counted.done(node), "done once");
        assert!(counted.file(node) && counted.bytes(node), "planned again");
        assert!(counted.done(node));
        assert!(!counted.done(NodeId::OUTSIDE), "never counted");
    }

    fn entry(kind: SyncedKind, path: &str, bytes: u64) -> Synced {
        Synced {
            at: 1_700_000_000,
            kind,
            path: path.into(),
            files: 1,
            bytes,
        }
    }

    #[test]
    fn many_in_one_folder_become_one() {
        let mut entries = vec![entry(SyncedKind::Uploaded, "notes.txt", 5)];
        for i in 0..12 {
            entries.push(entry(
                SyncedKind::Downloaded,
                &format!("Photos/2024/p{i}.jpg"),
                10,
            ));
        }
        // Another kind in the same folder, and few in another folder: kept one by one.
        entries.push(entry(SyncedKind::Uploaded, "Photos/2024/mine.jpg", 7));
        entries.push(entry(SyncedKind::Downloaded, "Docs/a.pdf", 3));
        let out = group(entries, GROUP_OVER);
        assert_eq!(
            out,
            vec![
                entry(SyncedKind::Uploaded, "notes.txt", 5),
                Synced {
                    files: 12,
                    ..entry(SyncedKind::Downloaded, "Photos/2024", 120)
                },
                entry(SyncedKind::Uploaded, "Photos/2024/mine.jpg", 7),
                entry(SyncedKind::Downloaded, "Docs/a.pdf", 3),
            ]
        );
        // The top folder's group is the empty path.
        let top = (0..11)
            .map(|i| entry(SyncedKind::DeletedLocally, &format!("f{i}"), 0))
            .collect();
        assert_eq!(group(top, GROUP_OVER)[0].path, "");
    }
}
