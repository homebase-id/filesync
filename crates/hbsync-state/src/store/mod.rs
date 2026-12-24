//! Typed access to the tables, inside one transaction.
//!
//! Every node has a small integer id (`nodes`, never reused), and every table is keyed by it;
//! the UUIDs appear once. The local side is a tree like the other two: each row holds its
//! parent and its name, and paths are derived. Moving a folder rewrites one row.

use hbsync_namemap::sibling_hash;
use hbsync_platform::{FileId, Fingerprint, RelPath};
use hbsync_types::activity::Synced;
use hbsync_types::schema::{
    Keys, NodeContent, keys_from_str, tags_from_str, tags_in_keys, tags_to_string,
};
use hbsync_types::{
    ContentHash, ContentState, Doomed, FileContent, FileToken, NodeId, NodeKind, NodeState,
    RemoteFileId, RemoteRef, Tags, Target, VersionTag, Written,
};
use std::collections::HashMap;

use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::codec;
use crate::coords::Coords;
use crate::keys::{AccountKey, FolderKey};
use crate::{Result, StateError};

mod base;
mod counts;
pub use counts::Counted;
mod dirty;
pub use dirty::Mark;
mod folders;
mod guard;
mod kv;
mod local;
mod mirror;
#[cfg(feature = "testkit")]
pub use mirror::put_desktops;
mod parked;
mod picture;
pub use picture::{Answer, Answered, Left};
mod refused;
pub use refused::Refused;
mod suspects;
pub use suspects::GoneSuspect;
mod removed;
mod tombstones;
mod unreadable;
pub use unreadable::Known;

/// The agreed state of one node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BaseRow {
    pub node: NodeId,
    pub state: NodeState,
    pub remote: RemoteRef,
    pub content_state: ContentState,
    /// The local spelling, when the name map says it must be recorded.
    pub local_name: Option<String>,
    /// Hash of the local bytes when the content was agreed (`state.content.hash` is the
    /// remote's representation, which may use another algorithm).
    pub local_hash: Option<hbsync_types::ContentHash>,
}

/// A download (or folder) about to be put in place (written before its batch runs): the base
/// its commit settles against (the drive's version it acts on, with the bytes fetched), where
/// it goes, what the item holds of tags there and what the item there held before (`None`: not
/// known; none where there was no item), and the version of the base its plan saw, which its
/// commit checks the base is still at.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placing {
    pub base: BaseRow,
    pub target: RelPath,
    pub placed_tags: Option<Tags>,
    pub prior_tags: Option<Tags>,
    pub base_at: PlannedBase,
    /// Since when recovery has kept it waiting, its file there but not hashed yet, Unix
    /// milliseconds (the column `held_ms`).
    pub waiting_since_ms: Option<i64>,
}

/// The base a placement's plan saw.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlannedBase {
    /// Not known which base the plan saw (its node is gone on the drive as the plan read it):
    /// settled against the base as it is.
    Unchecked,
    /// No base.
    Absent,
    At(VersionTag),
}

impl From<Option<VersionTag>> for PlannedBase {
    fn from(version: Option<VersionTag>) -> Self {
        version.map_or(PlannedBase::Absent, PlannedBase::At)
    }
}

impl BaseRow {
    /// A base of local content holding `state`, agreed at `remote`.
    pub fn new(node: NodeId, state: NodeState, remote: RemoteRef) -> BaseRow {
        BaseRow {
            node,
            state,
            remote,
            content_state: ContentState::Local,
            local_name: None,
            local_hash: None,
        }
    }
}

/// What the last observation saw at one local path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LocalRow {
    pub path: RelPath,
    pub node: NodeId,
    pub kind: NodeKind,
    pub fingerprint: Fingerprint,
    pub executable: Option<bool>,
    /// `None` until hashed; always `None` for folders.
    pub hash: Option<hbsync_types::ContentHash>,
    /// A new file to be hashed as it is sent (sync semantics §3, Hash on send): `hash` is
    /// `None` by design, and it isn't one of the files not hashed yet. The commit of its upload
    /// writes the hash it sent.
    pub send_hash: bool,
    /// `None` if not known: no tags on this system or file system, or the read failed.
    pub tags: Option<Tags>,
}

