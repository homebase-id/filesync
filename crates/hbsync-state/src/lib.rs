//! The state DB: everything the client knows between runs about one account, in one SQLite
//! file, for every folder it syncs on this device.
//!
//! - **nodes**: one small integer id per node; every other table is keyed by it.
//! - **folders**: the folders synced here, each holding a part of the drive.
//! - **remote**: the client's copy of the drive's live nodes; **removed**: Recently deleted.
//! - Per folder:
//!   - **base**: the last state both sides agreed on, per node (the three-way merge's ancestor).
//!   - **local**: what the last observation saw on disk, as a tree of (parent, name) rows.
//!   - **dirty**: nodes whose local or remote side changed and still need reconciling. Written
//!     in the same transaction as the change, so a crash never loses one.
//!   - **parked**, **forks**, **placing**: write-ahead records of the executor's temporary
//!     renames, conflict copies and downloads.
//!   - **folder_kv**: the folder's cursors and settings; **kv** has the account's.
//!
//! Every access runs inside a transaction ([`StateDb::read`], [`StateDb::write`]); a write
//! closure that returns an error rolls everything back. What only reads while others write
//! (answers, checks) uses a [`Reader`], which can't write.
//!
//! **Durability.** A commit reaches the disk soon, not at once: an OS crash or a power cut can
//! lose the last ones, in order, never one in the middle. A durable commit
//! ([`StateDb::write_durable`], [`StateDb::flush`]) is on the disk when it returns, with every
//! commit before it. What the client does on disk is ordered against that here, for every
//! connection of the process to the DB file:
//! - the folders whose entries changed ([`StateDb::changed`], [`StateDb::emptied`]) are synced
//!   before any commit is made durable, so a durable commit never holds a change the disk lost;
//! - a place emptied since the last durable commit is made durable before something else is
//!   put there ([`StateDb::filling`]), so a power cut can't leave the DB holding the old item
//!   where the new one is;
//! - SQLite checkpoints (which put every commit on the disk) only after those folders are synced
//!   too: once the log holds [`CHECKPOINT_PAGES`], not by itself or as a connection closes;
//! - a process starts as if its commits weren't durable: one that died may have left some.
//!
//! What isn't ordered: the system writing the log out on its own, between syncs. A power cut
//! may then keep a commit whose change on disk it lost (rare: file systems mostly write their
//! journal of folder changes first); the scan finds the item where it is, as a local change.
//!
//! Losing the commits since the last durable one is then like a crash just after it, with what
//! was done on disk since still there: the executor's write-ahead records and the scan's rules
//! (sync semantics §8a) take it from there.

mod codec;
mod coords;
pub mod keys;
mod migrations;
mod reader;
mod store;

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use hbsync_platform::RelPath;
use hbsync_types::ErrorClass;
use rusqlite::{Connection, TransactionBehavior};

pub use coords::Coords;
pub use reader::Reader;
#[cfg(feature = "testkit")]
pub use store::put_desktops;
pub use store::{
    AccountTx, Answer, Answered, BaseRow, DirtyCursor, FolderKind, FolderRow, FolderTx,
    GoneSuspect, Known, Left, LocalRow, MAX_DEPTH, Mark, MirrorFile, MirrorRow, Placing,
    PlannedBase, ReadTx, Recorded, Refused, RemovedRow, Store,
};

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error(transparent)]
    Sqlite(#[from] rusqlite::Error),
    #[error("state DB is corrupt: {0}")]
    Corrupt(String),
    #[error("state DB schema version {found} is newer than this client ({supported})")]
    TooNew { found: u32, supported: u32 },
    /// From before 0.7: not upgraded, set aside instead ([`StateError::unusable`]).
    #[error("state DB schema version {found} is from a version before 0.7 and isn't upgraded")]
    TooOld { found: u32 },
    /// The file itself is bad: a page or its schema ([`StateDb::check_file`]).
    #[error("state DB file is damaged: {0}")]
    Damaged(String),
    /// Older than this client's, and a [`Reader`] can't bring it up to date: a writer does
    /// (the daemon of this version as it starts).
    #[error(
        "state DB schema version {found} is older than this client's ({supported}): it is brought up to date when this version's daemon starts (restart a running one)"
    )]
    Behind { found: u32, supported: u32 },
    #[error("conflict: {0}")]
    Conflict(String),
}

impl StateError {
    /// What it means ([`ErrorClass`]).
    pub fn class(&self) -> ErrorClass {
        use rusqlite::ErrorCode as Code;
        match self {
            StateError::Sqlite(rusqlite::Error::SqliteFailure(e, _)) => match e.code {
                Code::DatabaseBusy | Code::DatabaseLocked => ErrorClass::StateBusy,
                // The disk: may pass (room made, a volume back).
                Code::DiskFull => ErrorClass::LocalFull,
                Code::SystemIoFailure | Code::CannotOpen => ErrorClass::LocalFault,
                Code::PermissionDenied | Code::ReadOnly => ErrorClass::LocalDenied,
                // The DB itself: the user's to set right.
                Code::DatabaseCorrupt | Code::NotADatabase => ErrorClass::NeedsUser,
                _ => ErrorClass::Bug,
            },
            StateError::Sqlite(_) | StateError::Conflict(_) => ErrorClass::Bug,
            StateError::Corrupt(_)
            | StateError::TooNew { .. }
            | StateError::TooOld { .. }
            | StateError::Damaged(_)
            | StateError::Behind { .. } => ErrorClass::NeedsUser,
        }
    }

    /// Why the DB file it came from can't be used at all, as opening it (and
    /// [`StateDb::check_file`]) found: too old to upgrade, or not a database, or damaged. Such
    /// a file is set aside and the account starts over. `None` for anything else, the file
    /// likely fine: a newer version's (a downgrade), busy or locked, an I/O error, the disk
    /// full, access denied, a folder missing, a read-only file system.
    pub fn unusable(&self) -> Option<Unusable> {
        use rusqlite::ErrorCode as Code;
        match self {
            StateError::TooOld { .. } => Some(Unusable::TooOld),
            StateError::Damaged(_) => Some(Unusable::Corrupt),
            StateError::Sqlite(rusqlite::Error::SqliteFailure(e, _))
                if matches!(e.code, Code::DatabaseCorrupt | Code::NotADatabase) =>
            {
                Some(Unusable::Corrupt)
            }
            _ => None,
        }
    }
}

