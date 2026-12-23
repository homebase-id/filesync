//! What the daemon and its clients (the CLI, the tray) say to each other on the control socket
//! ([`crate::ipc`]): one [`Request`] per connection, one [`Reply`]; but [`Ask::Watch`], answered
//! with a [`Reply::Status`] now and another each time it changes.
//!
//! The daemon syncs folders, each with an account (an identity): its status lists both, and a
//! [`Control`] goes to the daemon (every folder), to an account (its Recently deleted), or to
//! one folder (its held deletes).

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use hbsync_types::NodeId;
use hbsync_types::activity::{Deleted, Synced};
use serde::{Deserialize, Serialize};

use crate::{Identity, Root, RootKind};

pub use hbsync_types::activity::Progress;

/// The protocol version this build speaks: a daemon refuses a request in another (after an
/// update, until it restarts).
pub(crate) const PROTOCOL: u32 = 13;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Request {
    pub protocol: u32,
    pub ask: Ask,
}

impl Request {
    pub fn new(ask: Ask) -> Request {
        Request {
            protocol: PROTOCOL,
            ask,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Ask {
    Status,
    /// The status now, and again each time it changes (at most once a second while a folder
    /// syncs), on this connection until either side closes it: what the tray shows.
    Watch,
    /// Stop the daemon (between operations). The one request a daemon of any version takes,
    /// whatever protocol it speaks: an update stops the daemon of the build before it.
    Stop,
    Control(Control),
    /// The newest entries of the recently synced lists, every folder's.
    Recent {
        limit: usize,
    },
    /// The newest deletes of Recently deleted, every account's: each item deleted on its own,
    /// with how many items were deleted with it (never those items themselves).
    Deleted {
        limit: usize,
    },
    /// The items of Recently deleted the user named (a node id, or its place as `hbsync
    /// deleted` shows it), any account's; refused naming the first one that isn't there.
    FindDeleted {
        items: Vec<String>,
    },
    /// Set the folder `root` up and sync it (`hbsync setup` has checked it). A Desktop is
    /// named `name` on the drive (`None`: as it is, or the computer if it has no name yet);
    /// one synced already is renamed where it is.
    AddFolder {
        root: Root,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
    },
    /// Stop syncing the folder at `path`; its files and state stay.
    RemoveFolder {
        path: PathBuf,
    },
    /// The credentials of `identity` changed (logged in again): its account starts over with
    /// them.
    StartOver {
        identity: Identity,
    },
}

/// How a daemon refusing a request of another protocol starts its answer, its own protocol
/// after it.
pub const OTHER_PROTOCOL: &str = "this daemon speaks protocol ";

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reply {
    Status(Box<DaemonStatus>),
    /// Newest first.
    Recent(Vec<RecentItem>),
    /// The newest deletes, and each account's Recently deleted as a whole.
    Deleted(DeletedList),
    /// The items asked for, in the order asked.
    Found(Vec<DeletedItem>),
    Done,
    Refused(String),
}

/// A pause of syncing: until then (Unix seconds), or until resumed (`until: None`). The
/// config and the daemon keep it, which resumes every account when it runs out (decided here
/// alone); the accounts and folders hold it, without a timer, while paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Pause {
    pub until: Option<u64>,
}

impl Pause {
    /// Paused until resumed.
    pub const UNTIL_RESUMED: Pause = Pause { until: None };

    /// Paused until `unix` (Unix seconds).
    pub const fn ending_at(unix: u64) -> Pause {
        Pause { until: Some(unix) }
    }

    /// Whether the pause is over at `unix` (Unix seconds): a timed one whose time has come.
    pub fn ran_out(self, unix: u64) -> bool {
        self.until.is_some_and(|t| unix >= t)
    }

    /// When it runs out, `unix` being the Unix time at `now`; `None` for one until resumed (or
    /// one too far ahead for an instant).
    pub fn end_at(self, now: Instant, unix: u64) -> Option<Instant> {
        self.until
            .and_then(|t| now.checked_add(Duration::from_secs(t.saturating_sub(unix))))
    }
}

/// A request to change what the daemon does.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Control {
    /// For every folder.
    Daemon(DaemonControl),
    /// For an account: its Recently deleted.
    Account {
        identity: Identity,
        control: AccountControl,
    },
    /// For one folder, by its path.
    Folder {
        path: PathBuf,
        control: FolderControl,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonControl {
    /// Sync now, without waiting out a backoff.
    SyncNow,
    /// Pause syncing.
    Pause(Pause),
    Resume,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountControl {
    /// Restore these items of Recently deleted, each with what was deleted with it.
    Restore { nodes: Vec<NodeId> },
    /// Delete these items of Recently deleted for good, each with what was in it when it was
    /// listed ([`DeletedItem::db`], [`DeletedItem::seq`]): nothing recorded since (a removal
    /// that arrived in it later) and nothing live. A listing of another DB, or one the account
    /// never gave, is refused in the reply.
    EmptyDeleted {
        nodes: Vec<NodeId>,
        db: String,
        seq: u64,
    },
    /// Delete for good what Recently deleted held when it was listed ([`DeletedAccount::db`],
    /// [`DeletedAccount::seq`]): every removal this device recorded up to `seq`, nothing recorded
    /// since and nothing live (a folder holding either stays). A listing of another DB, or one
    /// the account never gave, is refused in the reply.
    EmptyListed { db: String, seq: u64 },
}

/// The user's answer to held deletes (sync semantics §7): [`FolderControl::ConfirmDeletes`]
/// or [`FolderControl::PutBack`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeldAnswer {
    /// Let them through.
    Delete,
    /// Put them back.
    PutBack,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FolderControl {
    /// Let the held deletes the user was shown through: `token` is [`HeldDeletes::token`] as
    /// they saw it. Refused when the held deletes changed since.
    ConfirmDeletes { token: String },
    /// Put the held deletes the user was shown back, as the drive has them now (sync
    /// semantics §7): what was deleted here comes down again, what was removed elsewhere is
    /// restored on the drive. `token` as for [`FolderControl::ConfirmDeletes`].
    PutBack { token: String },
    /// Make the main folder's folder of shares again, where the one on record isn't at its
    /// top ([`SharesFolder::Gone`]: the daemon never does by itself, as that one may be
    /// back). Refused where one is there, and for an account nothing is shared with.
    MakeShares,
    /// Take the folder `name` at the top of the main folder as its folder of shares (sync
    /// semantics §10): what was sent of it leaves the drive, as anything left out does (a
    /// lot at once is held for the user's word, and it is in Recently deleted); all of it
    /// stays on disk. Refused as [`FolderControl::MakeShares`] is, and for anything but a
    /// folder there.
    TakeShares { name: String },
}

/// Where the main folder's folder of shares is (sync semantics §10: the folder what other
/// identities share is synced into), while anything is shared with the account.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SharesFolder {
    /// At the folder's top, under this name.
    At { name: String },
    /// On record and not at the top (moved away, deleted): shares are off, nothing of them
    /// syncs, and none is made in its place by itself (it may be back). The user moves it
    /// back, has it made again ([`FolderControl::MakeShares`]) or names the folder that is
    /// it ([`FolderControl::TakeShares`]).
    Gone,
    /// It couldn't be made, with why: shares are off till it can be (tried again).
    Unmade { why: String },
}

/// An entry of a folder's recently synced list.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecentItem {
    /// The folder's path.
    pub folder: PathBuf,
    /// The folder is the main one (its items need no folder named).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub main: bool,
    #[serde(flatten)]
    pub synced: Synced,
}

/// Recently deleted's newest deletes, every account's, newest first, and each account's that
/// holds anything, as a whole.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DeletedList {
    pub items: Vec<DeletedItem>,
    pub accounts: Vec<DeletedAccount>,
}

impl DeletedList {
    /// Every item, the ones deleted with another too.
    pub fn total(&self) -> usize {
        self.accounts.iter().map(|a| a.items).sum()
    }