/// The client's copy of one live remote node.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MirrorRow {
    pub file_id: RemoteFileId,
    pub version: VersionTag,
    pub node: NodeId,
    pub parent: NodeId,
    pub name: String,
    pub kind: NodeKind,
    /// Files only.
    pub file: Option<MirrorFile>,
    /// Content keys sync carries without acting on them (JSON object: unknown keys, the
    /// creation time `ct` and the tags), written back unchanged.
    pub content_extra: Option<String>,
    /// The file's [`FileToken`], once a write or the feed has given it.
    pub token: Option<FileToken>,
    /// When this version was written, the server's time (Unix ms, the feed's header): whether
    /// the node went with a removed folder it is in depends on it (node schema, Recently
    /// deleted). This device's own write has it from the write's answer; `None` where neither
    /// an answer nor the feed gave it ([`AccountTx::refresh_time`]); a removed node's is its
    /// removal time.
    pub changed_at: Option<i64>,
    /// Whether this identity may change the node, on another identity's drive
    /// (`RemoteHeader::writable`): as the feed's header said. A row of this device's own
    /// write doesn't say: it keeps what the store has of its file, and a file it made takes
    /// its folder's ([`AccountTx::answered`]). Not kept of a node in Recently deleted.
    pub writable: bool,
}

/// A remote node in Recently deleted: its row as it was, and when it went there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemovedRow {
    pub row: MirrorRow,
    /// Unix ms, the server's time of the removal (this device's own from the write's answer).
    /// Open (`None`) where no answer or feed row gave it yet: never this device's clock, and
    /// the newest of all where times are compared ([`RemovedRow::time`]).
    pub removed_at: Option<i64>,
}

/// A row of Recently deleted as this device recorded it: with its place in this device's order
/// of recording removals (the account's counter when `put_removed` first recorded that
/// version; [`ReadTx::removed_seq`]). What a listing saw is what has a `seq` up to the counter it
/// read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Recorded {
    pub removed: RemovedRow,
    pub seq: u64,
}

impl RemovedRow {
    /// The removal's time for comparing: an open one is the newest
    /// ([`hbsync_types::removal_time`]).
    pub fn time(&self) -> i64 {
        hbsync_types::removal_time(self.removed_at)
    }

    /// Whether it was removed before `before` (Unix ms, the server's): a time known, and not 0
    /// (a header without one, a server's time of 0: never old). The SQL of
    /// [`ReadTx::removed_before`](crate::ReadTx::removed_before) says the same.
    pub fn removed_before(&self, before: i64) -> bool {
        self.removed_at.is_some_and(|at| at > 0 && at < before)
    }