/// The error of a page `quick_check` couldn't read (`found`, its answer), other than the page
/// being damaged: SQLite tells those in its answer as `error code=N` (or `error code N`).
fn unread_page(found: &str) -> Option<i32> {
    found.match_indices("error code").find_map(|(at, _)| {
        let rest = found[at + "error code".len()..].trim_start_matches(['=', ' ']);
        let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
        let code: i32 = digits.parse().ok()?;
        // SQLITE_CORRUPT, in any of its extended forms: damage.
        (code & 0xff != 11).then_some(code)
    })
}

/// Why a state DB file can't be used at all ([`StateError::unusable`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unusable {
    /// From before 0.7, which this version doesn't upgrade.
    TooOld,
    /// Not a database, or damaged: a page, or a table, column, index or trigger missing.
    Corrupt,
    /// Of a drive that isn't the one on the identity now: it was deleted and made again
    /// ([`crate::keys::DRIVE_MADE`]).
    OtherDrive,
}

impl Unusable {
    /// Every reason, as a DB set aside for it is named ([`Unusable::name`]).
    pub const ALL: [Unusable; 3] = [Unusable::TooOld, Unusable::Corrupt, Unusable::OtherDrive];

    /// Its name in the name of a file set aside for it.
    pub fn name(self) -> &'static str {
        match self {
            Unusable::TooOld => "too-old",
            Unusable::Corrupt => "corrupt",
            Unusable::OtherDrive => "other-drive",
        }
    }
}

pub type Result<T, E = StateError> = std::result::Result<T, E>;

/// How long a connection waits for another one's write.
const BUSY_TIMEOUT: Duration = Duration::from_secs(120);

/// Puts the DB in WAL mode. Switching a new DB needs it to itself, and SQLite answers busy at
/// once instead of waiting: tried again while another connection is creating it.
fn wal(conn: &Connection) -> Result<()> {
    let until = Instant::now() + BUSY_TIMEOUT;
    loop {
        match conn.pragma_update(None, "journal_mode", "WAL") {
            Err(rusqlite::Error::SqliteFailure(e, _))
                if e.code == rusqlite::ErrorCode::DatabaseBusy && Instant::now() < until =>
            {
                std::thread::sleep(Duration::from_millis(10));
            }
            done => return Ok(done?),
        }
    }
}

/// An open state DB, seen as one of its folders.
#[derive(Debug)]
pub struct StateDb {
    conn: Connection,
    folder: i64,
    /// `None` in memory.
    path: Option<PathBuf>,
    /// Shared by every connection of this process to the same file.
    shared: Arc<Shared>,
    /// Places on disk emptied through this connection (by [`place_key`]) since its last commit
    /// that wrote, and those it committed since its last durable commit. Its own: another
    /// connection's durable commit can't vouch for a commit still to come here.
    emptied: Emptied,
    /// The folders writes through this connection marked a node dirty in
    /// ([`StateDb::take_touched`]).
    touched: std::collections::BTreeSet<i64>,
    /// The folders moved on disk through this connection, their rows with them, not read
    /// since ([`StateDb::moved`]).
    moved: Vec<RelPath>,
    /// Its count of its folder's base files ([`ReadTx::base_file_count`]).
    files: FileCount,
    #[cfg(feature = "testkit")]
    hook: Option<testkit::Hook>,
}

/// A connection's count of its folder's base files, as a read counted it, with the DB's
/// `data_version` then ([`ReadTx::base_file_count`]): right while no other connection
/// committed since and this one wrote no base row (then forgotten). Kept in memory, not on
/// disk: a row kept by triggers cost a page in the log per file synced.
#[derive(Debug, Default)]
pub(crate) struct FileCount(std::cell::Cell<Option<(u64, u64)>>);

impl FileCount {
    /// The count, if it was read at `version`.
    pub(crate) fn at(&self, version: u64) -> Option<u64> {
        self.0.get().filter(|&(v, _)| v == version).map(|(_, n)| n)
    }

    pub(crate) fn keep(&self, version: u64, n: u64) {
        self.0.set(Some((version, n)));
    }

    pub(crate) fn forget(&self) {
        self.0.set(None);
    }
}

