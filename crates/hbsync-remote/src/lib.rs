//! The remote side: one trait for a sync drive, modeled on Homebase (node schema v1).
//!
//! The trait is blocking on purpose. Transfers run on a bounded worker pool, the deterministic
//! simulator needs no async runtime, and the Homebase adapter can still use async HTTP
//! internally.
//!
//! Implementations: `fake::FakeServer` / `fake::FakeRemote` (in memory, Homebase semantics;
//! feature `testkit`, with the `contract` every remote passes; `FakeRemote::member` reads what
//! the fake's owner shares, the contract's read-only subset, and one that is `writing` changes
//! what is shared for editing, the contract's editing subset) and the Homebase drive
//! (`hbsync-homebase`).

use std::collections::HashSet;
use std::io::{Read, Write};

pub use hbsync_types::ErrorClass;
use hbsync_types::schema::NodeContent;
use hbsync_types::{
    ContentHash, Doomed, FileContent, FileToken, HashAlgorithm, NodeId, NodeKind, NodeState,
    RemoteFileId, RemoteRef, Target, VersionTag, Written,
};

#[cfg(feature = "testkit")]
pub mod contract;
#[cfg(feature = "testkit")]
pub mod fake;

/// The cursor at the end of the feed, read on from `from` (`None`: the beginning) in slim pages.
pub fn feed_end(remote: &dyn Remote, from: Option<&str>) -> Result<String, RemoteError> {
    let mut page = remote.change_refs(from, 1000)?;
    while page.has_more {
        page = remote.change_refs(Some(&page.cursor), 1000)?;
    }
    Ok(page.cursor)
}

/// One file header as the change feed or a header read returns it.
#[derive(Debug, Clone, PartialEq)]
pub struct RemoteHeader {
    pub file_id: RemoteFileId,
    pub version: VersionTag,
    /// `GroupId`: kept on tombstones.
    pub parent: NodeId,
    /// From `FileType`: kept on tombstones.
    pub kind: NodeKind,
    pub body: RemoteBody,
    /// A live node in Recently deleted (`archivalStatus` 2 on Homebase): it went there at
    /// [`RemoteHeader::changed_at`], the server's time of the write that removed it (nobody
    /// writes to a removed node), if the remote said.
    pub removed: bool,
    /// When this version was written, Unix ms, the server's time (Homebase's
    /// `versionUpdated`, odin-core PR #2143): a share of the file given or withdrawn since
    /// keeps the version and this with it (it moves the file's `updated`, which isn't read;
    /// homebase-api-notes, "Shared with you"). What decides whether a node in a removed folder
    /// went with it (node schema, Recently deleted), and, for a tombstone, when it may be
    /// deleted hard. A share withdrawn ([`RemoteHeader::is_unshared`]) has no version: the
    /// withdrawal's time. `None` where the remote doesn't say.
    pub changed_at: Option<i64>,
    /// The file's [`FileToken`], where the remote has one (a tombstone has none).
    pub token: Option<FileToken>,
    /// When what another identity shares stops being shared with this one, Unix ms by the
    /// remote's clock: the end of the share it is read through, the latest where there are
    /// several, `None` where one of them has no end (or on an identity's own drive). The
    /// remote writes nothing as it passes: the file's place in the feed stays, a read of it
    /// is refused from then on, and the feed read from its beginning shows it as a share
    /// withdrawn ([`RemoteHeader::is_unshared`]; homebase-api-notes, "Shared with you").
    pub expires: Option<i64>,
    /// Whether this identity may change the node, on another identity's drive: a share it
    /// reads it through gives it `Write` (the sharer chose "Edit"), which a folder's also
    /// takes to add to it. Told per node: one share can hold both kinds. `false` on an
    /// identity's own drive (nothing there asks), on a tombstone, and where no share says
    /// so. A share changed from one to the other keeps the node's version, and moves its
    /// place in the feed, as a share given or withdrawn does.
    pub writable: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub enum RemoteBody {
    /// A node, in the tree or, with [`RemoteHeader::removed`], in Recently deleted.
    Live {
        /// `UniqueId`.
        node: NodeId,
        content: NodeContent,
        /// Every file has one; folders have none.
        payload: Option<PayloadInfo>,
    },
    /// A tombstone: `UniqueId`, content and payloads are gone.
    Deleted,
}

/// What the header says about the `sync_data` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PayloadInfo {
    /// The content hash. Every file has one: a row without it isn't a node.
    pub hash: ContentHash,
    /// Stored size: padded on Homebase, where payloads are encrypted; the plaintext size on
    /// the fake.
    pub bytes: u64,
}

impl RemoteHeader {
    /// When it went to Recently deleted, if it is there and the remote said when.
    pub fn removed_at(&self) -> Option<i64> {
        self.changed_at.filter(|_| self.removed)
    }

    /// This file at this version.
    pub fn at(&self) -> RemoteRef {
        RemoteRef {
            file_id: self.file_id,
            version: self.version,
        }
    }