    /// This file at the version recorded in Recently deleted: what a delete may name.
    pub fn doomed(&self) -> Doomed {
        Doomed::unchecked(self.row.remote_ref())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MirrorFile {
    pub hash: hbsync_types::ContentHash,
    pub size: u64,
    /// `None` for a file another writer left without one (node schema: a reader keeps it, as a
    /// file with no date): written back without one, never as 1970.
    pub mtime_ms: Option<i64>,
    pub executable: bool,
}

/// Where a sweep over the dirty set stopped (see [`ReadTx::dirty_marks`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DirtyCursor(i64);

impl MirrorRow {
    /// The row of a node this device wrote as `content` (a file of content `hash`), as the
    /// write's answer (`written`) has it: with its token and the server's time of the version.
    pub fn written(
        written: Written,
        node: NodeId,
        parent: NodeId,
        kind: NodeKind,
        content: &NodeContent,
        hash: Option<ContentHash>,
    ) -> MirrorRow {
        MirrorRow {
            token: written.target.token,
            changed_at: written.changed_at,
            ..MirrorRow::from_content(written.target.at, node, parent, kind, content, hash)
        }
    }

    /// This row as a write that changed only its version (a removal, a restore) answered.
    pub fn rewritten(&self, written: Written) -> MirrorRow {
        MirrorRow {
            version: written.target.at.version,
            token: written.target.token,
            changed_at: written.changed_at,
            ..self.clone()
        }
    }

    /// The row of a node written as `content`, now at `at`. A file has its payload's content
    /// hash; a file without one has no [`MirrorFile`].
    pub fn from_content(
        at: RemoteRef,
        node: NodeId,
        parent: NodeId,
        kind: NodeKind,
        content: &NodeContent,
        hash: Option<ContentHash>,
    ) -> MirrorRow {
        MirrorRow {
            file_id: at.file_id,
            version: at.version,
            node,
            parent,
            name: content.name.clone(),
            kind,
            file: hash
                .filter(|_| kind == NodeKind::File)
                .map(|hash| MirrorFile {
                    hash,
                    size: content.size.unwrap_or(0),
                    mtime_ms: content.mtime,
                    executable: content.x,
                }),
            content_extra: content.carried_json(kind),
            token: None,
            changed_at: None,
            writable: false,
        }
    }

    /// The node's content as this row has it, under `name`, with the keys sync carries along.
    pub fn content(&self, name: &str) -> NodeContent {
        let mut content = match &self.file {
            Some(f) => NodeContent {
                mtime: f.mtime_ms,
                size: Some(f.size),
                x: f.executable,
                ..NodeContent::folder(name)
            },
            None => NodeContent::folder(name),
        };
        content.unknown = self.carried_keys();
        content
    }

    /// The content keys this client carries without acting on them, to write back unchanged.
    pub fn carried_keys(&self) -> Keys {
        self.content_extra
            .as_deref()
            .map(keys_from_str)
            .unwrap_or_default()
    }

    /// The creation time the node carries, Unix ms.
    pub fn created_ms(&self) -> Option<i64> {
        NodeContent::created_ms_in(&self.carried_keys())
    }

    pub fn remote_ref(&self) -> RemoteRef {
        RemoteRef {
            file_id: self.file_id,
            version: self.version,
        }
    }

    /// This file to write at `version` (the one a plan saw), with its token.
    pub fn target_at(&self, version: VersionTag) -> Target {
        Target {
            at: RemoteRef {
                file_id: self.file_id,
                version,
            },
            token: self.token.clone(),
        }
    }

    /// This file to write at the version this row has.
    pub fn target(&self) -> Target {
        self.target_at(self.version)
    }

    /// The node state, if complete (files need their [`MirrorFile`]).
    pub fn state(&self) -> Option<NodeState> {
        let content = match (self.kind, &self.file) {
            (NodeKind::Folder, _) => None,
            (NodeKind::File, Some(f)) => Some(FileContent {
                hash: f.hash,
                size: f.size,
                // No date reads as 0 (node schema).
                mtime_ms: f.mtime_ms.unwrap_or(0),
                executable: f.executable,
            }),
            (NodeKind::File, None) => return None,
        };
        Some(NodeState {
            parent: self.parent,
            name: self.name.clone(),
            kind: self.kind,
            content,
            tags: self.tags(),
        })
    }

    /// The tags, from the content keys.
    pub fn tags(&self) -> Tags {
        self.content_extra
            .as_deref()
            .map(tags_in_keys)
            .unwrap_or_default()
    }
}

/// The tables, seen through one open transaction, for one folder: the account's tables (the
/// mirror, Recently deleted, the account's kv) are shared, the others hold this folder's rows.
/// It only reads: [`crate::StateDb::read`] and [`crate::Reader`] hand one out, and a write
/// transaction ([`Store`]) reads through one.
#[derive(Debug)]
pub struct ReadTx<'a> {
    conn: &'a Connection,
    /// A read's: the connection's count of base files, if it keeps one.
    files: Option<&'a crate::FileCount>,
    /// A write's: whether it wrote a base row of the folder (its count is read again).
    base_written: std::cell::Cell<bool>,
    /// `folders.id`, which `$F` in the SQL stands for.
    folder: i64,
    /// [`ReadTx::folders`], read once per transaction (a change through this store forgets it).
    folders: std::cell::RefCell<Option<std::rc::Rc<[FolderRow]>>>,
    /// How this folder sees the drive, once known.
    coords: std::cell::Cell<Option<Coords>>,
    /// `fan_out`: the folder whose part of the drive a drive node is in, for the
    /// nodes walked through in this transaction (not those whose place isn't known).
    places: std::cell::RefCell<HashMap<NodeId, Place>>,
    /// The folders `fan_out` marked a node dirty in.
    touched: std::cell::RefCell<std::collections::BTreeSet<i64>>,
    /// Recording an answer to a write of this store's folder's own run
    /// ([`AccountTx::answered_in_run`]): its marks in this folder are its own.
    own_run: std::cell::Cell<bool>,
    /// The ids of local folders by path, and their paths by id, found in this transaction
    /// ([`ReadTx::local_id_at`], [`ReadTx::folder_path`]); any local write but
    /// [`FolderTx::put_local`] forgets them.
    local_ids: std::cell::RefCell<HashMap<String, i64>>,
    local_paths: std::cell::RefCell<HashMap<i64, RelPath>>,
    /// [`ReadTx::prep`]: each SQL text with this store's folder put in.
    sqls: std::cell::RefCell<HashMap<Box<str>, Box<str>>>,
    /// The last [`Recorded::seq`] given in this transaction, once read; written back when it
    /// commits ([`Store::finish`]) if one was given.
    removed_seq: std::cell::Cell<Option<(u64, bool)>>,
    /// Whether the store has no row it can't read ([`ReadTx::unreadable_nodes`]), once read: a
    /// feed page's rows then clear none (mostly so).
    no_unreadable: std::cell::Cell<Option<bool>>,
    /// Whether the DB is of another identity's drive ([`ReadTx::shared`]), once read.
    shared: std::cell::Cell<Option<bool>>,
    /// [`ReadTx::lacking`], once worked out; a write to the picture forgets it.
    lacking: std::cell::RefCell<Option<std::rc::Rc<[i64]>>>,
}

/// A folder this account syncs here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderRow {
    pub id: i64,
    /// The drive's node the folder holds: the drive's root for the main folder.
    pub top: NodeId,
    /// What it is; `None`: a kind a newer client wrote, which this one doesn't sync.
    pub kind: Option<FolderKind>,
    pub path: String,
    pub marker: String,
}

