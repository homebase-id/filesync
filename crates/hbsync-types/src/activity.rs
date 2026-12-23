//! What was synced, for people to see: the "recently synced" list.

use serde::{Deserialize, Serialize};

use crate::{NodeId, NodeKind, removal_time};

/// One thing synced, or several of one kind in one folder taken together.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Synced {
    /// Unix seconds.
    pub at: u64,
    pub kind: SyncedKind,
    /// Relative to the synced folder, `/`-separated. For several taken together: their folder
    /// (empty for the top).
    pub path: String,
    /// 1, or how many were taken together.
    pub files: u64,
    /// The file's size, or the sizes added up; 0 for moves and deletes.
    pub bytes: u64,
}

impl Synced {
    /// Several taken together, under their folder.
    pub fn is_group(&self) -> bool {
        self.files > 1
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncedKind {
    /// A new or changed file here, sent to Homebase.
    Uploaded,
    /// A new or changed file from Homebase.
    Downloaded,
    /// Moved or renamed here; Homebase follows.
    MovedRemotely,
    /// Moved or renamed on another device; followed here.
    MovedLocally,
    /// Deleted here; deleted from Homebase.
    DeletedRemotely,
    /// Deleted on another device; deleted here too (kept in Recently deleted). On the control
    /// socket by its old name, which a tray of an earlier version reads.
    #[serde(rename = "trashed_locally")]
    DeletedLocally,
}

impl SyncedKind {
    /// Every kind ([`tests::every_kind_is_listed`] fails to build when one is added: list it
    /// here too).
    pub const ALL: [SyncedKind; 6] = [
        SyncedKind::Uploaded,
        SyncedKind::Downloaded,
        SyncedKind::MovedRemotely,
        SyncedKind::MovedLocally,
        SyncedKind::DeletedRemotely,
        SyncedKind::DeletedLocally,
    ];

    /// The item is gone from where it was (here or on Homebase).
    pub fn removes(self) -> bool {
        matches!(
            self,
            SyncedKind::DeletedRemotely | SyncedKind::DeletedLocally
        )
    }

    /// A file's bytes went over.
    pub fn moves_bytes(self) -> bool {
        matches!(self, SyncedKind::Uploaded | SyncedKind::Downloaded)
    }
}

/// How far a sync is: its files (transfers, moves and deletes) and the bytes of its transfers,
/// done and to do.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Progress {
    pub files_done: u64,
    pub files_total: u64,
    pub bytes_done: u64,
    pub bytes_total: u64,
}

/// One item in Recently deleted (node schema): out of the tree, restorable until the purge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Deleted {
    pub node: NodeId,
    /// The folder it was in.
    pub parent: NodeId,
    /// Where it was, `/`-separated, for people.
    pub path: String,
    pub kind: NodeKind,
    /// Files only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub size: Option<u64>,
    /// Unix ms, the server's time (for this device's own removal from the write's answer);
    /// `None` where no answer or feed row gave it yet: just now, and newer than any other.
    #[serde(default)]
    pub removed_at_ms: Option<i64>,
    /// The node it was deleted with (itself, or a folder it was in): restoring that
    /// one restores this one.
    pub root: NodeId,
    /// The folder of this device it comes back to (its path); `None`: a part of the drive no
    /// folder here syncs. `path` is below that folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub folder: Option<String>,
    /// An item deleted on its own that emptying it leaves in Recently deleted: it holds a node
    /// that isn't deleted (a delete that never finished, or one written into it since). Emptying
    /// it still takes what else is in it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub stays: bool,
}

impl Deleted {
    /// [`removal_time`]: an open one is the newest.
    pub fn time(&self) -> i64 {
        removal_time(self.removed_at_ms)
    }
}

/// Files and folders, counted: what `hbsync status --counts` shows of a folder on each side.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct Tally {
    pub files: u64,
    pub folders: u64,
}

/// A sync folder on disk, counted (`hbsync_local::count`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OnDisk {
    /// What syncs: the files and folders the filter lets through.
    pub syncs: Tally,
    /// Left out by the built-in junk list or the user's ignore rules, each with what is in
    /// it counted as one.
    pub ignored: u64,
    /// What never syncs: links, devices, names the drive doesn't take.
    pub unsyncable: u64,
    /// Folders that couldn't be listed: what is in them isn't counted.
    pub unreadable: u64,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// [`SyncedKind::ALL`] lists every kind: a new one doesn't build here until it is
    /// matched, which is the moment to list it.
    #[test]
    fn every_kind_is_listed() {
        for kind in SyncedKind::ALL {
            match kind {
                SyncedKind::Uploaded
                | SyncedKind::Downloaded
                | SyncedKind::MovedRemotely
                | SyncedKind::MovedLocally
                | SyncedKind::DeletedRemotely
                | SyncedKind::DeletedLocally => {}
            }
        }
        let mut all = SyncedKind::ALL.to_vec();
        all.sort();
        all.dedup();
        assert_eq!(all.len(), SyncedKind::ALL.len());
    }
}