    /// The items emptying all of it leaves ([`DeletedAccount::stays`]).
    pub fn staying(&self) -> usize {
        self.accounts.iter().map(|a| a.stays).sum()
    }
}

/// An account's Recently deleted as a whole, when listed: what emptying all of it takes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeletedAccount {
    pub identity: Identity,
    /// The items deleted on their own.
    pub deletes: usize,
    /// What emptying all of it deletes for good: removed nodes only, every item and the ones
    /// deleted with its deletes, but a folder holding a live node or a removal that stays.
    pub items: usize,
    /// The items deleted on their own that emptying leaves: they hold a live node.
    #[serde(default)]
    pub stays: usize,
    /// What the listing saw, which emptying all of it as listed takes
    /// ([`AccountControl::EmptyListed`]): the account's DB (its own id: one made again is
    /// another), and the counter of its order of recording removals.
    pub db: String,
    pub seq: u64,
}

/// An item of an account's Recently deleted.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeletedItem {
    pub identity: Identity,
    #[serde(flatten)]
    pub deleted: Deleted,
    /// Where it was, as people name it and `hbsync restore` takes it
    /// ([`crate::words::deleted_place`], with the daemon's main folder), when that isn't its
    /// path (in the main folder): [`DeletedItem::place`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub place: Option<String>,
    /// How many items are in it: all of Recently deleted below it (through removed folders),
    /// what was deleted with it, which restoring it restores, and what was deleted from it before
    /// (listed on its own too), which emptying it takes with it. A deleted folder of thousands of
    /// files is one item with its count. (Its name is the protocol's: these are the members
    /// deleted with it, not what "taken along" means elsewhere, live nodes a delete left.)
    #[serde(default)]
    pub along: usize,
    /// The listing that saw it, as [`DeletedAccount::db`] and [`DeletedAccount::seq`]: emptying
    /// it takes what was in it then ([`AccountControl::EmptyDeleted`]).
    pub db: String,
    pub seq: u64,
}