/// What a folder of the account is (sync semantics §12), as stored with it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FolderKind {
    /// The main folder: the drive's root.
    Main,
    /// A role folder (Documents and the others): its fixed folder at the drive's top.
    Role,
    /// This computer's Desktop: its own folder in Desktops.
    Desktop,
}

impl FolderKind {
    pub(crate) fn code(self) -> i64 {
        match self {
            FolderKind::Main => 0,
            FolderKind::Role => 1,
            FolderKind::Desktop => 2,
        }
    }

    pub(crate) fn from_code(code: i64) -> Option<FolderKind> {
        match code {
            0 => Some(FolderKind::Main),
            1 => Some(FolderKind::Role),
            2 => Some(FolderKind::Desktop),
            _ => None,
        }
    }
}

const BASE_SELECT: &str = "SELECT n.uuid, p.uuid, b.name, b.kind, b.hash, b.size, b.mtime_ms, \
     b.executable, b.remote_file_id, b.version_tag, b.content_state, b.local_name, b.local_hash, \
     b.tags FROM base b JOIN nodes n ON n.id = b.id AND b.folder = $F \
     JOIN nodes p ON p.id = b.parent";
/// A folder's base files, counted. Every column it names is in the index `base_parent`, so it
/// reads that alone (`the_base_file_count_reads_the_index_alone`).
const BASE_FILE_COUNT: &str = "SELECT COUNT(*) FROM base WHERE folder = $F AND kind = 0";
/// A removed row has no `changed_at` of its own: its removal is its last write.
const REMOVED_SELECT: &str = "SELECT file_id, version_tag, node, parent, kind, name, hash, size, \
     mtime_ms, executable, content_extra, token, NULL, 0, removed_at, seq FROM removed";
const MIRROR_SELECT: &str = "SELECT m.file_id, m.version_tag, n.uuid, p.uuid, m.kind, m.name, \
     m.hash, m.size, m.mtime_ms, m.executable, m.content_extra, m.token, m.changed_at, \
     m.writable \
     FROM remote m JOIN nodes n ON n.id = m.id JOIN nodes p ON p.id = m.parent";
/// The columns [`RawLocal`] reads, from `local l JOIN nodes n`.
const LOCAL_COLS: &str = "l.id, n.uuid, l.kind, l.size, l.mtime_ns, l.ctime_ns, l.volume, \
     l.file_id, l.file_id_hi, l.executable, l.hash, l.parent, l.name, l.tags, l.send_hash";
/// Columns in [`LOCAL_COLS`].
const LOCAL_COL_COUNT: usize = 15;
/// Where a drive node is, for `fan_out`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// In this folder's part of the drive.
    Folder(i64),
    /// In a part no folder here holds (the drive's top with no main folder here).
    Unheld,
}
/// The parent of a mirror node, by UUID.
const MIRROR_PARENT: &str = "SELECT p.uuid FROM remote m JOIN nodes p ON p.id = m.parent WHERE m.id = (SELECT id FROM nodes WHERE uuid = ?1)";
/// Deeper than any real tree (Windows' 32k-character paths hold about 16k levels); reaching it
/// means a broken parent chain.
pub const MAX_DEPTH: usize = 16_384;
const LOCAL_FROM: &str = "FROM local l JOIN nodes n ON n.id = l.id AND l.folder = $F";
/// A node's integer id, by UUID.
const ID_OF: &str = "(SELECT id FROM nodes WHERE uuid = ?1)";

