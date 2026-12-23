//! A folder's rows, counted: what `hbsync status --counts` shows beside a count of the folder
//! on disk. Read when asked for, never by a sync.

use hbsync_types::NodeId;
use hbsync_types::activity::Tally;
use rusqlite::params_from_iter;

use super::{ID_OF, ReadTx};
use crate::Result;

/// A folder's rows, counted ([`ReadTx::counted`]).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Counted {
    /// What both sides last agreed on (`base`).
    pub synced: Tally,
    /// What is live in the folder's part of the drive (the mirror).
    pub drive: Tally,
    /// What is still to do or to answer ([`ReadTx::pending_count`]: the status' count).
    pub waiting: u64,
}

const FILES_AND_FOLDERS: &str = "coalesce(sum(kind = 0), 0), coalesce(sum(kind = 1), 0)";

fn tally((files, folders): (u64, u64)) -> Tally {
    Tally { files, folders }
}

impl ReadTx<'_> {
    /// The folder's rows, counted in this one snapshot. Of the drive, what is live below the
    /// folder's top (not the top itself), without the drive's folders `outside` and what is
    /// in them: the parts of the drive other folders hold (sync semantics §12), which the
    /// caller names. A node whose place isn't known (its folder gone from the drive) is in no
    /// folder's count; on another identity's drive, one whose folder isn't shared is at the
    /// top, as the folder shows it (§13). `base` is counted from its index alone; the mirror's
    /// rows are read ([`ReadTx::drive_below`]).
    pub fn counted(&self, outside: &[NodeId]) -> Result<Counted> {
        Ok(Counted {
            synced: self.rows("base")?,
            drive: self.drive_below(self.coords()?.top, outside)?,
            waiting: self.pending_count()?,
        })
    }

    /// What the folder's last observation saw on disk (`local`), counted. No index holds a
    /// row's kind: the folder's rows are read whole (some 120 bytes each), so this is asked
    /// only where it has something to tell.
    pub fn scanned(&self) -> Result<Tally> {
        self.rows("local")
    }

    /// The folder's files and folders in `table`.
    fn rows(&self, table: &str) -> Result<Tally> {
        let sql = format!("SELECT {FILES_AND_FOLDERS} FROM {table} WHERE folder = $F");
        self.count2(&sql, []).map(tally)
    }

    /// The mirror's nodes below `top`, counted, without `outside` and what is in them. Walked
    /// from the top down by the mirror's index of parents: a cycle, which nothing reaches
    /// from a top outside it, ends at the node it began with (`UNION`). On another
    /// identity's drive the walk also begins at each folder the picture lacks
    /// ([`ReadTx::lacking`]): what is in one is at the top there ([`ReadTx::seen`]). The top
    /// may have no id yet (the root gets one with its first item): `IS NOT` then leaves
    /// nothing out, where `!=` would leave out everything.
    ///
    /// Costs a read of the mirror's rows in that part, not of an index: no index of
    /// `remote` holds a row's kind (one that did would cost every write of the mirror). The
    /// ids walked are kept in memory meanwhile, 8 bytes and their tree each.
    fn drive_below(&self, top: NodeId, outside: &[NodeId]) -> Result<Tally> {
        // (Each `?` is numbered after `?1`, the top's.)
        let left_out = vec!["?"; outside.len()].join(", ");
        let lacking = match self.shared()? {
            true => self.lacking()?,
            false => [].into(),
        };
        let lacking: Vec<String> = lacking.iter().map(i64::to_string).collect();
        let lacking = lacking.join(", ");
        let sql = format!(
            "WITH RECURSIVE sub(id) AS (SELECT {ID_OF} \
               UNION SELECT id FROM nodes WHERE id IN ({lacking}) \
               UNION SELECT m.id FROM remote m JOIN sub ON m.parent = sub.id \
               WHERE m.id NOT IN (SELECT id FROM nodes WHERE uuid IN ({left_out}))) \
             SELECT {FILES_AND_FOLDERS} FROM remote \
             WHERE id IN (SELECT id FROM sub) AND id IS NOT {ID_OF}"
        );
        let ids = std::iter::once(&top).chain(outside).map(|n| n.0.as_bytes());
        self.count2(&sql, params_from_iter(ids)).map(tally)
    }
}