    pub fn node(&self) -> Option<NodeId> {
        match &self.body {
            RemoteBody::Live { node, .. } => Some(*node),
            RemoteBody::Deleted => None,
        }
    }

    pub fn is_deleted(&self) -> bool {
        matches!(self.body, RemoteBody::Deleted)
    }

    /// A tombstone without a version, but with a time: a file someone else shares, no longer
    /// shared with this identity (withdrawn, expired), not deleted; a share again brings it
    /// back at its version. Its ref's [`ChangeRef::is_unshared`], so the two agree. A
    /// file the sharer deletes for good is never this: its share rows go with it, so it is
    /// just gone from the member's feed, its header not found, and no notification names it
    /// to the member; only a full re-read finds it gone (homebase-api-notes, "Shared with you").
    pub fn is_unshared(&self) -> bool {
        ChangeRef::of(self).is_unshared()
    }

    /// The node state, if the header is in the tree (and, for a file, has its payload).
    pub fn state(&self) -> Option<NodeState> {
        let RemoteBody::Live {
            content, payload, ..
        } = &self.body
        else {
            return None;
        };
        if self.removed {
            return None;
        }
        let state = match self.kind {
            NodeKind::Folder => NodeState::folder(self.parent, content.name.clone()),
            NodeKind::File => {
                let payload = payload.as_ref()?;
                NodeState::file(
                    self.parent,
                    content.name.clone(),
                    FileContent {
                        hash: payload.hash,
                        size: content.size.unwrap_or(payload.bytes),
                        mtime_ms: content.mtime.unwrap_or(0),
                        executable: content.x,
                    },
                )
            }
        };
        Some(NodeState {
            tags: content.tags(),
            ..state
        })
    }
}

/// One page of the change feed, oldest change first.
#[derive(Debug, Clone, PartialEq)]
pub struct ChangesPage {
    pub entries: Vec<RemoteHeader>,
    /// Opaque; persist it after the page is applied.
    pub cursor: String,
    pub has_more: bool,
    /// Rows left out because they can't be read as nodes (one that doesn't decrypt, a newer
    /// writer's), each with what of it could be read and why.
    pub skipped: Vec<Skipped>,
    /// The remote's clock when it answered, Unix ms (Homebase's `queryTime`): the times of
    /// [`RemoteHeader`] are this clock's.
    pub server_time: i64,
    /// The nodes among `entries` that others added to this drive, where the remote owes
    /// them something once ([`Remote::others_added`]): none from most.
    pub theirs: Vec<NodeId>,
}

/// A feed row a remote couldn't read as a node ([`ChangesPage::skipped`]): what of it it could
/// read, and why it isn't one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Skipped {
    /// The file at the version the row has, if they read; `None` for a row that isn't a sync
    /// node's at all (its file type another app's).
    pub at: Option<RemoteRef>,
    /// Its `uniqueId` and `groupId`, if they read.
    pub node: Option<NodeId>,
    pub parent: Option<NodeId>,
    /// Until when the file is shared with this identity, where the row says
    /// ([`RemoteHeader::expires`]): a row that doesn't read as a node ends all the same.
    pub expires: Option<i64>,
    pub why: String,
}

impl Skipped {
    /// A row nothing of which is used: only why.
    pub fn why(why: impl Into<String>) -> Skipped {
        Skipped {
            at: None,
            node: None,
            parent: None,
            expires: None,
            why: why.into(),
        }
    }
}

/// One row of the change feed as a slim page carries it: which version of which file changed,
/// without the header (Homebase's minimal `query-batch`, odin-core #1967).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ChangeRef {
    pub file_id: RemoteFileId,
    pub version: VersionTag,
    /// A tombstone; without [`ChangeRef::changed_at`], a delete for good that left none (a
    /// hard delete, as a notification names it).
    pub deleted: bool,
    /// As in [`RemoteHeader`]; `None` for a tombstone.
    pub parent: Option<NodeId>,
    /// As in [`RemoteHeader`].
    pub removed: bool,
    /// As in [`RemoteHeader`].
    pub changed_at: Option<i64>,
}

impl ChangeRef {
    /// As [`RemoteHeader::removed_at`].
    pub fn removed_at(&self) -> Option<i64> {
        self.changed_at.filter(|_| self.removed)
    }

    /// As [`RemoteHeader::is_unshared`]: a tombstone without a version, but with a time. A
    /// delete for good's ref (a notification's, [`ChangeRef::tombstone`]) has none, and its
    /// version may be nil too (the notification told none): it is a delete, not this.
    pub fn is_unshared(&self) -> bool {
        self.deleted && self.version.0.is_nil() && self.changed_at.is_some()
    }

    pub fn of(header: &RemoteHeader) -> ChangeRef {
        ChangeRef {
            file_id: header.file_id,
            version: header.version,
            deleted: header.is_deleted(),
            parent: (!header.is_deleted()).then_some(header.parent),
            removed: header.removed,
            changed_at: header.changed_at,
        }
    }