/// A write transaction ([`crate::StateDb::write`]): it reads as a [`ReadTx`], and writes through
/// the view of the tables' owner: [`Store::folder`] for this folder's tables (base, local,
/// dirty, the write-ahead records, its settings and what it synced), [`Store::account`] for the
/// account's (the drive's picture, its settings, its folders and the nodes they share).
#[derive(Debug)]
pub struct Store<'a> {
    tx: ReadTx<'a>,
}

impl<'a> Store<'a> {
    pub(crate) fn new(conn: &'a Connection, folder: i64) -> Self {
        Store {
            tx: ReadTx::new(conn, folder, None),
        }
    }

    /// Writes to this folder's tables.
    pub fn folder(&self) -> FolderTx<'_> {
        FolderTx(&self.tx)
    }

    /// Writes to the account's tables.
    pub fn account(&self) -> AccountTx<'_> {
        AccountTx(&self.tx)
    }
}

impl<'a> std::ops::Deref for Store<'a> {
    type Target = ReadTx<'a>;

    fn deref(&self) -> &ReadTx<'a> {
        &self.tx
    }
}

/// A write transaction's view of this folder's tables ([`Store::folder`]): it reads as a
/// [`ReadTx`] and writes base, local, dirty, the write-ahead records (parked, forks, placing),
/// the folder's settings and what it synced (giving a node its integer id where it has none).
/// On the account's handle (no folder) its writes fail.
#[derive(Debug, Clone, Copy)]
pub struct FolderTx<'a>(&'a ReadTx<'a>);

/// A write transaction's view of the account's tables ([`Store::account`]): it reads as a
/// [`ReadTx`] and writes the drive's picture (the mirror, Recently deleted, the files deleted for
/// good and their tombstones), the account's settings, its folders and the nodes they share. A
/// change of the picture marks its node dirty in every folder it concerns (`fan_out`), a node
/// made again leaves its folders' bases the tags and the executable bit its new file has
/// (`made_again`), and the
/// purge sets any folder's settings; rows are written in the handle's coordinates (a role
/// folder's top is its root).
#[derive(Debug, Clone, Copy)]
pub struct AccountTx<'a>(&'a ReadTx<'a>);

impl<'a> std::ops::Deref for FolderTx<'a> {
    type Target = ReadTx<'a>;

    fn deref(&self) -> &ReadTx<'a> {
        self.0
    }
}

impl<'a> std::ops::Deref for AccountTx<'a> {
    type Target = ReadTx<'a>;

    fn deref(&self) -> &ReadTx<'a> {
        self.0
    }
}

impl<'a> ReadTx<'a> {
    pub(crate) fn new(
        conn: &'a Connection,
        folder: i64,
        files: Option<&'a crate::FileCount>,
    ) -> Self {
        ReadTx {
            conn,
            files,
            base_written: Default::default(),
            folder,
            folders: Default::default(),
            coords: Default::default(),
            places: Default::default(),
            touched: Default::default(),
            own_run: Default::default(),
            local_ids: Default::default(),
            local_paths: Default::default(),
            removed_seq: std::cell::Cell::new(None),
            no_unreadable: std::cell::Cell::new(None),
            shared: std::cell::Cell::new(None),
            lacking: Default::default(),
            sqls: Default::default(),
        }
    }