/// The DB file at `path` as one key, whatever the spelling.
fn file_key(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

/// What every connection of this process to one DB file shares.
#[derive(Debug, Default)]
struct Shared {
    /// Writes take turns here instead of in SQLite's busy wait (which stays for other
    /// processes).
    gate: Mutex<Gate>,
    /// Durable commits and checkpoints take turns here: they sync the folders changed before
    /// they take the gate, so plain writes don't wait for that.
    durable: Mutex<()>,
    /// A connection being set up writes here (the log's mode, bringing the schema up to date):
    /// not at the gate, which a commit in progress may be the one opening it under.
    setting_up: Mutex<()>,
}

impl Shared {
    /// The turn of a durable commit and the gate, once every folder changed so far is synced:
    /// before anything that puts commits on the disk. The folders are synced before the gate is
    /// taken (taking turns with other durable commits instead), so plain writes don't wait for
    /// that.
    fn folders_synced(&self) -> (MutexGuard<'_, ()>, MutexGuard<'_, Gate>) {
        let turn = lock(&self.durable);
        let dirs = std::mem::take(&mut lock(&self.gate).dirs);
        hbsync_platform::ops::sync_dirs(dirs);
        let mut gate = lock(&self.gate);
        // Those changed meanwhile, if any.
        hbsync_platform::ops::sync_dirs(std::mem::take(&mut gate.dirs));
        (turn, gate)
    }
}

/// What a DB file's next durable commit waits for (see the crate's docs on durability).
#[derive(Debug, Default)]
struct Gate {
    /// A commit since the last durable one may not be on the disk yet.
    unsynced: bool,
    /// Folders whose entries changed since the last durable commit or checkpoint.
    dirs: HashSet<PathBuf>,
    /// The log's size at which the next checkpoint is tried, past [`CHECKPOINT_PAGES`] while a
    /// reader keeps the last one from emptying it.
    checkpoint_at: i32,
}

/// See [`StateDb::emptied`].
#[derive(Debug, Default)]
struct Emptied {
    /// Not recorded by a commit yet.
    fresh: HashSet<String>,
    /// Recorded, not durable yet.
    committed: HashSet<String>,
}

/// What a commit is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Durable,
    /// Durable, writing only to be one: it records no emptied place.
    Flush,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// A place on disk as [`StateDb::emptied`] knows it (any case).
fn place_key(path: &Path) -> String {
    hbsync_platform::name::name_key(&path.to_string_lossy())
}

/// The log's size (pages) at which it is copied into the DB file, 8 MB.
pub const CHECKPOINT_PAGES: i32 = 2000;

/// What the log's file is cut back to once it is copied (it keeps its largest size otherwise).
const LOG_LIMIT: i64 = 16 << 20;

thread_local! {
    /// The log's size after the last commit on this thread ([`wal_size`]).
    static WAL_PAGES: std::cell::Cell<i32> = const { std::cell::Cell::new(0) };
}

/// SQLite's log hook, called on the committing thread right after each commit.
fn wal_size(_: &mut rusqlite::hooks::Wal, pages: std::ffi::c_int) -> rusqlite::Result<()> {
    WAL_PAGES.set(pages);
    Ok(())
}

/// What the connections of this process to each DB file share, by [`file_key`].
static SHARED: LazyLock<Mutex<HashMap<PathBuf, Arc<Shared>>>> = LazyLock::new(Default::default);

/// What the connections of this process to the DB file `key` ([`file_key`]) share.
fn shared(key: Option<&Path>) -> Arc<Shared> {
    let Some(key) = key else {
        return Arc::default();
    };
    Arc::clone(lock(&SHARED).entry(key.to_path_buf()).or_insert_with(|| {
        // A process that used the file before may have died with commits not durable.
        let gate = Gate {
            unsynced: true,
            ..Gate::default()
        };
        Arc::new(Shared {
            gate: Mutex::new(gate),
            ..Shared::default()
        })
    }))
}

/// Holds every write to the DB files this process opened, until it ends: for a process about
/// to exit without waiting for its threads (the daemon, once its stop has waited long enough
/// for requests in flight). Waits for the writes in progress (an open transaction ends, a
/// durable commit or a checkpoint is done), makes every commit durable as a durable commit
/// would (the folders whose entries changed synced first, then the DB's log), then leaves every
/// later write, and opening a DB file, waiting for good. What a thread did on disk and hasn't
/// committed yet is found again at the next start, as after a crash. A write in progress isn't
/// cut short however long it takes (SQLite's wait for another process's, say).
pub fn hold_for_exit() {
    let (mut held, mut logs) = (HashSet::new(), Vec::new());
    loop {
        // Each file's locks without holding the list's: a thread that opens a DB file while it
        // writes another isn't waited for while it waits for the list.
        let files: Vec<(PathBuf, Arc<Shared>)> = lock(&SHARED)
            .iter()
            .filter(|(path, _)| !held.contains(*path))
            .map(|(path, shared)| (path.clone(), Arc::clone(shared)))
            .collect();
        for (path, shared) in files {
            // As a durable commit takes them: the folders changed synced first.
            let (turn, gate) = shared.folders_synced();
            if gate.unsynced {
                let mut log = path.clone().into_os_string();
                log.push("-wal");
                logs.push(PathBuf::from(log));
            }
            std::mem::forget(gate);
            std::mem::forget(turn);
            std::mem::forget(lock(&shared.setting_up));
            held.insert(path);
        }
        // Then the list's, unless a file was opened meanwhile.
        let files = lock(&SHARED);
        if files.keys().all(|path| held.contains(path)) {
            std::mem::forget(files);
            break;
        }
    }
    // A commit is durable once the log holding it is on the disk (`synchronous=FULL`), and the
    // log's entry in its folder (one made in this process SQLite never synced). Best effort:
    // none there holds nothing.
    let logs: Vec<&Path> = logs.iter().map(PathBuf::as_path).collect();
    hbsync_platform::ops::sync_files(&logs);
    hbsync_platform::ops::sync_dirs(
        logs.iter()
            .filter_map(|l| l.parent().map(Path::to_path_buf)),
    );
}

/// Watching commits, for tests that crash a client at one, and the picture's raw writes for
/// tests that set up a store ([`testkit::RawPicture`]) (feature `testkit`).
#[cfg(feature = "testkit")]
pub mod testkit {
    use super::*;
    use hbsync_types::{NodeId, RemoteFileId, RemoteRef};

    /// Called around each commit to a DB file, in its turn (no other connection of this process
    /// writes meanwhile).
    #[derive(Clone)]
    pub struct Hook(pub Arc<dyn Fn(Commit) + Send + Sync>);

    /// When a [`Hook`] is called.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Commit {
        Before,
        After,
        /// After a durable one ([`StateDb::write_durable`]).
        Durable,
    }

    impl std::fmt::Debug for Hook {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Hook")
        }
    }

    /// The picture's raw writes, which only this crate makes outside a test: a test sets up a
    /// store the named operations wouldn't leave (or leave only with more marked dirty). In
    /// scope, `s.account().put_mirror(..)` reads as in the crate.
    pub trait RawPicture {
        fn put_mirror(&self, row: &MirrorRow) -> Result<()>;
        fn delete_mirror(&self, file_id: RemoteFileId) -> Result<Option<MirrorRow>>;
        fn put_removed(&self, removed: &RemovedRow) -> Result<()>;
        fn delete_removed(&self, node: NodeId) -> Result<bool>;
        fn delete_removed_file(&self, file_id: RemoteFileId) -> Result<bool>;
        fn mark_file_gone(&self, file_id: RemoteFileId) -> Result<()>;
        fn mark_file_gone_at(&self, file_id: RemoteFileId, at: i64) -> Result<()>;
        fn put_tombstone(&self, tombstone: RemoteRef, at: i64) -> Result<()>;
    }

    impl RawPicture for AccountTx<'_> {
        fn put_mirror(&self, row: &MirrorRow) -> Result<()> {
            AccountTx::put_mirror(self, row)
        }
        fn delete_mirror(&self, file_id: RemoteFileId) -> Result<Option<MirrorRow>> {
            AccountTx::delete_mirror(self, file_id)
        }
        fn put_removed(&self, removed: &RemovedRow) -> Result<()> {
            AccountTx::put_removed(self, removed)
        }
        fn delete_removed(&self, node: NodeId) -> Result<bool> {
            AccountTx::delete_removed(self, node)
        }
        fn delete_removed_file(&self, file_id: RemoteFileId) -> Result<bool> {
            AccountTx::delete_removed_file(self, file_id)
        }
        fn mark_file_gone(&self, file_id: RemoteFileId) -> Result<()> {
            AccountTx::mark_file_gone(self, file_id)
        }
        fn mark_file_gone_at(&self, file_id: RemoteFileId, at: i64) -> Result<()> {
            AccountTx::mark_file_gone_at(self, file_id, at)
        }
        fn put_tombstone(&self, tombstone: RemoteRef, at: i64) -> Result<()> {
            AccountTx::put_tombstone(self, tombstone, at)
        }
    }

    static HOOKS: LazyLock<Mutex<HashMap<PathBuf, Hook>>> = LazyLock::new(Default::default);

    /// Connections opened from now on to the DB at `path` call `hook` around each commit (none
    /// with `None`).
    pub fn on_commit(path: &Path, hook: Option<Hook>) {
        let mut hooks = lock(&HOOKS);
        match hook {
            Some(hook) => hooks.insert(file_key(path), hook),
            None => hooks.remove(&file_key(path)),
        };
    }

    impl StateDb {
        /// Copies the DB as of its last commit to a new file at `to`.
        pub fn copy_to(&mut self, to: &Path) -> Result<()> {
            self.conn
                .execute("VACUUM INTO ?1", [to.to_string_lossy().as_ref()])?;
            Ok(())
        }

        /// Puts back every row of a copy made with [`StateDb::copy_to`], in one transaction:
        /// the DB as a power cut leaves it, its last commits lost. Every engine on the DB is to
        /// be started again after it.
        pub fn restore_from(&mut self, copy: &Path) -> Result<()> {
            let mut turn = lock(&self.shared.gate);
            // What the lost commits did on disk is still there; nothing waits any more.
            *turn = Gate::default();
            self.emptied = Emptied::default();
            // No cascades while tables are emptied one by one.
            self.conn.pragma_update(None, "foreign_keys", false)?;
            self.conn
                .execute("ATTACH ?1 AS copy", [copy.to_string_lossy().as_ref()])?;
            let restored = (|| -> Result<()> {
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                let tables: Vec<String> = tx
                    .prepare(
                        "SELECT name FROM main.sqlite_master WHERE type = 'table' \
                         AND (name NOT LIKE 'sqlite_%' OR name = 'sqlite_sequence')",
                    )?
                    .query_map([], |r| r.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                // Last, what the triggers of the others write to: `gone`.
                let (gone, others): (Vec<String>, Vec<String>) =
                    tables.into_iter().partition(|t| t == "gone");
                for t in others.into_iter().chain(gone) {
                    tx.execute_batch(&format!(
                        "DELETE FROM main.\"{t}\"; \
                         INSERT INTO main.\"{t}\" SELECT * FROM copy.\"{t}\";"
                    ))?;
                }
                Ok(tx.commit()?)
            })();
            self.conn.execute("DETACH copy", [])?;
            // The base too.
            self.files.forget();
            self.conn.pragma_update(None, "foreign_keys", true)?;
            restored
        }
    }

    /// Runs the test `name` of the running test binary in a process of its own, with `var` set
    /// to `value` (for a test that ends its process, as one holding its DBs for its exit
    /// does): an error unless it ran and passed.
    pub fn run_test_alone(name: &str, var: &str, value: &std::ffi::OsStr) -> std::io::Result<()> {
        let out = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", name, "--nocapture"])
            .env(var, value)
            .output()?;
        let said = String::from_utf8_lossy(&out.stdout);
        if out.status.success() && said.contains("running 1 test") {
            return Ok(());
        }
        let err = String::from_utf8_lossy(&out.stderr);
        Err(std::io::Error::other(format!("{name}: {said}{err}")))
    }

    /// The hook of the DB file `key` ([`file_key`]).
    pub(crate) fn hook(key: Option<&Path>) -> Option<Hook> {
        let hooks = lock(&HOOKS);
        hooks.get(key?).cloned()
    }
}

