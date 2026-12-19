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

/// What a sync's totals hold and isn't done yet: each operation that shows ([`kind_of`]), by
/// its node and kind, with the bytes counted for it. Each once, however many rounds plan it
/// (a sync plans its dirty nodes page by page, round after round, and what a round leaves
/// undone is planned again by a later one: filesync #588), its bytes as the last plan saw
/// them. One done is forgotten: planned again after that, it is new work, counted again. So
/// it holds what is planned and not done: a page's and what is stuck, about 40 bytes each
/// in a table up to half empty.
#[derive(Debug, Default)]
pub(crate) struct Counted(HashMap<(NodeId, SyncedKind), Option<u64>>);

impl Counted {
    /// Whether `node`'s `kind`, planned now, is one more for the total: not in it, or done
    /// since it was counted.
    fn file(&mut self, node: NodeId, kind: SyncedKind) -> bool {
        match self.0.entry((node, kind)) {
            Entry::Vacant(new) => {
                new.insert(None);
                true
            }
            Entry::Occupied(_) => false,
        }
    }

    /// The bytes counted for `node`'s `kind` are `size` from now on: what they were (none,
    /// when not counted yet), for one in the total; `None` for one that isn't (done since).
    fn bytes(&mut self, node: NodeId, kind: SyncedKind, size: u64) -> Option<u64> {
        let counted = self.0.get_mut(&(node, kind))?;
        Some(counted.replace(size).unwrap_or(0))
    }

    /// Whether `node`'s `kind`, done now, is one more done: counted, and not done since.
    fn done(&mut self, node: NodeId, kind: SyncedKind) -> bool {
        self.0.remove(&(node, kind)).is_some()
    }

    /// What is counted of `node`, of any kind, done now without its operation: how many,
    /// and their bytes.
    fn done_otherwise(&mut self, node: NodeId) -> (u64, u64) {
        let (mut files, mut bytes) = (0, 0);
        for kind in SyncedKind::ALL {
            if let Some(counted) = self.0.remove(&(node, kind)) {
                files += 1;
                bytes += counted.unwrap_or(0);
            }
        }
        (files, bytes)
    }
}

impl Counters {
    /// `node`'s `kind` was planned: one more file for the total, unless an earlier round of
    /// the sync counted it and it isn't done.
    pub(crate) fn planned(&self, nodes: impl Iterator<Item = (NodeId, SyncedKind)>) {
        let new = {
            let mut counted = crate::lock(&self.counted);
            nodes
                .filter(|(node, kind)| counted.file(*node, *kind))
                .count()
        };
        self.files_total.fetch_add(new as u64, Ordering::Relaxed);
    }

    /// The transfers `sizes` (node, kind, bytes) are in the total with these bytes from now
    /// on: added for one not counted yet, put right for one planned before at another size
    /// (a file that grew meanwhile).
    pub(crate) fn sized(&self, sizes: impl Iterator<Item = (NodeId, SyncedKind, u64)>) {
        let (mut more, mut less) = (0u64, 0u64);
        {
            let mut counted = crate::lock(&self.counted);
            for (node, kind, size) in sizes {
                if let Some(was) = counted.bytes(node, kind, size) {
                    more += size.saturating_sub(was);
                    less += was.saturating_sub(size);
                }
            }
        }
        self.bytes_total.fetch_add(more, Ordering::Relaxed);
        self.bytes_total.fetch_sub(less, Ordering::Relaxed);
    }

    /// `node`'s `kind` is done: one more file done, if it was counted and not done since.
    pub(crate) fn done(&self, node: NodeId, kind: SyncedKind) {
        if crate::lock(&self.counted).done(node, kind) {
            self.files_done.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// `nodes` are as they should be without the operations counted for them (an upload
    /// that landed though its answer was lost, settled by a later plan; what this device
    /// stopped syncing, with what is below it): they are done, with their bytes. An upload's
    /// are all still to count (those of a try that failed, or that left it on its way to
    /// another identity's drive, come off: [`crate::transfer`]); a download's
    /// that came before it broke off count twice so (bytes done run ahead, which is shown
    /// as the total). One lock, and none where nothing is counted: every file sent is
    /// settled by a later plan.
    pub(crate) fn done_otherwise(&self, nodes: impl IntoIterator<Item = NodeId>) {
        let (mut files, mut bytes) = (0, 0);
        {
            let mut counted = crate::lock(&self.counted);
            if counted.0.is_empty() {
                return;
            }
            for node in nodes {
                let (f, b) = counted.done_otherwise(node);
                files += f;
                bytes += b;
            }
        }
        self.files_done.fetch_add(files, Ordering::Relaxed);
        self.bytes_done.fetch_add(bytes, Ordering::Relaxed);
    }

    /// `node`'s `kind` isn't to do any more and nothing stands for it done: its upload goes
    /// on under another node (a conflict copy, an id of its own), counted there. It comes off
    /// the totals.
    pub(crate) fn dropped(&self, node: NodeId, kind: SyncedKind) {
        if let Some(bytes) = crate::lock(&self.counted).0.remove(&(node, kind)) {
            self.files_total.fetch_sub(1, Ordering::Relaxed);
            self.bytes_total
                .fetch_sub(bytes.unwrap_or(0), Ordering::Relaxed);
        }
    }

    /// Whether anything counted isn't done.
    pub(crate) fn any_left(&self) -> bool {
        !crate::lock(&self.counted).0.is_empty()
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

    /// An operation is one file and its bytes once, however often it is planned, till it is
    /// done; planned after that, it is new work. Its bytes are what the last plan saw.
    #[test]
    fn what_is_planned_counts_once_till_it_is_done() {
        let c = Counters::default();
        let (node, up, moved) = (NodeId::ROOT, SyncedKind::Uploaded, SyncedKind::MovedLocally);
        let plan = || {
            c.planned([(node, up), (node, moved)].into_iter());
            c.sized([(node, up, 10)].into_iter());
        };
        plan();
        plan();
        assert_eq!((c.get().files_total, c.get().bytes_total), (2, 10));
        // Grown since: the total follows.
        c.sized([(node, up, 25)].into_iter());
        assert_eq!(c.get().bytes_total, 25);
        // The move is done; the upload, planned again, isn't counted again.
        c.done(node, moved);
        c.done(node, moved);
        c.planned([(node, up)].into_iter());
        assert_eq!((c.get().files_done, c.get().files_total), (1, 2));
        // Settled without its upload: done, with its bytes.
        c.done_otherwise([node]);
        assert_eq!((c.get().files_done, c.get().bytes_done), (2, 25));
        assert!(!c.any_left());
        // Done, it isn't sized (its bytes were counted with its plan); planned again, it is
        // new work.
        c.sized([(node, up, 7)].into_iter());
        assert_eq!(c.get().bytes_total, 25);
        plan();
        assert_eq!((c.get().files_total, c.get().bytes_total), (4, 35));
        // Its upload goes on under another node: off the totals, once.
        c.dropped(node, up);
        c.dropped(node, up);
        assert_eq!((c.get().files_total, c.get().bytes_total), (3, 25));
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
