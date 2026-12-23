//! A folder's rows, counted: what `hbsync status --counts` shows beside a count of the folder
//! on disk. Read when asked for, never by a sync.

use hbsync_types::NodeId;
use hbsync_types::activity::Tally;
use rusqlite::params_from_iter;

use super::ReadTx;
use crate::Result;

/// A folder's rows, counted ([`ReadTx::counted`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counted {
    /// What the last observation saw on disk (`local`).
    pub seen: Tally,
    /// What both sides last agreed on (`base`).
    pub synced: Tally,
    /// What is live in the folder's part of the drive (the mirror).
    pub drive: Tally,
    /// Nodes still to reconcile (`dirty`).
    pub waiting: u64,
}

const FILES_AND_FOLDERS: &str = "coalesce(sum(kind = 0), 0), coalesce(sum(kind = 1), 0)";

impl ReadTx<'_> {
    /// The folder's rows, counted in this one snapshot. Of the drive, what is live below the
    /// folder's top (not the top itself), without the drive's folders `outside` and what is
    /// in them: the parts of the drive other folders hold (sync semantics §12), which the
    /// caller names. A node whose place isn't known (its folder gone from the drive) is in no
    /// folder's count.
    pub fn counted(&self, outside: &[NodeId]) -> Result<Counted> {
        let tally = |(files, folders)| Tally { files, folders };
        let seen = self.count2(&format!(
            "SELECT {FILES_AND_FOLDERS} FROM local WHERE folder = $F"
        ))?;
        let synced = self.count2(&format!(
            "SELECT {FILES_AND_FOLDERS} FROM base WHERE folder = $F"
        ))?;
        Ok(Counted {
            seen: tally(seen),
            synced: tally(synced),
            drive: self.drive_below(self.coords()?.top, outside)?,
            waiting: self.dirty_count()?,
        })
    }

    /// The mirror's nodes below `top`, counted, without `outside` and what is in them. Walked
    /// from the top down by the mirror's index of parents: a cycle, which nothing reaches
    /// from a top outside it, ends at the node it began with (`UNION`).
    fn drive_below(&self, top: NodeId, outside: &[NodeId]) -> Result<Tally> {
        let left_out = match outside.len() {
            0 => String::new(),
            n => format!(
                " WHERE m.id NOT IN (SELECT id FROM nodes WHERE uuid IN (?{}))",
                (2..n + 2)
                    .map(|i| i.to_string())
                    .collect::<Vec<_>>()
                    .join(", ?")
            ),
        };
        let sql = format!(
            "WITH RECURSIVE sub(id) AS (SELECT id FROM nodes WHERE uuid = ?1 \
               UNION SELECT m.id FROM remote m JOIN sub ON m.parent = sub.id{left_out}) \
             SELECT {FILES_AND_FOLDERS} FROM remote \
             WHERE id IN (SELECT id FROM sub) AND id != (SELECT id FROM nodes WHERE uuid = ?1)"
        );
        let ids = std::iter::once(&top).chain(outside).map(|n| n.0.as_bytes());
        let (files, folders) = self.prep(&sql)?.query_row(params_from_iter(ids), |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
        })?;
        Ok(Tally { files, folders })
    }

    /// The files in Recently deleted, counted: the account's, whatever folder they were in.
    pub fn removed_files(&self) -> Result<u64> {
        self.count("SELECT COUNT(*) FROM removed WHERE kind = 0")
    }
}