/// The folder a DB opened with [`StateDb::open`] sees: the first one, made on first use for the
/// drive's root.
pub const FIRST_FOLDER: i64 = 1;
/// What [`StateDb::open_account`] sees: no folder.
const NO_FOLDER: i64 = 0;

impl StateDb {
    /// Opens (or creates) the DB at `path`, brings its schema up to date, and sees its first
    /// folder (made for the drive's root if there is none).
    pub fn open(path: &Path) -> Result<Self> {
        Self::first(Self::setup(Connection::open(path)?, Some(path))?)
    }

    /// The DB at `path` as the account's: no folder made, none seen (a folder's rows can't be
    /// written through it).
    pub fn open_account(path: &Path) -> Result<Self> {
        let mut db = Self::setup(Connection::open(path)?, Some(path))?;
        db.folder = NO_FOLDER;
        Ok(db)
    }

    /// The DB at `path` seen as folder `folder` (one of its `folders`).
    pub fn open_folder(path: &Path, folder: i64) -> Result<Self> {
        let mut db = Self::setup(Connection::open(path)?, Some(path))?;
        db.folder = folder;
        if db.read(|s| s.this_folder())?.is_none() {
            return Err(StateError::Conflict(format!(
                "no folder {folder} in this DB"
            )));
        }
        Ok(db)
    }