    /// `sql` prepared through the statement cache, `$F` standing for this store's folder.
    fn prep(&self, sql: &str) -> rusqlite::Result<rusqlite::CachedStatement<'a>> {
        if !sql.contains("$F") {
            return self.conn.prepare_cached(sql);
        }
        let mut sqls = self.sqls.borrow_mut();
        if let Some(text) = sqls.get(sql) {
            return self.conn.prepare_cached(text);
        }
        let text = sql.replace("$F", &self.folder.to_string());
        let stmt = self.conn.prepare_cached(&text);
        sqls.insert(sql.into(), text.into());
        stmt
    }

    // ---- statement helpers (all through the statement cache) ----

    /// The row a one-parameter query finds, if any.
    fn one<T>(
        &self,
        sql: &str,
        param: impl rusqlite::ToSql,
        decode: fn(&Row<'_>) -> Result<T>,
    ) -> Result<Option<T>> {
        self.prep(sql)?
            .query_row([param], |r| Ok(decode(r)))
            .optional()?
            .transpose()
    }

    fn many<T>(
        &self,
        sql: &str,
        params: impl rusqlite::Params,
        decode: fn(&Row<'_>) -> Result<T>,
    ) -> Result<Vec<T>> {
        let mut stmt = self.prep(sql)?;
        let rows = stmt.query_map(params, |r| Ok(decode(r)))?;
        rows.map(|r| r?).collect()
    }

    /// Runs a one-parameter statement; whether it changed a row.
    fn change(&self, sql: &str, param: impl rusqlite::ToSql) -> Result<bool> {
        Ok(self.prep(sql)?.execute([param])? > 0)
    }

    fn count(&self, sql: &str) -> Result<u64> {
        let n: i64 = self.prep(sql)?.query_row([], |r| r.get(0))?;
        Ok(n as u64)
    }

    /// Two counts in one row, as [`ReadTx::count`], with the SQL's `params`.
    fn count2(&self, sql: &str, params: impl rusqlite::Params) -> Result<(u64, u64)> {
        Ok(self.prep(sql)?.query_row(params, |r| {
            Ok((r.get::<_, i64>(0)? as u64, r.get::<_, i64>(1)? as u64))
        })?)
    }
}

fn base_row(r: &Row<'_>) -> Result<BaseRow> {
    let kind = codec::kind_from(r.get(3)?)?;
    let content = match kind {
        NodeKind::Folder => None,
        NodeKind::File => {
            let hash: Vec<u8> = r
                .get::<_, Option<Vec<u8>>>(4)?
                .ok_or_else(|| StateError::Corrupt("file without hash".into()))?;
            Some(FileContent {
                hash: codec::hash_from(&hash)?,
                size: r.get::<_, Option<i64>>(5)?.unwrap_or(0) as u64,
                mtime_ms: r.get::<_, Option<i64>>(6)?.unwrap_or(0),
                executable: r.get(7)?,
            })
        }
    };
    Ok(BaseRow {
        node: codec::node(&r.get::<_, Vec<u8>>(0)?)?,
        state: NodeState {
            parent: codec::node(&r.get::<_, Vec<u8>>(1)?)?,
            name: r.get(2)?,
            kind,
            content,
            tags: r
                .get::<_, Option<String>>(13)?
                .as_deref()
                .map(tags_from_str)
                .unwrap_or_default(),
        },
        remote: RemoteRef {
            file_id: codec::remote_file(&r.get::<_, Vec<u8>>(8)?)?,
            version: codec::version(&r.get::<_, Vec<u8>>(9)?)?,
        },
        content_state: codec::content_state_from(r.get(10)?)?,
        local_name: r.get(11)?,
        local_hash: r
            .get::<_, Option<Vec<u8>>>(12)?
            .as_deref()
            .map(codec::hash_from)
            .transpose()?,
    })
}

fn removed_row(r: &Row<'_>) -> Result<RemovedRow> {
    Ok(RemovedRow {
        row: mirror_row(r)?,
        removed_at: r.get(14)?,
    })
}

fn recorded_row(r: &Row<'_>) -> Result<Recorded> {
    Ok(Recorded {
        removed: removed_row(r)?,
        seq: r.get::<_, i64>(15)? as u64,
    })
}

fn mirror_row(r: &Row<'_>) -> Result<MirrorRow> {
    let kind = codec::kind_from(r.get(4)?)?;
    let file = match kind {
        NodeKind::Folder => None,
        NodeKind::File => Some(MirrorFile {
            hash: codec::hash_from(&r.get::<_, Vec<u8>>(6)?)?,
            size: r.get::<_, Option<i64>>(7)?.unwrap_or(0) as u64,
            // An earlier version of this client stored a missing one as 0, which reads the same.
            mtime_ms: r.get::<_, Option<i64>>(8)?.filter(|&ms| ms != 0),
            executable: r.get(9)?,
        }),
    };
    Ok(MirrorRow {
        file_id: codec::remote_file(&r.get::<_, Vec<u8>>(0)?)?,
        version: codec::version(&r.get::<_, Vec<u8>>(1)?)?,
        node: codec::node(&r.get::<_, Vec<u8>>(2)?)?,
        parent: codec::node(&r.get::<_, Vec<u8>>(3)?)?,
        name: r.get(5)?,
        kind,
        file,
        content_extra: r.get(10)?,
        token: r
            .get::<_, Option<Vec<u8>>>(11)?
            .map(|b| FileToken(b.into())),
        changed_at: r.get(12)?,
        writable: r.get(13)?,
    })
}