impl DeletedItem {
    /// Where it was, as people name it and `hbsync restore` takes it.
    pub fn place(&self) -> &str {
        self.place.as_deref().unwrap_or(&self.deleted.path)
    }

    /// This item and what is in it.
    pub fn count(&self) -> usize {
        1 + self.along
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DaemonStatus {
    pub version: String,
    pub accounts: Vec<AccountStatus>,
    pub folders: Vec<FolderStatus>,
}

impl DaemonStatus {
    /// Whether a folder syncs (catching up too): its progress changes without telling, and
    /// stopping the daemon now would end a sync under way.
    pub fn syncing(&self) -> bool {
        self.folders
            .iter()
            .any(|f| matches!(f.state, State::Starting | State::Syncing))
    }

    /// The main folder (holding the drive's root) of the first account: the one the tray and
    /// the CLI show first. Never what another identity shares.
    pub fn main_folder(&self) -> Option<&FolderStatus> {
        self.folders
            .iter()
            .find(|f| f.is_main())
            .or_else(|| self.folders.iter().find(|f| f.sharer.is_none()))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountStatus {
    pub identity: Identity,
    pub hints: Hints,
    /// Why the credentials aren't in the keychain.
    pub credentials_warning: Option<String>,
    /// The login is from before this client asked for the app's zero-knowledge key: once the
    /// drive is made private, this computer can't read it till it logs in again. Asked now.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub login_without_key: bool,
    /// The app lacks the owner's approval to read what others share with the identity (an
    /// install from before it asked for that), and a share waits for it: one that can't be
    /// opened (it has no folder to say so), or one that is synced
    /// ([`FolderStatus::needs_approval`]). `hbsync approve` and the tray's menu ask for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_approval: bool,
    /// The app lacks the owner's approval to change what others share with the identity (an
    /// install from before it asked for that), and a share holds something shared for
    /// editing ([`FolderStatus::needs_edit_approval`]): read-only until then. Nothing waits
    /// or fails for it; `hbsync approve` and the tray's menu ask for it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_edit_approval: bool,
    /// The account's own notes, newest last: a request of Recently deleted that failed, a file
    /// on the drive this client can't read. Its folders' are theirs ([`FolderStatus::recent`]).
    pub recent: Vec<Note>,
    /// Notes added since the daemon started, as [`FolderStatus::notes_added`].
    pub notes_added: u64,
    /// Recently deleted being deleted for good, while it is.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub emptying: Option<Emptying>,
}

impl AccountStatus {
    pub fn new(identity: &Identity) -> AccountStatus {
        AccountStatus {
            identity: identity.clone(),
            hints: Hints::Off,
            credentials_warning: None,
            login_without_key: false,
            needs_approval: false,
            needs_edit_approval: false,
            recent: Vec::new(),
            notes_added: 0,
            emptying: None,
        }
    }
}

/// How far deleting Recently deleted for good has got, in the daemon's background: the user's
/// emptying, or the daily purge.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Emptying {
    /// Items deleted for good so far.
    pub done: u64,
    /// Of how many it set out to delete (what was written or restored meanwhile, or a folder
    /// still holding something, stays).
    pub total: u64,
    /// The daily purge of what was kept [`crate::KEEP_DAYS`] days, not the user's emptying.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub purge: bool,
}

/// The notification connection (wake-up hints from the identity).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Hints {
    /// Not yet: the account waits for its credentials or for the identity to answer.
    Off,
    Connecting,
    Connected,
    Lost(String),
    Refused(String),
}

/// What a folder's sync is doing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    /// Catching up with the folder and the drive, till start-up's first sync has files to
    /// move (it is `Syncing` then, like any other).
    Starting,
    Syncing,
    /// Up to date, or waiting for the next change.
    Idle,
    Paused,
    /// The identity can't be reached; retrying.
    Offline,
    /// The last sync failed for another reason; retrying.
    Failing,
    /// The identity refused this device: authorize it again.
    Denied,
    /// What another identity shares, which can't be read until someone else acts
    /// ([`FolderStatus::error`] says who and what): its sharer (a device of theirs opening
    /// the share, their review of the connection, their connection itself), or the owner's
    /// approval of the app ([`FolderStatus::needs_approval`]). This computer's login is
    /// fine: logging in again changes nothing. Tried again by itself.
    Waiting,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FolderStatus {
    /// The account the folder syncs with.
    pub identity: Identity,
    pub path: PathBuf,
    /// What of the drive it holds: the main folder (the drive's root), a role folder, this
    /// computer's Desktop (its own folder in Desktops, sync semantics §12).
    pub kind: RootKind,
    /// Whose drive that is, when not the account's own: the identity that shares it with the
    /// account (sync semantics §13, "Another identity's drive"). Such a folder is read-only,
    /// and never the main folder. Left out for the account's own drive.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sharer: Option<Identity>,
    /// Such a folder writes to what is shared with the account for editing (sync semantics
    /// §13, "What may be changed is told per item"): a change of such an item goes to its
    /// owner, a delete of one to their Recently deleted. The rest of it is read-only still.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub writes: bool,
    pub state: State,
    /// Until when a pause lasts (Unix seconds); `None` while not paused or until resumed.
    pub paused_until: Option<u64>,
    /// How far the sync in progress is.
    pub progress: Option<Progress>,
    /// Why the last sync failed (states `Offline`, `Failing`, `Denied`).
    pub error: Option<String>,
    /// Refused ([`FolderStatus::refused`]) for want of a key: the drive is private, and this
    /// login holds no key that opens it. Logging in again gets it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub lacks_key: bool,
    /// `Waiting` for the owner: the app lacks a permission only they give, by approving it
    /// in their Homebase (reading what others share with them).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_approval: bool,
    /// What another identity shares, read-only as a whole though something in it is shared
    /// for editing: the app may not send to other identities (it lacks the permission only
    /// the owner gives). Synced one way meanwhile, as its last sync found it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub needs_edit_approval: bool,
    /// `Paused`, and the identity refuses this computer meanwhile ([`FolderStatus::refused`]):
    /// shown paused, with its resume, and refused.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub refused_paused: bool,
    /// When the next attempt is after a failure (Unix seconds).
    pub retry_at: Option<u64>,
    pub last_sync: Option<LastSync>,
    /// Items not in sync yet.
    pub pending: u64,
    /// How many of them have a change on its way to another identity's server, which
    /// hasn't taken it yet (a folder that writes to what is shared with it): nothing of
    /// this computer's to do for those.
    #[serde(default)]
    pub on_their_way: u64,
    /// Deletes waiting for the user's confirmation.
    pub held_deletes: Option<HeldDeletes>,
    /// Conflicts and failures of recent syncs, newest last.
    pub recent: Vec<Note>,
    /// Notes added since the daemon started (more than [`FolderStatus::recent`] keeps): what
    /// is new since a client last looked.
    pub notes_added: u64,
    /// Moves whenever the recently synced list changes, while a sync runs too: a client
    /// reads the list again ([`Ask::Recent`]) when it does.
    pub synced_added: u64,
    /// Why there is no live watcher (the folder is then walked every `rescan_secs`).
    pub watcher_error: Option<String>,
    /// How often the folder is walked for changes while there is no live watcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rescan_secs: Option<u64>,
    /// Ignore rules in `.hbsync/ignore`.
    pub rules: usize,
    /// Whether names that differ by case alone are one name in the folder, as its engine
    /// found when it opened it (a probe of its volume) and its rules go by: what a count of
    /// the folder by those rules takes over (`hbsync status --counts`). `None` until it has
    /// opened, and from a daemon of before this.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub case_insensitive: Option<bool>,
    /// The main folder's folder of shares, while anything is shared with the account.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shares: Option<SharesFolder>,
}

impl FolderStatus {
    /// Whether it is the main folder (the root of the account's own drive).
    pub fn is_main(&self) -> bool {
        self.kind == RootKind::Main && self.sharer.is_none()
    }

    /// Whether `held`, deletes held in this folder, can be answered with a put back: not what
    /// another identity removed from what they share (theirs alone to change); a share that
    /// writes there holds its own deletes too, which can.
    pub fn puts_back(&self, held: &HeldDeletes) -> bool {
        self.sharer.is_none() || (self.writes && held.here > 0)
    }

    /// Whether all that isn't in sync yet is a change on its way to another identity's
    /// server ([`FolderStatus::on_their_way`]): this computer has nothing left to do, and
    /// shows as up to date, saying so.
    pub fn all_on_their_way(&self) -> bool {
        self.pending > 0 && self.on_their_way >= self.pending
    }

    /// Whether the identity refuses this computer (`Denied`, or `Paused` meanwhile): logging in
    /// again is the way out.
    pub fn refused(&self) -> bool {
        match self.state {
            State::Denied => true,
            State::Paused => self.refused_paused,
            _ => false,
        }
    }

    /// What it is, for people ([`RootKind::what`]); what another identity shares, by whom.
    pub fn what(&self) -> String {
        match &self.sharer {
            Some(sharer) => format!("what {sharer} shares with {}", self.identity),
            None => self.kind.what(&self.identity),
        }
    }

    /// Starting to sync the main folder at `path` with `identity`.
    pub fn new(identity: &Identity, path: &Path) -> FolderStatus {
        FolderStatus {
            identity: identity.clone(),
            path: path.to_path_buf(),
            kind: RootKind::Main,
            sharer: None,
            writes: false,
            state: State::Starting,
            paused_until: None,
            progress: None,
            error: None,
            lacks_key: false,
            needs_approval: false,
            needs_edit_approval: false,
            refused_paused: false,
            retry_at: None,
            last_sync: None,
            pending: 0,
            on_their_way: 0,
            held_deletes: None,
            recent: Vec::new(),
            notes_added: 0,
            synced_added: 0,
            watcher_error: None,
            rescan_secs: None,
            rules: 0,
            case_insensitive: None,
            shares: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LastSync {
    /// When it ended (Unix seconds).
    pub at: u64,
    pub millis: u64,
    pub done: usize,
    pub downloaded_changes: usize,
    pub adopted: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HeldDeletes {
    /// Items deleted here, to be deleted on the drive.
    pub here: u64,
    /// Items deleted elsewhere, to be deleted here.
    pub remotely: u64,
    /// Of [`HeldDeletes::remotely`], those whose removal elsewhere isn't finished on the drive:
    /// what it took along is still there, removed from the drive with their delete here, put
    /// back with them (sync semantics §7).
    #[serde(default)]
    pub unfinished: u64,
    /// Some of them.
    pub examples: Vec<String>,
    /// Names exactly these deletes: a confirmation carries it back.
    pub token: String,
}

impl HeldDeletes {
    pub fn total(&self) -> u64 {
        self.here + self.remotely
    }

    /// More are held than [`HeldDeletes::examples`] shows.
    pub fn more_than_shown(&self) -> bool {
        (self.examples.len() as u64) < self.total()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Note {
    /// Unix seconds.
    pub at: u64,
    pub text: String,
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A timed pause runs out when its time comes (the daemon goes by this, and the config);
    /// one until resumed never does.
    #[test]
    fn a_timed_pause_runs_out_when_its_time_comes() {
        let timed = Pause::ending_at(100);
        assert!(!timed.ran_out(99));
        assert!(timed.ran_out(100));
        assert!(!Pause::UNTIL_RESUMED.ran_out(u64::MAX));
        let now = Instant::now();
        assert_eq!(timed.end_at(now, 90), Some(now + Duration::from_secs(10)));
        assert_eq!(timed.end_at(now, 200), Some(now), "already over");
        assert_eq!(Pause::UNTIL_RESUMED.end_at(now, 0), None);
        let far = Pause::ending_at(u64::MAX);
        assert_eq!(far.end_at(now, 0), None, "too far ahead for an instant");
    }

    /// An account's emptying is left out while there is none, and a status without it (a
    /// daemon of the build before) reads: the protocol stays as it was.
    #[test]
    fn emptying_is_left_out_while_there_is_none() -> Result<(), serde_json::Error> {
        let mut account = AccountStatus::new(&"anna.example.com".into());
        let idle = serde_json::to_string(&account)?;
        assert!(!idle.contains("emptying"), "{idle}");
        assert_eq!(serde_json::from_str::<AccountStatus>(&idle)?, account);
        account.emptying = Some(Emptying {
            done: 3000,
            total: 22_367,
            purge: false,
        });
        let busy = serde_json::to_string(&account)?;
        assert!(
            busy.contains(r#""emptying":{"done":3000,"total":22367}"#),
            "{busy}"
        );
        assert_eq!(serde_json::from_str::<AccountStatus>(&busy)?, account);
        Ok(())
    }

    /// A folder of the account's own drive says nothing of a sharer, and a status without one
    /// (a daemon of the build before) reads: the protocol stays as it was. What another
    /// identity shares names it, and is no main folder though it holds a drive's root.
    #[test]
    fn a_sharer_is_left_out_of_a_folder_of_the_accounts_own_drive() -> Result<(), serde_json::Error>
    {
        let mut folder =
            FolderStatus::new(&"anna.example.com".into(), Path::new("/home/anna/Homebase"));
        let own = serde_json::to_string(&folder)?;
        assert!(!own.contains("sharer"), "{own}");
        assert_eq!(serde_json::from_str::<FolderStatus>(&own)?, folder);
        assert!(folder.is_main());
        assert_eq!(folder.what(), "anna.example.com");

        folder.sharer = Some("ben.example.com".into());
        let shared = serde_json::to_string(&folder)?;
        assert!(shared.contains(r#""sharer":"ben.example.com""#), "{shared}");
        assert_eq!(serde_json::from_str::<FolderStatus>(&shared)?, folder);
        assert!(!folder.is_main());
        assert_eq!(
            folder.what(),
            "what ben.example.com shares with anna.example.com"
        );
        // Nor shown as one for want of another.
        let mut role = folder.clone();
        (role.kind, role.sharer) = (RootKind::Desktop(NodeId::DESKTOPS), None);
        let mut status = DaemonStatus {
            version: String::new(),
            accounts: Vec::new(),
            folders: vec![folder],
        };
        assert_eq!(status.main_folder(), None);
        status.folders.push(role.clone());
        assert_eq!(status.main_folder(), Some(&role));
        Ok(())
    }
}