    /// An in-memory DB, for tests: its first folder holds the drive's root.
    pub fn open_in_memory() -> Result<Self> {
        Self::first(Self::setup(Connection::open_in_memory()?, None)?)
    }

    fn first(mut db: StateDb) -> Result<Self> {
        db.write(|s| {
            if s.folders()?.is_empty() {
                s.account()
                    .add_folder(hbsync_types::NodeId::ROOT, FolderKind::Main, "", "")?;
            }
            Ok(())
        })?;
        Ok(db)
    }

    /// The folder this handle sees.
    pub fn folder(&self) -> i64 {
        self.folder
    }

    /// The DB's file (`None` in memory).
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    fn setup(mut conn: Connection, path: Option<&Path>) -> Result<Self> {
        let key = path.map(file_key);
        let shared = shared(key.as_deref());
        // None in progress when the process holds its DBs for its exit ([`hold_for_exit`]).
        let setting_up = lock(&shared.setting_up);
        // Start-up runs the local catch-up and the feed on two connections; a long scan
        // transaction must not make the other writer give up.
        conn.busy_timeout(BUSY_TIMEOUT)?;
        // WAL keeps readers off the writer's back. NORMAL syncs the WAL only at checkpoints,
        // which this crate makes, never SQLite (the crate's docs on durability): the log hook
        // takes the place of its own, and closing makes none. A commit costs ~0.03 ms this way,
        // 2 ms (NVMe) to 90 ms (a spinning disk) with each one synced.
        wal(&conn)?;
        conn.pragma_update(None, "synchronous", "NORMAL")?;
        conn.wal_hook(Some(wal_size))?;
        conn.pragma_update(None, "journal_size_limit", LOG_LIMIT)?;
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
        // A statement's plan never depends on the values bound to it (SQLite's "query planner
        // stability guarantee"). Without it SQLite marks a statement whose plan looked at a
        // bound value, and prepares it again (parses and plans it) at the next run after
        // another value is bound: from SQLite 3.54 the lookups by a node's id are marked so,
        // and every run of them was prepared again (half as much CPU again on the engine's
        // tests). Each statement here has one plan, whatever is bound.
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_ENABLE_QPSG,
            true,
        )?;
        // A sync on macOS stops at the drive's cache unless it is a full one.
        #[cfg(target_os = "macos")]
        conn.pragma_update(None, "fullfsync", true)?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        conn.pragma_update(None, "temp_store", "MEMORY")?;
        // Enough for every statement the store prepares, so hot lookups are never re-parsed.
        conn.set_prepared_statement_cache_capacity(128);
        migrations::apply(&mut conn)?;
        drop(setting_up);
        Ok(StateDb {
            conn,
            folder: FIRST_FOLDER,
            path: path.map(Path::to_path_buf),
            shared,
            emptied: Emptied::default(),
            moved: Vec::new(),
            touched: Default::default(),
            files: FileCount::default(),
            #[cfg(feature = "testkit")]
            hook: testkit::hook(key.as_deref()),
        })
    }

    /// Checks the DB file at `path` before a writer opens it, on a connection that only reads
    /// (its header, its log and its pages as they are: nothing is upgraded or written): its
    /// version is this client's or one it upgrades ([`StateError::TooOld`],
    /// [`StateError::TooNew`]), and every page reads as SQLite's `quick_check` expects
    /// ([`StateError::Damaged`]), and, at this version, its schema is whole
    /// ([`StateDb::check_schema`]). A page that can't be read now (an I/O error, memory) is
    /// SQLite's error, not damage. No file is fine. Whether its schema was checked too. For an account's start, not every open: it
    /// reads every page (~1 ms per 1,000 files synced; 0.3 s for a 226 MB DB of 300,000, its
    /// pages in the page cache).
    pub fn check_file(path: &Path) -> Result<bool> {
        if !path.exists() {
            return Ok(false);
        }
        let conn = reader::read_only(path)?;
        let version = migrations::user_version(&conn)?;
        migrations::check(version)?;
        let found: String = conn.query_row("PRAGMA quick_check(1)", [], |r| r.get(0))?;
        if found == "ok" {
            // One of this version is whole before anything is written to it (one brought up
            // to date is checked after: [`StateDb::check_schema`]).
            if version != migrations::VERSION {
                return Ok(false);
            }
            migrations::check_schema(&conn)?;
            return Ok(true);
        }
        Err(match unread_page(&found) {
            Some(code) => StateError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                Some(found),
            )),
            None => StateError::Damaged(found),
        })
    }

    /// Refuses ([`StateError::Damaged`]) the DB if it lacks a table, a column, an index or a
    /// trigger of this version's schema. One query on SQLite's own tables: for an account's
    /// start, after [`StateDb::check_file`] and the upgrade.
    pub fn check_schema(&self) -> Result<()> {
        migrations::check_schema(&self.conn)
    }

    /// Runs `f` in a read transaction (a consistent snapshot).
    pub fn read<T>(&mut self, f: impl FnOnce(&ReadTx<'_>) -> Result<T>) -> Result<T> {
        read_in(&mut self.conn, self.folder, Some(&self.files), f)
    }

    /// Runs `f` in a write transaction, committed only if `f` succeeds. The commit reaches the
    /// disk soon, not at once: an OS crash or a power cut can lose it (the crate's docs on
    /// durability).
    pub fn write<T>(&mut self, f: impl FnOnce(&Store<'_>) -> Result<T>) -> Result<T> {
        self.commit(Kind::Plain, f)
    }

    /// [`StateDb::write`], on the disk when it returns, with every commit before it.
    pub fn write_durable<T>(&mut self, f: impl FnOnce(&Store<'_>) -> Result<T>) -> Result<T> {
        self.commit(Kind::Durable, f)
    }

    /// Puts every commit so far on the disk (nothing to do when they are).
    pub fn flush(&mut self) -> Result<()> {
        if lock(&self.shared.gate).unsynced {
            // A commit syncs only when it writes something.
            self.commit(Kind::Flush, |s| s.account().count_flush())?;
        } else {
            self.emptied.committed.clear();
        }
        Ok(())
    }

    /// The item at `path` on disk just left it (moved away or deleted), which the next write
    /// through this connection records. Before something else is put there
    /// ([`StateDb::filling`]), that write is made durable.
    pub fn emptied(&mut self, path: &Path) {
        self.emptied.fresh.insert(place_key(path));
        self.changed(path);
    }

    /// The folder now at `to` was just moved there on disk by this connection's owner, its rows
    /// with it. What changed below it shortly before is told by its watcher under the path it
    /// had, where nothing is any more: the owner reads all of it again at its new place
    /// ([`StateDb::take_moved`]) before it plans from its rows.
    pub fn moved(&mut self, to: &RelPath) {
        self.moved.push(to.clone());
    }

    /// The folders moved since the last call ([`StateDb::moved`]).
    pub fn take_moved(&mut self) -> Vec<RelPath> {
        std::mem::take(&mut self.moved)
    }

    /// An entry at `path` on disk was just made, replaced or moved there: its folder is synced
    /// before any commit is made durable.
    pub fn changed(&self, path: &Path) {
        let folder = path.parent().unwrap_or(path).to_path_buf();
        lock(&self.shared.gate).dirs.insert(folder);
    }

    /// Before something is put at `path` on disk: if that place was emptied through this
    /// connection since its last durable commit, every commit is made durable first. Call
    /// [`StateDb::changed`] once it is there.
    pub fn filling(&mut self, path: &Path) -> Result<()> {
        // One emptied and not recorded yet can't be helped here: its record is still to come.
        if !self.emptied.committed.is_empty() && self.emptied.committed.contains(&place_key(path)) {
            self.commit(Kind::Flush, |s| s.account().count_flush())?;
        }
        Ok(())
    }

    /// Runs `f` once every folder changed so far is synced, with the gate held so that no
    /// commit comes in between ([`Shared::folders_synced`]).
    fn with_folders_synced<T>(&mut self, f: impl FnOnce(&mut Self, &mut Gate) -> T) -> T {
        let shared = Arc::clone(&self.shared);
        let (_turn, mut gate) = shared.folders_synced();
        f(self, &mut gate)
    }

    fn commit<T>(&mut self, kind: Kind, f: impl FnOnce(&Store<'_>) -> Result<T>) -> Result<T> {
        let (out, pages) = if kind == Kind::Plain {
            let shared = Arc::clone(&self.shared);
            let mut gate = lock(&shared.gate);
            self.commit_in(&mut gate, kind, f)?
        } else {
            self.with_folders_synced(|db, gate| db.commit_in(gate, kind, f))?
        };
        if pages >= CHECKPOINT_PAGES {
            // Copies the log into the DB file, which puts every commit on the disk. Best
            // effort: a reader in the way leaves the rest for a later try.
            self.with_folders_synced(|db, gate| {
                if pages >= gate.checkpoint_at {
                    let _ = db
                        .conn
                        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(()));
                    gate.checkpoint_at = pages + CHECKPOINT_PAGES;
                }
            });
        }
        Ok(out)
    }

    /// Commits `f` with the gate held. Returns its result and the log's size after it.
    fn commit_in<T>(
        &mut self,
        gate: &mut Gate,
        kind: Kind,
        f: impl FnOnce(&Store<'_>) -> Result<T>,
    ) -> Result<(T, i32)> {
        let durable = kind != Kind::Plain;
        if durable {
            self.conn.pragma_update(None, "synchronous", "FULL")?;
        }
        // A commit that writes nothing syncs nothing.
        let changes = self.conn.total_changes();
        // Unknown unless the commit writes to the log.
        WAL_PAGES.set(-1);
        let committed = (|| -> Result<_> {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let store = Store::new(&tx, self.folder);
            let out = f(&store)?;
            store.finish()?;
            let touched = store.take_touched();
            let base_written = store.base_written();
            #[cfg(feature = "testkit")]
            if let Some(hook) = &self.hook {
                (hook.0)(testkit::Commit::Before);
            }
            tx.commit()?;
            if base_written {
                self.files.forget();
            }
            Ok((out, touched))
        })();
        if durable {
            // Left on FULL if this fails: slower, never wrong.
            let _ = self.conn.pragma_update(None, "synchronous", "NORMAL");
        }
        let (out, touched) = committed?;
        if self.conn.total_changes() != changes {
            gate.unsynced = !durable;
            if kind != Kind::Flush {
                let fresh = std::mem::take(&mut self.emptied.fresh);
                self.emptied.committed.extend(fresh);
            }
        }
        if !gate.unsynced {
            self.emptied.committed.clear();
        }
        let pages = WAL_PAGES.get();
        if (0..CHECKPOINT_PAGES).contains(&pages) {
            // The log started over: a checkpoint emptied it.
            gate.checkpoint_at = CHECKPOINT_PAGES;
        }
        #[cfg(feature = "testkit")]
        if let Some(hook) = &self.hook {
            (hook.0)(if durable {
                testkit::Commit::Durable
            } else {
                testkit::Commit::After
            });
        }
        self.touched.extend(touched);
        Ok((out, pages))
    }

    /// The folders whose dirty sets the writes since the last call marked nodes in, from
    /// changes of the drive (`fan_out`): the engines to wake.
    pub fn take_touched(&mut self) -> std::collections::BTreeSet<i64> {
        std::mem::take(&mut self.touched)
    }

    /// Whether `other` is a connection to the same DB file.
    pub fn same_file(&self, other: &StateDb) -> bool {
        Arc::ptr_eq(&self.shared, &other.shared)
    }

    /// The schema version in use.
    pub fn schema_version(&self) -> Result<u32> {
        migrations::user_version(&self.conn)
    }
}

/// Runs `f` in a read transaction on `conn`, seeing folder `folder`.
fn read_in<T>(
    conn: &mut Connection,
    folder: i64,
    files: Option<&FileCount>,
    f: impl FnOnce(&ReadTx<'_>) -> Result<T>,
) -> Result<T> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Deferred)?;
    let out = f(&ReadTx::new(&tx, folder, files))?;
    tx.finish()?;
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A busy DB is waited out; one that can't be used is the user's to fix.
    #[test]
    fn state_errors_have_their_class() {
        let sqlite = |code| {
            StateError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
        };
        assert_eq!(sqlite(5).class(), ErrorClass::StateBusy); // SQLITE_BUSY
        assert_eq!(sqlite(13).class(), ErrorClass::LocalFull); // SQLITE_FULL
        assert_eq!(sqlite(11).class(), ErrorClass::NeedsUser); // SQLITE_CORRUPT
        let too_new = StateError::TooNew {
            found: 99,
            supported: 1,
        };
        assert_eq!(too_new.class(), ErrorClass::NeedsUser);
    }

    /// Only a file that is itself bad, or too old, is unusable: never a busy, locked, full,
    /// denied, missing or read-only one, nor a newer version's.
    #[test]
    fn only_a_bad_file_is_unusable() {
        let sqlite = |code| {
            StateError::Sqlite(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(code),
                None,
            ))
        };
        assert_eq!(sqlite(11).unusable(), Some(Unusable::Corrupt)); // SQLITE_CORRUPT
        assert_eq!(sqlite(26).unusable(), Some(Unusable::Corrupt)); // SQLITE_NOTADB
        let damaged = StateError::Damaged("page 3".into());
        assert_eq!(damaged.unusable(), Some(Unusable::Corrupt));
        assert_eq!(
            StateError::TooOld { found: 6 }.unusable(),
            Some(Unusable::TooOld)
        );
        // BUSY, LOCKED, IOERR, FULL, CANTOPEN, PERM, READONLY, AUTH.
        for code in [5, 6, 10, 13, 14, 3, 8, 23] {
            assert_eq!(sqlite(code).unusable(), None, "code {code}");
        }
        let too_new = StateError::TooNew {
            found: 99,
            supported: 1,
        };
        assert_eq!(too_new.unusable(), None);
        assert_eq!(StateError::Corrupt("a row".into()).unusable(), None);
    }

    fn io(e: std::io::Error) -> StateError {
        StateError::Conflict(e.to_string())
    }

    /// The DB [`holding_for_exit_child`] works on: set only in that test's own process.
    const HOLD_CHILD: &str = "HBSYNC_TEST_HOLD_FOR_EXIT";

    /// A process about to exit without waiting for its threads ([`hold_for_exit`]) waits for
    /// the write in progress, then holds every later one: the DB is left with that write
    /// committed whole and nothing after it. In a process of its own, which the hold keeps
    /// from writing again.
    #[test]
    fn holding_for_exit_waits_for_the_write_in_progress() -> Result<()> {
        let dir = tempfile::tempdir().map_err(io)?;
        let path = dir.path().join("state.db");
        drop(StateDb::open_account(&path)?);
        let child = "tests::holding_for_exit_child";
        testkit::run_test_alone(child, HOLD_CHILD, path.as_os_str()).map_err(io)?;
        let mut db = StateDb::open_account(&path)?;
        assert_eq!(
            db.read(|s| s.account_kv(keys::READ_AT))?.as_deref(),
            Some("in progress")
        );
        assert_eq!(db.read(|s| s.account_kv(keys::PURGED_AT))?, None);
        let new = Connection::open(path.with_file_name("new.db"))?;
        let tables: i64 = new.query_row("SELECT count(*) FROM sqlite_master", [], |r| r.get(0))?;
        assert_eq!(tables, 0, "nothing written to a DB opened after the hold");
        Ok(())
    }

    /// The process of [`holding_for_exit_waits_for_the_write_in_progress`]: a write is in
    /// progress as it holds the DB for its exit, another comes after.
    #[test]
    fn holding_for_exit_child() -> Result<()> {
        let Some(path) = std::env::var_os(HOLD_CHILD).map(PathBuf::from) else {
            return Ok(());
        };
        let (mut writing, mut reading, mut later) = (
            StateDb::open_account(&path)?,
            StateDb::open_account(&path)?,
            StateDb::open_account(&path)?,
        );
        let (began, in_progress) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            writing.write(|s| {
                let _ = began.send(());
                std::thread::sleep(Duration::from_millis(300));
                s.account().set_account_kv(keys::READ_AT, "in progress")
            })
        });
        in_progress
            .recv()
            .map_err(|e| StateError::Conflict(e.to_string()))?;
        hold_for_exit();
        assert_eq!(
            reading.read(|s| s.account_kv(keys::READ_AT))?.as_deref(),
            Some("in progress"),
            "committed before the hold"
        );
        let after = std::thread::spawn(move || {
            later.write(|s| s.account().set_account_kv(keys::PURGED_AT, "after"))
        });
        // A DB opened now isn't set up (its schema written) either.
        let new = path.with_file_name("new.db");
        let opened = std::thread::spawn(move || StateDb::open_account(&new).map(drop));
        std::thread::sleep(Duration::from_millis(300));
        assert!(!after.is_finished(), "held");
        assert!(!opened.is_finished(), "held");
        std::process::exit(0);
    }

    /// Garbage where the DB should be isn't a database: it can't be opened.
    #[test]
    fn garbage_is_not_a_database() -> Result<()> {
        let dir = tempfile::tempdir().map_err(io)?;
        let path = dir.path().join("state.db");
        std::fs::write(&path, [0x5a_u8; 8192]).map_err(io)?;
        let e = StateDb::open_account(&path).err();
        assert_eq!(e.and_then(|e| e.unusable()), Some(Unusable::Corrupt));
        Ok(())
    }

    /// A DB with a damaged page opens, and the check of the whole file finds it; a sound one
    /// passes.
    #[test]
    fn the_check_finds_a_damaged_page() -> Result<()> {
        let dir = tempfile::tempdir().map_err(io)?;
        let path = dir.path().join("state.db");
        assert!(!StateDb::check_file(&path)?, "no file");
        StateDb::open_account(&path)?.check_schema()?;
        assert!(StateDb::check_file(&path)?, "its schema too");
        drop(std::fs::remove_file(path.with_extension("db-wal")));
        drop(std::fs::remove_file(path.with_extension("db-shm")));
        std::fs::remove_file(&path).map_err(io)?;
        let page: usize = 4096;
        {
            // Rollback journal: every page in the file itself.
            let conn = Connection::open(&path)?;
            conn.pragma_update(None, "page_size", page as i64)?;
            conn.execute_batch(
                "CREATE TABLE extra (v BLOB);
                 WITH RECURSIVE n(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM n WHERE i < 400)
                 INSERT INTO extra SELECT randomblob(100) FROM n;",
            )?;
        }
        // Past the first page (the header and the schema): a table page made garbage.
        let mut bytes = std::fs::read(&path).map_err(io)?;
        assert!(bytes.len() > 4 * page);
        bytes[2 * page..3 * page].fill(0xa5);
        std::fs::write(&path, bytes).map_err(io)?;
        let e = StateDb::check_file(&path).err();
        assert!(matches!(e, Some(StateError::Damaged(_))), "{e:?}");
        Ok(())
    }

    /// A page `quick_check` couldn't read for another reason than damage (an I/O error) is
    /// that error, not damage.
    #[test]
    fn a_page_not_read_is_not_damage() {
        let io = "Tree 4 page 7: unable to get the page. error code=10";
        assert_eq!(unread_page(io), Some(10));
        assert_eq!(unread_page("btreeInitPage() returns error code 7"), Some(7));
        assert_eq!(unread_page("btreeInitPage() returns error code 11"), None);
        assert_eq!(
            unread_page("Tree 2 page 3 cell 0: invalid page number 99"),
            None
        );
        let e = StateError::Sqlite(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(10),
            Some(io.into()),
        ));
        assert_eq!(e.unusable(), None);
    }

    /// A DB at this version lacking a part of the schema is damaged.
    #[test]
    fn a_schema_missing_a_part_is_damaged() -> Result<()> {
        for drop in [
            "DROP TABLE dirty",
            "ALTER TABLE synced DROP COLUMN at",
            "DROP INDEX remote_parent",
            "DROP TRIGGER local_gone",
        ] {
            let dir = tempfile::tempdir().map_err(io)?;
            let path = dir.path().join("state.db");
            StateDb::open_account(&path)?;
            Connection::open(&path)?.execute_batch(drop)?;
            let e = StateDb::open_account(&path)?.check_schema().err();
            assert!(
                matches!(&e, Some(StateError::Damaged(why)) if why.contains("lacks")),
                "{drop}: {e:?}"
            );
        }
        Ok(())
    }

    fn flushes(db: &mut StateDb) -> Result<Option<String>> {
        db.read(|s| s.account_kv(keys::FLUSHES))
    }

    fn write(db: &mut StateDb, value: &str) -> Result<()> {
        db.write(|s| s.folder().set_kv(keys::FILTER, value))
    }

    /// A place emptied since the last durable commit is made durable before something is put
    /// there; one that wasn't, or was made durable since, isn't.
    #[test]
    fn filling_an_emptied_place_makes_the_commits_durable_first() -> Result<()> {
        let dir = tempfile::tempdir().map_err(|e| StateError::Conflict(e.to_string()))?;
        let path = dir.path().join("state.db");
        let (mut a, mut b) = (StateDb::open(&path)?, StateDb::open(&path)?);
        let (place, other) = (dir.path().join("Place"), dir.path().join("other"));
        a.emptied(&place);
        write(&mut a, "x")?;
        a.filling(&other)?;
        assert_eq!(flushes(&mut a)?, None);
        // Any case: the same place on a volume that ignores it.
        a.filling(&dir.path().join("place"))?;
        assert_eq!(flushes(&mut a)?.as_deref(), Some("1"));
        a.filling(&place)?;
        assert_eq!(flushes(&mut a)?.as_deref(), Some("1"));

        // Another connection's durable commit can't vouch for a commit still to come here.
        a.emptied(&place);
        b.write_durable(|s| s.folder().set_kv(keys::SCOPE, "x"))?;
        write(&mut a, "y")?;
        a.filling(&place)?;
        assert_eq!(flushes(&mut a)?.as_deref(), Some("2"));

        // Nor can the flush before filling another place, made between emptying this one and
        // recording that.
        a.emptied(&other);
        write(&mut a, "z")?;
        a.emptied(&place);
        a.filling(&other)?;
        assert_eq!(flushes(&mut a)?.as_deref(), Some("3"));
        write(&mut a, "w")?;
        a.filling(&place)?;
        assert_eq!(flushes(&mut a)?.as_deref(), Some("4"));
        Ok(())
    }

    /// Commits reach the DB file only by this crate's checkpoints, once the log is big enough:
    /// not by SQLite's own (at 1000 pages), nor as the last connection closes.
    #[test]
    fn the_log_is_copied_into_the_db_file_only_once_it_is_big() -> Result<()> {
        let dir = tempfile::tempdir().map_err(|e| StateError::Conflict(e.to_string()))?;
        let path = dir.path().join("state.db");
        let len = || std::fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
        let mut db = StateDb::open(&path)?;
        let before = len();
        let mut i = 0;
        while WAL_PAGES.get() < 1500 {
            write(&mut db, &format!("{i:0>8000}"))?;
            i += 1;
        }
        db.flush()?;
        drop(db);
        assert_eq!(len(), before);
        let mut db = StateDb::open(&path)?;
        while len() == before && WAL_PAGES.get() < 2 * CHECKPOINT_PAGES {
            write(&mut db, &format!("{i:0>8000}"))?;
            i += 1;
        }
        assert!(len() > before);
        Ok(())
    }
}