    /// The same file deleted for good: what a hard delete leaves (only the ref of what it was).
    pub fn tombstone(self) -> ChangeRef {
        ChangeRef {
            deleted: true,
            parent: None,
            removed: false,
            changed_at: None,
            ..self
        }
    }

    pub fn at(&self) -> RemoteRef {
        RemoteRef {
            file_id: self.file_id,
            version: self.version,
        }
    }
}

/// One page of the change feed in [`ChangeRef`]s: the same rows and cursor as
/// [`Remote::changes`] gives for the same cursor and limit.
#[derive(Debug, Clone, PartialEq)]
pub struct RefsPage {
    pub refs: Vec<ChangeRef>,
    pub cursor: String,
    pub has_more: bool,
    /// As in [`ChangesPage`].
    pub server_time: i64,
    /// Rows that couldn't be read slim: the page is read whole, which says what they are.
    pub unread: usize,
}

impl RefsPage {
    /// A whole page as refs: for a remote that has only whole pages (a test double).
    pub fn of(page: &ChangesPage) -> RefsPage {
        RefsPage {
            // A row it couldn't read is a change too (its version, as a minimal row has it).
            refs: page
                .entries
                .iter()
                .map(ChangeRef::of)
                .chain(page.skipped.iter().filter_map(|r| {
                    let at = r.at?;
                    Some(ChangeRef {
                        file_id: at.file_id,
                        version: at.version,
                        deleted: false,
                        parent: r.parent,
                        removed: false,
                        changed_at: None,
                    })
                }))
                .collect(),
            cursor: page.cursor.clone(),
            has_more: page.has_more,
            server_time: page.server_time,
            unread: 0,
        }
    }
}

/// A node's header as a client writes it, on create and on every update. Homebase replaces
/// the whole header on update, so an update sends all of it again, node id and kind included.
#[derive(Debug, Clone, PartialEq)]
pub struct NodeMeta {
    pub node: NodeId,
    pub parent: NodeId,
    pub kind: NodeKind,
    pub content: NodeContent,
    /// In Recently deleted (`archivalStatus` 2): the server stamps when.
    pub removed: bool,
}

/// Payload bytes to upload, with the hash they must have, or hashed as they are sent.
pub struct Upload<'a> {
    pub hash: Planned<'a>,
    pub size: u64,
    /// Read once, by the remote that sends it.
    pub reader: &'a mut dyn Read,
    /// Paces the bytes sent (a bandwidth cap).
    pub pace: Option<&'a dyn Pace>,
}

/// The content hash an upload is planned with.
#[derive(Clone, Copy)]
pub enum Planned<'a> {
    /// The bytes must hash to it: other bytes are refused, nothing stored
    /// ([`RemoteError::HashMismatch`]).
    Known(ContentHash),
    /// A new file hashed as it is sent (sync semantics §3, Hash on send), with `algorithm`: the
    /// hash of the bytes sent is the content hash, given back in the answer
    /// ([`Written::content`](hbsync_types::Written::content)). `unchanged` says whether the
    /// source still is as it was when the send began: asked once all of it is read, it
    /// refuses the payload if not, nothing stored ([`RemoteError::HashMismatch`]).
    OnSend {
        algorithm: HashAlgorithm,
        unchanged: &'a (dyn Fn() -> bool + Sync),
    },
}

impl Planned<'_> {
    /// The hash the bytes are known to have before they are sent (`None`: hashed on send).
    pub fn known(&self) -> Option<ContentHash> {
        match self {
            Planned::Known(h) => Some(*h),
            Planned::OnSend { .. } => None,
        }
    }

    pub fn algorithm(&self) -> HashAlgorithm {
        match self {
            Planned::Known(h) => h.algorithm,
            Planned::OnSend { algorithm, .. } => *algorithm,
        }
    }

    /// Whether bytes that hash to `sent` may be stored: the planned hash, or, hashed on send,
    /// from a source that didn't change.
    pub fn takes(&self, sent: ContentHash) -> bool {
        match self {
            Planned::Known(h) => *h == sent,
            Planned::OnSend { unchanged, .. } => !sent.is_on_send() && unchanged(),
        }
    }
}

impl std::fmt::Debug for Planned<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Planned::Known(h) => write!(f, "Known({h:?})"),
            Planned::OnSend { algorithm, .. } => write!(f, "OnSend({algorithm})"),
        }
    }
}

/// A bandwidth cap: blocks until `bytes` more may go.
pub trait Pace: Sync {
    fn take(&self, bytes: usize);
}

/// `inner`, paced by `pace` as it is read: what a remote sends.
pub struct Paced<'a, R> {
    pub inner: R,
    pub pace: Option<&'a dyn Pace>,
}

impl<R> std::fmt::Debug for Paced<'_, R> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Paced")
            .field("paced", &self.pace.is_some())
            .finish_non_exhaustive()
    }
}

impl<R: Read> Read for Paced<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        // Small slices keep the pacing smooth.
        let max = buf.len().min(64 * 1024);
        let n = self.inner.read(&mut buf[..max])?;
        if let Some(pace) = self.pace {
            pace.take(n);
        }
        Ok(n)
    }
}

impl std::fmt::Debug for Upload<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Upload")
            .field("hash", &self.hash)
            .field("size", &self.size)
            .finish()
    }
}

/// Why the identity refused this computer ([`RemoteError::Denied`]): logging in again sets
/// the credentials or the private drive's key right, a new token a sharer's refusal of one, the
/// owner's approval a missing permission; a drive without a write-only key ([`Refusal::NoKey`])
/// may need more than a login.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Refusal {
    /// The credentials or the drive (401, 403): revoked, say.
    Credentials,
    /// The drive is private, and this login holds no key that opens it; or, reading what
    /// others share, the drive has no write-only key that opens (a drive made before them, a
    /// grant without its copy, or a drive that isn't private: sharers seal only to private
    /// ones).
    NoKey,
    /// Another identity's server refused the token it made for this one, to read what they
    /// share: a new token lifts it, not a login (it may refuse that too: no longer connected).
    Token,
    /// The app lacks a permission only the owner gives, an approval in their Homebase (reading
    /// what others share, say): logging in again doesn't give it.
    Permission,
}

impl Refusal {
    /// Whether logging in again is the way out: this login's credentials, or its want of the
    /// drive's key. Not another identity's refusal of its token, nor the owner's approval.
    pub fn login_lifts(self) -> bool {
        matches!(self, Refusal::Credentials | Refusal::NoKey)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum RemoteError {
    /// A live file with this node id exists (Homebase 4105): a retried create already landed.
    #[error("a node with this id already exists")]
    AlreadyExists,
    /// The identity refused the credentials or the drive (401/403): stop syncing until the
    /// user re-authorizes (a sharer's refused token, [`Refusal::Token`]: until a new token; a
    /// missing permission, [`Refusal::Permission`]: until the owner approves; a drive without a
    /// write-only key, [`Refusal::NoKey`]: until the drive has one); retrying changes nothing.
    #[error("access denied: {0}")]
    Denied(String, Refusal),
    /// The file changed since the given version (Homebase 4160).
    #[error("version mismatch")]
    VersionMismatch,
    #[error("not found")]
    NotFound,
    /// The file is a tombstone: deleted for good, leaving a trace (Homebase 4002,
    /// `cannotUpdateNonActiveFile`, to a write). Gone, as a read of its header would say: no need
    /// to read it.
    #[error("deleted for good")]
    Deleted,
    /// A payload range past its end (HTTP 416): the file changed since its header was read.
    /// Read the header again, then retry; it says nothing about the file being gone.
    #[error("range not satisfiable: {0}")]
    StaleRange(String),
    /// The bytes don't match the declared hash: the source changed since it was hashed, or
    /// the server received other bytes (Homebase 4175, 4178).
    #[error("payload hash mismatch")]
    HashMismatch,
    /// Hash incomplete or malformed (Homebase 4176).
    #[error("invalid payload hash")]
    InvalidHash,
    /// The drive requires hashes (Homebase 4177).
    #[error("payload hash required")]
    HashRequired,
    /// Network trouble, timeouts, 5xx: retry with backoff.
    #[error("transient: {0}")]
    Transient(String),
    /// The server is busy or paused, and said when to ask again (429, 503 and the like, with
    /// `Retry-After`).
    #[error("asked to come back in {}s: {why}", retry_after.as_secs())]
    Later {
        why: String,
        retry_after: std::time::Duration,
    },
    /// Someone else has to act before this is answered, and it is asked again after
    /// `retry_after`: who and what, in words for the user (`why`: another identity's device
    /// that hasn't opened what they share yet, their review of a connection, a connection
    /// that isn't there). No failure, and not a server that is busy ([`RemoteError::Later`]).
    #[error("{why}")]
    Waiting {
        why: String,
        retry_after: std::time::Duration,
    },
    /// A write to another identity's drive is on its way there: this identity's server took
    /// it and theirs hasn't yet (a member's write goes through its own server). No failure,
    /// and this one write's alone: it is asked again after `retry_after` (asked again as it
    /// was, it is answered from what was sent, nothing sent twice), and everything else of
    /// the drive goes on meanwhile. Whose server is waited for, in words for the user
    /// (`why`). Not [`RemoteError::Waiting`], which is the whole share's.
    #[error("{why}")]
    OnItsWay {
        why: String,
        retry_after: std::time::Duration,
    },
    /// Reading the local upload source or writing the download sink failed.
    #[error(transparent)]
    Io(#[from] std::io::Error),
    /// The identity is out of storage (HTTP 507): nothing more goes up until there is room
    /// (the server may say when to try again).
    #[error("out of storage: {why}")]
    Full {
        why: String,
        retry_after: Option<std::time::Duration>,
    },
    /// A write to what another identity shares with this one, refused: read-only here, by
    /// what the share says or by their server (whose word the share's rows can lag behind:
    /// sync semantics §13). In words for the user. Retrying changes nothing: the item is to
    /// count as read-only from here on.
    #[error("fatal: {0}")]
    ReadOnly(String),
    /// A new file sent to what another identity shares, where the share's rows say this
    /// identity adds, refused by their server with no node of its id there for this identity
    /// to read: as a write the share doesn't give, or as one their server won't take as it
    /// is. It tells no more: the folder may be read-only after all, or the id one their drive
    /// holds where this identity doesn't read it, which it takes for a change of that file
    /// (sync semantics §13). Under another id it may be taken. In words for the user:
    /// [`RemoteError::ReadOnly`]'s for the first, what their server said for the second.
    #[error("fatal: {0}")]
    NewRefused(String),
    /// Anything that won't get better by retrying (auth, bad request).
    #[error("fatal: {0}")]
    Fatal(String),
}

/// What a write of many files answered, file by file ([`Remote::delete`],
/// [`Remote::delete_for_good`], [`Remote::set_removed`]).
#[derive(Debug)]
pub struct Answers<T> {
    /// The drive's answer for each of the first files asked, in order (all of them unless
    /// `stopped`): [`RemoteError::VersionMismatch`] for one written since (left as it is),
    /// [`RemoteError::NotFound`] for one not there, [`RemoteError::Deleted`] for a tombstone
    /// (where the remote tells them apart).
    pub answers: Vec<Result<T>>,
    /// The error of the request that stopped it after those: the files left weren't answered,
    /// and weren't written.
    pub stopped: Option<RemoteError>,
}

/// Files a batch write takes per request (Homebase's `soft-delete-batch`, `hard-delete-batch`,
/// `update-archival-status-batch`: odin-core `FileVersionTagBatchV2.MaxFiles`).
pub const BATCH_FILES: usize = 1000;

/// What a delete answered: for each file deleted, its tombstone's time (Unix ms, the server's,
/// as the feed shows it), if the remote said.
pub type Deletes = Answers<Option<i64>>;

/// What a delete for good answered.
pub type ForGood = Answers<()>;

impl<T> Default for Answers<T> {
    fn default() -> Self {
        Answers {
            answers: Vec::new(),
            stopped: None,
        }
    }
}

impl<T> Answers<T> {
    /// Every file answered.
    pub fn all(answers: Vec<Result<T>>) -> Self {
        Answers {
            answers,
            stopped: None,
        }
    }

    /// Stopped by `e` before any file was answered (the call's own error, as callers that take
    /// what was answered before it see it).
    pub fn stopped(e: RemoteError) -> Self {
        Answers {
            answers: Vec::new(),
            stopped: Some(e),
        }
    }

    /// An answer for each of `asked` files, in order, and what stopped the call, if anything
    /// did: a file it left unanswered fails as it did (it may have been written: an answer
    /// lost). A call that answered fewer without saying why counts as stopped.
    pub fn padded(self, asked: usize) -> (Vec<Result<T>>, Option<RemoteError>) {
        let Answers {
            mut answers,
            stopped,
        } = self;
        let stopped = stopped.or_else(|| {
            (answers.len() < asked)
                // An answer that can't be matched to the files asked: not a refusal of them.
                .then(|| RemoteError::Transient("the drive didn't answer every file".into()))
        });
        if let Some(e) = &stopped {
            answers.resize_with(asked.max(answers.len()), || Err(e.again()));
        }
        (answers, stopped)
    }

    /// The answers, if every file was answered; else what stopped it.
    pub fn into_answers(self) -> Result<Vec<Result<T>>> {
        match self.stopped {
            Some(e) => Err(e),
            None => Ok(self.answers),
        }
    }

    /// The answer for the one file asked: the call's error, else that file's.
    pub fn single(self) -> Result<T> {
        let answers = self.into_answers()?;
        let count = answers.len();
        match <[_; 1]>::try_from(answers) {
            Ok([answer]) => answer,
            Err(_) => Err(RemoteError::Fatal(format!("{count} answers for one file"))),
        }
    }

    /// `files` sent `size` at a time ([`BATCH_FILES`] a request on Homebase): each one's
    /// answer. A request that fails after earlier ones went keeps their answers and stops
    /// there: the files left weren't answered (nor written). One that fails first is the whole
    /// call's error.
    pub fn in_batches<F>(
        files: &[F],
        size: usize,
        mut send: impl FnMut(&[F]) -> Result<Vec<Result<T>>>,
    ) -> Result<Self> {
        let mut done = Answers::default();
        for batch in files.chunks(size) {
            match send(batch) {
                Ok(answers) => done.answers.extend(answers),
                Err(e) if done.answers.is_empty() => return Err(e),
                Err(e) => {
                    done.stopped = Some(e);
                    break;
                }
            }
        }
        Ok(done)
    }
}

impl RemoteError {
    /// The refusal of a write to what `sharer` shares with this identity: read-only here.
    pub fn read_only(sharer: impl std::fmt::Display) -> RemoteError {
        RemoteError::ReadOnly(format!("what {sharer} shares with you is read-only here"))
    }

    /// [`RemoteError::read_only`] as their server's answer to a new file it was sent.
    pub fn new_refused(sharer: impl std::fmt::Display) -> RemoteError {
        match Self::read_only(sharer) {
            RemoteError::ReadOnly(why) => RemoteError::NewRefused(why),
            other => other,
        }
    }

    /// What it means ([`ErrorClass`]).
    pub fn class(&self) -> ErrorClass {
        match self {
            RemoteError::Transient(_) => ErrorClass::Transient,
            // (Asked again when it says, as a busy server is.)
            RemoteError::Later { .. }
            | RemoteError::Waiting { .. }
            | RemoteError::OnItsWay { .. } => ErrorClass::RateLimited,
            RemoteError::Denied(..) => ErrorClass::Denied,
            RemoteError::Full { .. } => ErrorClass::Full,
            // The remote moved on, or rejected the bytes (changed mid-upload), or the file grew
            // shorter than its header said (a read past its end).
            RemoteError::AlreadyExists
            | RemoteError::VersionMismatch
            | RemoteError::StaleRange(_)
            | RemoteError::HashMismatch => ErrorClass::Stale,
            RemoteError::NotFound | RemoteError::Deleted => ErrorClass::Gone,
            // The drive won't take it as it is: retrying the same won't help.
            RemoteError::Fatal(_)
            | RemoteError::ReadOnly(_)
            | RemoteError::NewRefused(_)
            | RemoteError::InvalidHash
            | RemoteError::HashRequired => ErrorClass::Refused,
            // The local source or sink failed.
            RemoteError::Io(e) => ErrorClass::of_io(e),
        }
    }

    /// Why the identity refused this computer, if it did.
    pub fn refusal(&self) -> Option<Refusal> {
        match self {
            RemoteError::Denied(_, refusal) => Some(*refusal),
            _ => None,
        }
    }

    /// Who is waited for and for what ([`RemoteError::Waiting`]), in words for the user.
    pub fn waiting(&self) -> Option<&str> {
        match self {
            RemoteError::Waiting { why, .. } => Some(why),
            _ => None,
        }
    }

    /// Whether it is [`ErrorClass::Transient`].
    pub fn is_transient(&self) -> bool {
        self.class() == ErrorClass::Transient
    }

    /// When the server said to ask again (`Retry-After`).
    pub fn retry_after(&self) -> Option<std::time::Duration> {
        match self {
            RemoteError::Later { retry_after, .. }
            | RemoteError::Waiting { retry_after, .. }
            | RemoteError::OnItsWay { retry_after, .. } => Some(*retry_after),
            RemoteError::Full { retry_after, .. } => *retry_after,
            _ => None,
        }
    }

    /// The same error once more, for another file of a request it ended.
    pub fn again(&self) -> RemoteError {
        match self {
            RemoteError::AlreadyExists => RemoteError::AlreadyExists,
            RemoteError::Denied(why, refusal) => RemoteError::Denied(why.clone(), *refusal),
            RemoteError::VersionMismatch => RemoteError::VersionMismatch,
            RemoteError::NotFound => RemoteError::NotFound,
            RemoteError::Deleted => RemoteError::Deleted,
            RemoteError::StaleRange(why) => RemoteError::StaleRange(why.clone()),
            RemoteError::HashMismatch => RemoteError::HashMismatch,
            RemoteError::InvalidHash => RemoteError::InvalidHash,
            RemoteError::HashRequired => RemoteError::HashRequired,
            RemoteError::Transient(why) => RemoteError::Transient(why.clone()),
            RemoteError::Io(e) => RemoteError::Io(std::io::Error::new(e.kind(), e.to_string())),
            RemoteError::Later { why, retry_after } => RemoteError::Later {
                why: why.clone(),
                retry_after: *retry_after,
            },
            RemoteError::Waiting { why, retry_after } => RemoteError::Waiting {
                why: why.clone(),
                retry_after: *retry_after,
            },
            RemoteError::OnItsWay { why, retry_after } => RemoteError::OnItsWay {
                why: why.clone(),
                retry_after: *retry_after,
            },
            RemoteError::Full { why, retry_after } => RemoteError::Full {
                why: why.clone(),
                retry_after: *retry_after,
            },
            RemoteError::ReadOnly(why) => RemoteError::ReadOnly(why.clone()),
            RemoteError::NewRefused(why) => RemoteError::NewRefused(why.clone()),
            RemoteError::Fatal(why) => RemoteError::Fatal(why.clone()),
        }
    }
}

pub type Result<T, E = RemoteError> = std::result::Result<T, E>;

/// What [`Remote::holding`] counts in a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Holds<'a> {
    /// A live file: not deleted, not removed.
    Live,
    /// Any file not deleted, live or removed (in Recently deleted), but these, each at its
    /// version: one written since counts. A tombstone doesn't count.
    AnyBut(&'a HashSet<RemoteRef>),
}

impl Holds<'_> {
    /// Whether a file not deleted counts: `at` its file and version, `removed` whether it is.
    pub fn counts(&self, at: RemoteRef, removed: bool) -> bool {
        match self {
            Holds::Live => !removed,
            Holds::AnyBut(but) => !but.contains(&at),
        }
    }
}

/// A sync drive.
pub trait Remote: Send + Sync {
    /// Up to `limit` changes after `cursor` (`None` = from the beginning), oldest first.
    /// Includes tombstones.
    fn changes(&self, cursor: Option<&str>, limit: usize) -> Result<ChangesPage>;

    /// The same page as [`Remote::changes`], each row only as a [`ChangeRef`]: what the feed
    /// compares with what it has before reading a page whole (`hbsync_engine::feed::pull`). A
    /// row the remote can't read as a node is in it too (unknown: the page is read whole and
    /// skips it).
    fn change_refs(&self, cursor: Option<&str>, limit: usize) -> Result<RefsPage>;

    /// The time of the last change a cursor of [`Remote::changes`] stands after, Unix ms by the
    /// remote's clock, if the cursor says: how long ago the feed was last read to its end.
    fn cursor_time(&self, cursor: &str) -> Option<i64>;

    /// The current header of a file, live or deleted.
    fn header(&self, file_id: RemoteFileId) -> Result<RemoteHeader>;

    /// Which of `folders` hold a file of the kind `holds` names, whatever it is: also one this
    /// client can't read as a node, which isn't in its mirror. Asked before folders are deleted
    /// for good, and after the purge removed live folders; a file written in the last
    /// [`Remote::hold_back`] may be missing.
    fn holding(&self, folders: &[NodeId], holds: Holds<'_>) -> Result<HashSet<NodeId>>;

    /// How long after a write the remote's queries may still leave it out (Homebase's feed
    /// holds back its last second): a delete that relies on a query asks it that long after
    /// the moment it must see up to.
    fn hold_back(&self) -> std::time::Duration {
        std::time::Duration::ZERO
    }

    /// The engine is about to take `nodes` into its mirror: of a page's
    /// [`ChangesPage::theirs`], the ones that aren't in it yet (new on the drive, or back from
    /// Recently deleted). A remote that owes
    /// what others added something does it now (Homebase: the shares of its folder's other
    /// circles, which only a device of the drive's owner can give). Once per node, then: a
    /// later change of it doesn't come here again. An error is the pull's: the page isn't
    /// taken in, and is read again.
    fn others_added(&self, nodes: &[NodeId]) -> Result<()> {
        let _ = nodes;
        Ok(())
    }

    /// Whether this is another identity's drive, read as a member of what they share: its feed
    /// lists only what is shared with this identity, so a file may come without its folder, and
    /// a tombstone without a version says a share was withdrawn, not that the file is gone
    /// ([`RemoteHeader::is_unshared`]).
    fn shared(&self) -> bool {
        false
    }

    /// Whether what changes here is sent to this drive at present. The account's own: always.
    /// Another identity's ([`Remote::shared`]): only where this client writes to what they
    /// share for editing and may (Homebase: the app holds the permission to send to other
    /// identities); a folder synced from one that says no is read-only as a whole, as every
    /// write would be refused. `asked`: the user asked for a sync just now (they may have
    /// given the permission a moment ago), so a no from before is asked again. Cheap: a
    /// remote asks its server only where its last answer was no, and then only now and then.
    fn writes(&self, _asked: bool) -> Result<bool> {
        Ok(!self.shared())
    }

    /// Creates a node. Fails with [`RemoteError::AlreadyExists`] if a live file already has
    /// this node id (a retry of a create that landed). Returns the file as written, with the
    /// token its header will give for this version.
    fn create(&self, node: &NodeMeta, payload: Option<Upload<'_>>) -> Result<Written>;

    /// Rewrites the header (parent, content and removal; node id and kind stay what they are)
    /// and, with a payload, replaces the bytes, if the file is still at `target`'s version. Its
    /// token, if known, saves reading the file first. Returns the file as written, as
    /// [`Remote::create`] does.
    fn update(
        &self,
        target: &Target,
        meta: &NodeMeta,
        payload: Option<Upload<'_>>,
    ) -> Result<Written>;

    /// [`Remote::update`] by a caller that knows the folder the node is in on the drive
    /// (`from`: its parent before this write): a move where `meta.parent` is another. A
    /// remote whose shares are each file's own makes the moved node's, and those of what
    /// is in it, what the folder it goes into shares (sync semantics §13, "What the owner's
    /// computer adds"): the others write the header, as [`Remote::update`] does.
    fn update_from(
        &self,
        target: &Target,
        meta: &NodeMeta,
        payload: Option<Upload<'_>>,
        from: NodeId,
    ) -> Result<Written> {
        let _ = from;
        self.update(target, meta, payload)
    }

    /// Deletes (tombstones) files, each only if still at its version (a [`Doomed`] file: one
    /// recorded in Recently deleted or as a tombstone): each stays in the feed as
    /// a tombstone, which is how a device learns of the delete. What the drive answered for
    /// each, in order ([`Deletes`]): a file already a tombstone (a retry, another device's
    /// delete) answers as deleted, its version not looked at, with its tombstone's own time. An
    /// outer error stopped it before any file was answered.
    fn delete(&self, files: &[Doomed]) -> Result<Deletes>;

    /// Deletes files for good, leaving nothing in the feed (Homebase's hard delete), live ones
    /// and tombstones, each only if still at its version (a [`Doomed`] file): what the drive answered for each
    /// ([`ForGood`]). An outer error stopped it before any file was answered.
    fn delete_for_good(&self, files: &[Doomed]) -> Result<ForGood>;

    /// Moves files to Recently deleted (`removed`), or back, each only if still at its version,
    /// leaving the rest of its header as it is: what the drive answered for each, in order, the
    /// file as written (its token kept) with the server's time of the write. A file already so
    /// is left as it is, its version and time too. An outer error stopped it before any file
    /// was answered.
    fn set_removed(&self, files: &[Target], removed: bool) -> Result<Answers<Written>>;

    /// Streams the payload (or `start..end` of it) into `sink`. Returns the bytes written: fewer
    /// than asked when the range runs past the payload's end. A tombstone's is
    /// [`RemoteError::Deleted`], whoever reads it; a file not on the drive is not found.
    fn read(
        &self,
        file_id: RemoteFileId,
        range: Option<std::ops::Range<u64>>,
        sink: &mut dyn Write,
    ) -> Result<u64>;
}

/// A shared remote: the engine owns one handle, the caller keeps another (to read what the
/// implementation reports beyond the trait).
impl<T: Remote + ?Sized> Remote for std::sync::Arc<T> {
    fn changes(&self, cursor: Option<&str>, limit: usize) -> Result<ChangesPage> {
        (**self).changes(cursor, limit)
    }

    fn change_refs(&self, cursor: Option<&str>, limit: usize) -> Result<RefsPage> {
        (**self).change_refs(cursor, limit)
    }

    fn cursor_time(&self, cursor: &str) -> Option<i64> {
        (**self).cursor_time(cursor)
    }

    fn header(&self, file_id: RemoteFileId) -> Result<RemoteHeader> {
        (**self).header(file_id)
    }

    fn holding(&self, folders: &[NodeId], holds: Holds<'_>) -> Result<HashSet<NodeId>> {
        (**self).holding(folders, holds)
    }

    fn hold_back(&self) -> std::time::Duration {
        (**self).hold_back()
    }

    fn others_added(&self, nodes: &[NodeId]) -> Result<()> {
        (**self).others_added(nodes)
    }

    fn shared(&self) -> bool {
        (**self).shared()
    }

    fn writes(&self, asked: bool) -> Result<bool> {
        (**self).writes(asked)
    }

    fn create(&self, node: &NodeMeta, payload: Option<Upload<'_>>) -> Result<Written> {
        (**self).create(node, payload)
    }

    fn update(
        &self,
        target: &Target,
        meta: &NodeMeta,
        payload: Option<Upload<'_>>,
    ) -> Result<Written> {
        (**self).update(target, meta, payload)
    }

    fn update_from(
        &self,
        target: &Target,
        meta: &NodeMeta,
        payload: Option<Upload<'_>>,
        from: NodeId,
    ) -> Result<Written> {
        (**self).update_from(target, meta, payload, from)
    }

    fn delete(&self, files: &[Doomed]) -> Result<Deletes> {
        (**self).delete(files)
    }

    fn delete_for_good(&self, files: &[Doomed]) -> Result<ForGood> {
        (**self).delete_for_good(files)
    }

    fn set_removed(&self, files: &[Target], removed: bool) -> Result<Answers<Written>> {
        (**self).set_removed(files, removed)
    }

    fn read(
        &self,
        file_id: RemoteFileId,
        range: Option<std::ops::Range<u64>>,
        sink: &mut dyn Write,
    ) -> Result<u64> {
        (**self).read(file_id, range, sink)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbsync_types::Uuid;

    /// A notification's ref of a file deleted for good (no version told, no time) is a delete,
    /// not a share withdrawn; the withdrawn share's tombstone, with its time, is.
    #[test]
    fn a_hard_delete_is_not_unshared() {
        let unshared = ChangeRef {
            file_id: RemoteFileId(Uuid::from_u128(1)),
            version: VersionTag(Uuid::nil()),
            deleted: true,
            parent: None,
            removed: false,
            changed_at: Some(1_000),
        };
        assert!(unshared.is_unshared());
        let hard_deleted = ChangeRef {
            changed_at: None,
            ..unshared
        };
        assert!(!hard_deleted.is_unshared());
        assert!(!unshared.tombstone().is_unshared());
    }
}
