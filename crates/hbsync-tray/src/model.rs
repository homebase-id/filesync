//! What the tray shows, worked out from what the daemon says: the icon's look, the tooltip and
//! the menu, as plain data (no GUI), so it can be tested.

use std::path::{Path, PathBuf};
use std::time::Duration;

use hbsync_app::protocol::{AccountStatus, Note, RecentItem};
use hbsync_app::words;
use hbsync_app::{APP_NAME, DaemonStatus, FolderStatus, State};
use hbsync_types::activity::{Synced, SyncedKind};

/// How long an update is left to settle before the tray restarts into it: the package's other
/// programs (the daemon's) are replaced within seconds of the tray's.
pub(crate) const UPDATE_SETTLES: Duration = Duration::from_secs(60);
/// A tray used this recently (a pick in its menu, one of its pages asked for) is taken to be
/// in use still: restarting ends the server its pages' forms post to, and what a pick started
/// on a thread of its own.
pub(crate) const IN_USE: Duration = Duration::from_secs(10 * 60);

/// Entries of the recently synced list in the menu.
pub(crate) const RECENT_SHOWN: usize = 10;
/// Notes shown under Problems.
const PROBLEMS_SHOWN: usize = 8;
/// Menu text is cut to this many characters.
const WIDTH: usize = 60;
/// Said where a share that has no line of its own waits for the owner's approval of the app.
const NEEDS_APPROVAL: &str = "Your approval is needed to read what others share";
/// The same for changing it: something is shared with the identity for editing, and syncs
/// one way until the owner approves.
const NEEDS_EDIT_APPROVAL: &str = "Shared files are read-only until you approve editing";

/// What the tray knows about the daemon.
#[derive(Debug, Clone, PartialEq)]
pub enum Daemon {
    /// Nothing set up: log in first.
    NotSetUp,
    /// Set up, not answering yet: being started, or failing to start (why).
    Starting(Option<String>),
    /// Set up, and stopped on purpose (quitting the tray and stopping syncing, `hbsync stop`):
    /// not started until the user starts it.
    Stopped,
    Running(Box<DaemonStatus>),
}

impl Daemon {
    /// The main folder's status, which the menu shows.
    pub fn status(&self) -> Option<&FolderStatus> {
        match self {
            Daemon::Running(s) => s.main_folder(),
            _ => None,
        }
    }

    /// The folder whose held deletes wait for the user (the main folder's first); else the main
    /// folder: what the deletions page shows.
    pub fn held_or_main(&self) -> Option<&FolderStatus> {
        let Daemon::Running(s) = self else {
            return None;
        };
        s.folders
            .iter()
            .filter(|f| f.held_deletes.is_some())
            .max_by_key(|f| f.is_main())
            .or_else(|| s.main_folder())
    }

    /// The account `identity` is signed in with a login from before private drives.
    pub fn login_without_key(&self, identity: &hbsync_app::Identity) -> bool {
        self.account(identity).is_some_and(|a| a.login_without_key)
    }

    /// What others share with `identity` waits for the owner's approval of the app (the
    /// account says so, whichever share met it).
    pub fn needs_approval(&self, identity: &hbsync_app::Identity) -> bool {
        self.account(identity).is_some_and(|a| a.needs_approval)
    }

    /// Something others share with `identity` for editing is read-only for want of the
    /// owner's approval of the app.
    pub fn needs_edit_approval(&self, identity: &hbsync_app::Identity) -> bool {
        self.account(identity)
            .is_some_and(|a| a.needs_edit_approval)
    }

    /// The status of the account `identity`.
    pub fn account(&self, identity: &hbsync_app::Identity) -> Option<&AccountStatus> {
        let Daemon::Running(s) = self else {
            return None;
        };
        s.accounts.iter().find(|a| a.identity == *identity)
    }

    /// What others share with `identity`, each sharer's a folder of its own.
    pub fn shares<'a>(
        &'a self,
        identity: &'a hbsync_app::Identity,
    ) -> impl Iterator<Item = &'a FolderStatus> {
        let folders = match self {
            Daemon::Running(s) => &s.folders[..],
            _ => &[],
        };
        (folders.iter()).filter(move |f| f.identity == *identity && f.sharer.is_some())
    }

    /// What others share with `identity` that waits ([`State::Waiting`]).
    pub fn waiting_shares<'a>(
        &'a self,
        identity: &'a hbsync_app::Identity,
    ) -> impl Iterator<Item = &'a FolderStatus> {
        self.shares(identity).filter(|f| f.state == State::Waiting)
    }

    /// The status of the folder that most needs the user (the main folder among equals): what
    /// the status line and the icon say.
    pub fn most_urgent(&self) -> Option<&FolderStatus> {
        let Daemon::Running(s) = self else {
            return None;
        };
        s.folders
            .iter()
            .max_by_key(|f| (folder_look(f), f.is_main()))
    }
}

/// Everything the menu depends on.
#[derive(Debug, Clone)]
pub(crate) struct View<'a> {
    pub daemon: &'a Daemon,
    pub recent: &'a [RecentItem],
    pub start_at_login: bool,
    /// This program was replaced on disk (an update, on Linux): restarting runs the new one.
    pub updated: bool,
    /// Something the tray itself is doing ("Logging in…").
    pub busy: Option<&'a str>,
    pub now: u64,
}

/// The tray icon: the Filesync cloud, its dot telling the state.
/// Ordered by urgency: the icon shows the most urgent folder's.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub(crate) enum Look {
    UpToDate,
    /// Paused, offline, not set up.
    Quiet,
    Busy,
    /// Something needs the user: a failure, held deletes, a refused login.
    Attention,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub(crate) enum Action {
    LogIn,
    LogInAgain,
    /// Ask the owner, in the browser, to let the app read what others share with them.
    Approve,
    OpenFolder,
    /// Open this page in the browser.
    OpenOnline(String),
    /// Show this file or folder in the file manager.
    Reveal(PathBuf),
    /// Pause for this many seconds.
    PauseFor(u64),
    Pause,
    Resume,
    SyncNow,
    ReviewDeletions,
    RecentlyDeleted,
    Folders,
    StartAtLogin,
    LogOut,
    OpenLogs,
    /// Start the program that replaced this one, and end this one.
    Restart,
    /// Start the daemon stopped on purpose ([`Daemon::Stopped`]).
    StartSyncing,
    /// End the tray; the daemon goes on.
    Quit,
    /// End the tray and stop the daemon until it is started again.
    QuitAndStop,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Item {
    /// Text that can't be clicked.
    Label(String),
    Action(Action, String),
    Check(Action, String, bool),
    Submenu(String, Vec<Item>),
    Separator,
}

pub(crate) fn look(view: &View) -> Look {
    match view.daemon {
        Daemon::NotSetUp | Daemon::Stopped => Look::Quiet,
        Daemon::Starting(Some(_)) => Look::Attention,
        Daemon::Starting(None) => Look::Busy,
        Daemon::Running(_) => {
            let look = view.daemon.most_urgent().map_or(Look::Quiet, folder_look);
            // The owner's to approve: asked for, whether the share that waits has a folder
            // to show it or can't be opened yet (the menu says which, and asks).
            let main = view.daemon.status();
            let unapproved = main.is_some_and(|s| view.daemon.needs_approval(&s.identity));
            if unapproved {
                look.max(Look::Attention)
            } else {
                look
            }
        }
    }
}

fn folder_look(s: &FolderStatus) -> Look {
    match s.state {
        // Refused (paused too) first: before the arms below that would show it quiet.
        _ if s.refused() || s.held_deletes.is_some() => Look::Attention,
        State::Failing | State::Denied => Look::Attention,
        // The owner's to approve: theirs to do. Waiting for a sharer isn't, and says nothing
        // of this computer's own files: as up to date (the menu names who is waited for).
        State::Waiting if s.needs_approval => Look::Attention,
        State::Waiting => Look::UpToDate,
        State::Paused | State::Offline | State::Stopped => Look::Quiet,
        State::Starting | State::Syncing => Look::Busy,
        // What is left is with another identity's server: this computer is done.
        State::Idle if s.all_on_their_way() => Look::UpToDate,
        State::Idle if s.pending > 0 => Look::Busy,
        State::Idle => Look::UpToDate,
    }
}

/// One line saying what's going on.
pub(crate) fn status_line(view: &View) -> String {
    if let Some(busy) = view.busy {
        return busy.to_owned();
    }
    match view.daemon {
        Daemon::NotSetUp => "Not connected".into(),
        Daemon::Starting(None) => "Starting…".into(),
        Daemon::Starting(Some(why)) => cut(&format!("Can't start: {why}")),
        Daemon::Stopped => "Syncing stopped".into(),
        Daemon::Running(_) => match view.daemon.most_urgent() {
            Some(s) => {
                let line = words::status_line(s, view.now);
                // Of what another identity shares: said, as the line is the main folder's
                // otherwise. (One that waits says for whom itself.)
                cut(&match &s.sharer {
                    Some(sharer) if s.state != State::Waiting => format!("{sharer}: {line}"),
                    _ => line,
                })
            }
            None => "Nothing to sync".into(),
        },
    }
}

/// The notification for folders refused ([`FolderStatus::refused`]) for want of the private
/// drive's key (`lacks_key`), or for the login: what to do, and why.
pub(crate) fn refused_notice(lacks_key: bool) -> String {
    format!(
        "{}. Log in again… is in the menu.",
        words::refused(lacks_key)
    )
}

/// Whether a tray replaced on disk `replaced_for` ago (an update, on Linux) restarts into the
/// new program now, unasked: once the update has settled ([`UPDATE_SETTLES`]), while the daemon
/// is at rest as its last status tells (the new tray restarts it, which ends a sync under way:
/// an upload starts over; one that begins in the second between isn't seen), the tray is in
/// the middle of nothing (`busy`: a login waiting for the browser, which comes back to this
/// tray's pages; a notification on its way) and wasn't used lately (`used` ago: [`IN_USE`]).
/// Until then the menu's Restart does it when the user says.
pub(crate) fn restarts_itself(
    daemon: &Daemon,
    replaced_for: Duration,
    busy: bool,
    used: Option<Duration>,
) -> bool {
    let at_rest = match daemon {
        // Paused is told at once, while the transfers under way still finish; an emptying of
        // Recently deleted goes on in the background.
        Daemon::Running(s) => {
            !s.syncing()
                && !s.folders.iter().any(|f| f.state == State::Paused)
                && !s.accounts.iter().any(|a| a.emptying.is_some())
        }
        // Being started, or not answering (it may run all the same, a sync under way): the
        // menu's Restart is there for a daemon that never comes.
        Daemon::Starting(_) => false,
        Daemon::NotSetUp | Daemon::Stopped => true,
    };
    replaced_for >= UPDATE_SETTLES && at_rest && !busy && used.is_none_or(|ago| ago >= IN_USE)
}

pub(crate) fn tooltip(view: &View) -> String {
    format!("{APP_NAME} · {}", status_line(view))
}

pub(crate) fn menu(view: &View) -> Vec<Item> {
    let mut items = vec![Item::Label(format!("{APP_NAME} {}", hbsync_app::VERSION))];
    if view.updated {
        items.push(Item::Action(
            Action::Restart,
            format!("Restart {APP_NAME} to finish the update"),
        ));
    }
    let status = view.daemon.status();
    if let Some(s) = status {
        items.push(Item::Label(s.identity.to_string()));
    }
    items.push(Item::Label(status_line(view)));
    // Recently deleted being deleted for good, in the background.
    let account = status.and_then(|s| view.daemon.account(&s.identity));
    if let Some(e) = account.and_then(|a| a.emptying.as_ref()) {
        items.push(Item::Label(cut(&words::emptying_status(e))));
    }
    items.push(Item::Separator);

    if *view.daemon == Daemon::NotSetUp {
        // Also while logging in: it opens the page that follows the login, or starts over.
        items.push(Item::Action(Action::LogIn, "Log in to Homebase…".into()));
        items.push(Item::Separator);
        items.push(Item::Action(Action::OpenLogs, "Open logs".into()));
        items.push(quit());
        return items;
    }

    if *view.daemon == Daemon::Stopped {
        items.push(Item::Action(Action::StartSyncing, "Start syncing".into()));
    }
    items.push(Item::Action(
        Action::OpenFolder,
        "Open Homebase folder".into(),
    ));
    if let Some(s) = status {
        items.push(Item::Action(
            Action::OpenOnline(hbsync_app::files_online(&s.identity)),
            "Browse files online".into(),
        ));
        items.push(recently_synced(view.recent, view.now));
        // The main folder's, its account's own (Recently deleted's, the drive's), and those
        // of what others share with it (what was moved out of a read-only folder).
        let account = view.daemon.account(&s.identity).map(|a| &a.recent[..]);
        let mut notes = vec![&s.recent[..], account.unwrap_or_default()];
        notes.extend(view.daemon.shares(&s.identity).map(|f| &f.recent[..]));
        let problems = problems(&notes, view.now);
        if !problems.is_empty() {
            let count: usize = notes.iter().map(|n| n.len()).sum();
            items.push(Item::Submenu(format!("Problems ({count})"), problems));
        }
        // (How to get them back is the command line's, for now: `hbsync shared-folder`.)
        if let Some(off) = s.shares.as_ref().and_then(words::shares_off) {
            items.push(Item::Label(cut(&off)));
        }
        // What others share that waits for them, or for the owner: said here, as the status
        // line is the main folder's while that is fine (not the one the status line is of).
        let shown = view.daemon.most_urgent().map(|f| &f.path);
        let shown = shown.filter(|_| view.busy.is_none());
        for share in view.daemon.waiting_shares(&s.identity) {
            if Some(&share.path) != shown {
                items.push(Item::Label(cut(&words::waiting(share))));
            }
        }
        // The owner's approval of the app, wanted by a share that has no line to say so
        // (it can't be opened yet): said here; asked for below.
        let unapproved = view.daemon.needs_approval(&s.identity);
        let said = |f: &FolderStatus| f.needs_approval;
        if unapproved && !view.daemon.waiting_shares(&s.identity).any(said) {
            // (Short enough for the menu under any name the app goes by: never cut.)
            items.push(Item::Label(NEEDS_APPROVAL.into()));
        }
        // What is shared for editing is read-only for want of the owner's approval: said, and
        // asked for below. Nothing waits or fails for it, so the icon stays as it is. (Not
        // beside the line above: the approval asked there is for both.)
        let uneditable = !unapproved && view.daemon.needs_edit_approval(&s.identity);
        if uneditable {
            items.push(Item::Label(NEEDS_EDIT_APPROVAL.into()));
        }
        if let Some(h) = view
            .daemon
            .held_or_main()
            .and_then(|f| f.held_deletes.as_ref())
        {
            items.push(Item::Action(
                Action::ReviewDeletions,
                format!("Review {} deletions…", h.total()),
            ));
        }
        items.push(Item::Action(
            Action::RecentlyDeleted,
            "Recently deleted…".into(),
        ));
        items.push(Item::Action(
            Action::Folders,
            "Set up this computer…".into(),
        ));
        // Refused, or a login from before private drives: asked before the drive is made one.
        if s.refused() || view.daemon.login_without_key(&s.identity) {
            items.push(Item::Action(Action::LogInAgain, "Log in again…".into()));
        }
        // What others share waits for the owner's approval of the app: asked for here.
        // (One page asks for all the app lacks: named by what the user gets from it.)
        if unapproved {
            items.push(Item::Action(
                Action::Approve,
                "Approve reading shared files…".into(),
            ));
        } else if uneditable {
            items.push(Item::Action(
                Action::Approve,
                "Approve editing shared files…".into(),
            ));
        }
        items.push(Item::Separator);
        if s.state == State::Paused {
            items.push(Item::Action(Action::Resume, "Resume syncing".into()));
        } else {
            items.push(Item::Submenu(
                "Pause syncing".into(),
                vec![
                    Item::Action(Action::PauseFor(3600), "For 1 hour".into()),
                    Item::Action(Action::PauseFor(8 * 3600), "For 8 hours".into()),
                    Item::Action(Action::PauseFor(24 * 3600), "For 24 hours".into()),
                    Item::Action(Action::Pause, "Until I resume".into()),
                ],
            ));
            items.push(Item::Action(Action::SyncNow, "Sync now".into()));
        }
    }
    items.push(Item::Separator);
    items.push(Item::Check(
        Action::StartAtLogin,
        "Start at login".into(),
        view.start_at_login,
    ));
    items.push(Item::Action(Action::OpenLogs, "Open logs".into()));
    if let Some(s) = status {
        items.push(Item::Submenu(
            "Log out".into(),
            vec![
                Item::Label(cut(&format!("Your files stay in {}", s.path.display()))),
                Item::Action(Action::LogOut, format!("Log out of {}", s.identity)),
            ],
        ));
    }
    items.push(Item::Separator);
    // Nothing runs to keep or stop while stopped, or failing to start.
    items.push(match view.daemon {
        Daemon::Stopped | Daemon::Starting(Some(_)) => quit(),
        _ => quit_or_stop(),
    });
    items
}

fn quit() -> Item {
    Item::Action(Action::Quit, format!("Quit {APP_NAME}"))
}

/// Quitting while the daemon runs (or is being started) asks whether it goes on.
fn quit_or_stop() -> Item {
    Item::Submenu(
        format!("Quit {APP_NAME}"),
        vec![
            Item::Action(Action::Quit, "Keep syncing in the background".into()),
            Item::Action(Action::QuitAndStop, "Stop syncing too".into()),
        ],
    )
}

fn recently_synced(recent: &[RecentItem], now: u64) -> Item {
    let mut entries: Vec<Item> = recent
        .iter()
        .take(RECENT_SHOWN)
        .map(|item| {
            let s = &item.synced;
            let text = cut(&recent_line(s, now));
            match s.kind {
                // Gone from here: nothing to show.
                SyncedKind::DeletedRemotely | SyncedKind::DeletedLocally => Item::Label(text),
                _ => Item::Action(Action::Reveal(local_path(&item.folder, &s.path)), text),
            }
        })
        .collect();
    if entries.is_empty() {
        entries.push(Item::Label("Nothing yet".into()));
    }
    Item::Submenu("Recently synced".into(), entries)
}

/// "report.txt · uploaded · 2 min ago", or "Photos/2024 · 312 files downloaded · 1 h ago".
pub(crate) fn recent_line(s: &Synced, now: u64) -> String {
    let name = if s.is_group() {
        if s.path.is_empty() {
            "Homebase".to_owned()
        } else {
            s.path.clone()
        }
    } else {
        s.path.rsplit('/').next().unwrap_or(&s.path).to_owned()
    };
    format!(
        "{name} · {} · {}",
        words::what(s),
        words::when_roughly(s.at, now)
    )
}

/// The newest of `notes`' lists (each newest last), newest first.
fn problems(notes: &[&[Note]], now: u64) -> Vec<Item> {
    let mut all: Vec<&Note> = notes.iter().flat_map(|n| n.iter()).collect();
    // Stable: notes of one time keep their order.
    all.sort_by_key(|n| n.at);
    all.into_iter()
        .rev()
        .take(PROBLEMS_SHOWN)
        .map(|n| Item::Label(cut(&format!("{} · {}", n.text, words::when(n.at, now)))))
        .collect()
}

/// `rel` (`/`-separated, relative to the synced folder) on this computer.
fn local_path(folder: &Path, rel: &str) -> PathBuf {
    rel.split('/')
        .filter(|p| !p.is_empty())
        .fold(folder.to_path_buf(), |path, part| path.join(part))
}

/// At most [`WIDTH`] characters, cut in the middle (a path's ends tell the most).
fn cut(text: &str) -> String {
    let n = text.chars().count();
    if n <= WIDTH {
        return text.to_owned();
    }
    let keep = WIDTH - 1;
    let head: String = text.chars().take(keep / 2).collect();
    let tail: String = text.chars().skip(n - (keep - keep / 2)).collect();
    format!("{head}…{tail}")
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbsync_app::protocol::{HeldDeletes, LastSync, Note, Progress};

    const NOW: u64 = 1_800_000_000;

    fn status(state: State) -> FolderStatus {
        let mut s = FolderStatus::new(&"anna.example.com".into(), Path::new("/home/anna/Homebase"));
        s.state = state;
        s
    }

    /// The daemon running with this one folder.
    fn running(folder: FolderStatus) -> Daemon {
        Daemon::Running(Box::new(DaemonStatus {
            version: hbsync_app::VERSION.into(),
            accounts: Vec::new(),
            folders: vec![folder],
        }))
    }

    /// What the daemon tells with the main folder idle and `share`, what another identity
    /// shares with it.
    fn with_share(share: FolderStatus) -> Box<DaemonStatus> {
        let Daemon::Running(mut both) = running(status(State::Idle)) else {
            unreachable!("running");
        };
        both.folders.push(share);
        both
    }

    fn view<'a>(daemon: &'a Daemon, recent: &'a [RecentItem]) -> View<'a> {
        View {
            daemon,
            recent,
            start_at_login: true,
            updated: false,
            busy: None,
            now: NOW,
        }
    }

    fn actions(items: &[Item]) -> Vec<Action> {
        let mut out = Vec::new();
        for item in items {
            match item {
                Item::Action(a, _) | Item::Check(a, _, _) => out.push(a.clone()),
                Item::Submenu(_, inner) => out.extend(actions(inner)),
                _ => {}
            }
        }
        out
    }

    /// What a share's folder says is said as the share's: the status line names its sharer
    /// where it is the share's, and its notes (what moved out of the read-only folder) are
    /// among the menu's problems.
    #[test]
    fn a_shares_status_names_its_sharer_and_its_notes_are_listed() {
        let mut share = status(State::Failing);
        share.sharer = Some("tom.example".into());
        share.path = "/home/anna/Homebase/Shared/tom.example".into();
        share.error = Some("its folder is gone".into());
        share.recent = vec![Note {
            at: NOW - 60,
            text: "a.txt: moved to /home/anna/Homebase, as this folder is read-only".into(),
        }];
        let d = Daemon::Running(with_share(share));
        let v = view(&d, &[]);
        assert_eq!(status_line(&v), "tom.example: Problem: its folder is gone");
        let listed = menu(&v).iter().any(|item| match item {
            Item::Submenu(label, notes) => {
                label == "Problems (1)"
                    && matches!(&notes[..], [Item::Label(note)] if note.starts_with("a.txt: moved to"))
            }
            _ => false,
        });
        assert!(listed, "{:?}", menu(&v));
    }

    /// A share that waits for its sharer changes neither the icon nor the status line (this
    /// computer's own files are what they say of), and is named in the menu; one that wants
    /// the owner's approval asks for attention. Neither offers to log in again.
    #[test]
    fn a_waiting_share_is_named_in_the_menu_and_leaves_the_status_alone() {
        let waiting = |why: &str, needs_approval| {
            let mut share = status(State::Waiting);
            share.sharer = Some("tom.example".into());
            share.path = "/home/anna/Homebase/Shared/tom.example".into();
            share.error = Some(why.into());
            share.needs_approval = needs_approval;
            let mut both = with_share(share);
            // (As the daemon tells it: the account says the app wants the approval.)
            let mut account = hbsync_app::protocol::AccountStatus::new(&"anna.example.com".into());
            account.needs_approval = needs_approval;
            both.accounts.push(account);
            Daemon::Running(both)
        };
        let d = waiting("waiting for tom.example to review your connection", false);
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::UpToDate);
        assert_eq!(status_line(&v), "Up to date");
        let m = menu(&v);
        let said = "Waiting for tom.example to review your connection";
        assert!(
            m.iter().any(|i| matches!(i, Item::Label(l) if l == said)),
            "{m:?}"
        );
        assert!(!actions(&m).contains(&Action::LogInAgain));

        let d = waiting(
            "your Homebase cloud hasn't given Filesync the permission",
            true,
        );
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Attention);
        assert!(status_line(&v).starts_with("Your Homebase cloud hasn't given"));
        let m = menu(&v);
        let offered = actions(&m);
        assert!(!offered.contains(&Action::LogInAgain) && offered.contains(&Action::Approve));
        // (The share's own line says why: not said a second time.)
        let why = |i: &Item| matches!(i, Item::Label(l) if l == NEEDS_APPROVAL);
        assert!(NEEDS_APPROVAL.chars().count() <= WIDTH);
        assert!(!m.iter().any(why), "{m:?}");

        // A share that can't be opened for it has no folder: the account says so, and the
        // approval is offered all the same, with the warning dot and a line saying why.
        // Not where nothing waits for it.
        let fine = running(status(State::Idle));
        let v = view(&fine, &[]);
        assert!(!actions(&menu(&v)).contains(&Action::Approve));
        assert_eq!(look(&v), Look::UpToDate);
        let Daemon::Running(mut unopened) = running(status(State::Idle)) else {
            panic!("running");
        };
        let mut account = hbsync_app::protocol::AccountStatus::new(&"anna.example.com".into());
        account.needs_approval = true;
        unopened.accounts.push(account);
        let d = Daemon::Running(unopened);
        let v = view(&d, &[]);
        let m = menu(&v);
        assert!(actions(&m).contains(&Action::Approve));
        assert_eq!(look(&v), Look::Attention);
        assert!(m.iter().any(why), "{m:?}");
    }

    /// What is shared for editing and read-only for want of the owner's approval is said in
    /// the menu, with the approval offered: nothing waits or fails, so the icon and the
    /// status line stay as they are. Where the app may not read what is shared either, that
    /// is what is said and asked (its page asks for both).
    #[test]
    fn editing_what_is_shared_is_offered_for_approval() {
        let account = |reads: bool, edits: bool| {
            let Daemon::Running(mut d) = running(status(State::Idle)) else {
                panic!("running");
            };
            let mut account = hbsync_app::protocol::AccountStatus::new(&"anna.example.com".into());
            (account.needs_approval, account.needs_edit_approval) = (reads, edits);
            d.accounts.push(account);
            Daemon::Running(d)
        };
        let label =
            |m: &[Item], what: &str| m.iter().any(|i| matches!(i, Item::Label(l) if l == what));
        let action = |m: &[Item], what: &str| {
            m.iter()
                .any(|i| matches!(i, Item::Action(Action::Approve, l) if l == what))
        };
        assert!(NEEDS_EDIT_APPROVAL.chars().count() <= WIDTH);

        let d = account(false, true);
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::UpToDate);
        assert_eq!(status_line(&v), "Up to date");
        let m = menu(&v);
        assert!(label(&m, NEEDS_EDIT_APPROVAL), "{m:?}");
        assert!(action(&m, "Approve editing shared files…"), "{m:?}");

        let d = account(true, true);
        let m = menu(&view(&d, &[]));
        assert!(
            label(&m, NEEDS_APPROVAL) && !label(&m, NEEDS_EDIT_APPROVAL),
            "{m:?}"
        );
        assert!(action(&m, "Approve reading shared files…"), "{m:?}");
        assert!(!action(&m, "Approve editing shared files…"), "{m:?}");

        let d = account(false, false);
        assert!(!actions(&menu(&view(&d, &[]))).contains(&Action::Approve));
    }

    /// Shares that are off (their folder gone, or not made) are said in the menu; nothing is
    /// said while their folder is there, or for an account nothing is shared with.
    #[test]
    fn shares_that_are_off_are_said_in_the_menu() {
        use hbsync_app::protocol::SharesFolder;
        let said = |shares: Option<SharesFolder>| {
            let mut folder = status(State::Idle);
            folder.shares = shares;
            let items = menu(&view(&running(folder), &[]));
            let off =
                |item: &Item| matches!(item, Item::Label(l) if l.starts_with("Shares are off"));
            items.iter().find(|item| off(item)).cloned()
        };
        assert_eq!(said(None), None);
        assert_eq!(
            said(Some(SharesFolder::At {
                name: "Shared".into()
            })),
            None
        );
        let gone = Item::Label("Shares are off: their folder is gone".into());
        assert_eq!(said(Some(SharesFolder::Gone)), Some(gone));
        let why = "the folder of shares Shared can't be made: no room".to_owned();
        assert!(said(Some(SharesFolder::Unmade { why })).is_some());
    }

    /// A role folder's held deletes, or the Desktop's, are reviewed from the menu as the main
    /// folder's are; its failure is what the status line says.
    #[test]
    fn a_role_folders_or_the_desktops_held_deletes_are_reviewed_from_the_menu() {
        use hbsync_app::RootKind;
        let kinds = [
            (
                "/home/anna/Pictures",
                RootKind::Role(hbsync_types::Role::Pictures),
            ),
            (
                "/home/anna/Desktop",
                RootKind::Desktop(hbsync_types::NodeId::new()),
            ),
        ];
        for (path, kind) in kinds {
            let mut folder = FolderStatus::new(&"anna.example.com".into(), Path::new(path));
            folder.kind = kind;
            folder.held_deletes = Some(HeldDeletes {
                here: 0,
                remotely: 300,
                unfinished: 0,
                examples: Vec::new(),
                token: "t".into(),
            });
            let daemon = |folder: FolderStatus| {
                Daemon::Running(Box::new(DaemonStatus {
                    version: hbsync_app::VERSION.into(),
                    accounts: Vec::new(),
                    folders: vec![status(State::Idle), folder],
                }))
            };
            let held = daemon(folder.clone());
            assert_eq!(
                held.held_or_main().map(|f| f.path.clone()),
                Some(PathBuf::from(path))
            );
            assert!(actions(&menu(&view(&held, &[]))).contains(&Action::ReviewDeletions));
            // The menu's own lines are the main folder's.
            assert_eq!(held.status().map(|f| f.kind), Some(RootKind::Main));

            folder.held_deletes = None;
            folder.state = State::Failing;
            folder.error = Some("disk full".into());
            let failing = daemon(folder);
            assert_eq!(
                status_line(&view(&failing, &[])),
                "Problem: disk full",
                "{path}"
            );
        }
    }

    /// The daemon running, its folder idle, 3,000 items into emptying Recently deleted.
    fn emptying() -> Daemon {
        let Daemon::Running(mut daemon) = running(status(State::Idle)) else {
            panic!("running");
        };
        let mut account = hbsync_app::protocol::AccountStatus::new(&"anna.example.com".into());
        account.emptying = Some(hbsync_app::protocol::Emptying {
            done: 3000,
            total: 22_367,
            purge: false,
        });
        daemon.accounts.push(account);
        Daemon::Running(daemon)
    }

    /// Emptying Recently deleted shows in the menu while it runs, under the status line.
    #[test]
    fn emptying_shows_while_it_runs() {
        let d = emptying();
        let m = menu(&view(&d, &[]));
        let line = Item::Label("Emptying Recently deleted: 3,000 of 22,367".into());
        assert_eq!(m.iter().position(|i| *i == line), Some(3), "{m:?}");
        let idle = running(status(State::Idle));
        assert!(!menu(&view(&idle, &[])).iter().any(|i| matches!(
            i,
            Item::Label(l) if l.starts_with("Emptying")
        )));
    }

    #[test]
    fn not_set_up_offers_a_login() {
        let d = Daemon::NotSetUp;
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Quiet);
        assert_eq!(status_line(&v), "Not connected");
        assert_eq!(
            actions(&menu(&v)),
            [Action::LogIn, Action::OpenLogs, Action::Quit]
        );
        // While logging in, the login stays at hand: its page can start over.
        let busy = View {
            busy: Some("Logging in…"),
            ..v
        };
        assert!(actions(&menu(&busy)).contains(&Action::LogIn));
        assert_eq!(status_line(&busy), "Logging in…");
    }

    /// Stopped on purpose: started from the menu, never by itself; quitting has nothing to
    /// stop.
    #[test]
    fn stopped_offers_to_start_syncing() {
        let d = Daemon::Stopped;
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Quiet);
        assert_eq!(status_line(&v), "Syncing stopped");
        assert_eq!(
            actions(&menu(&v)),
            [
                Action::StartSyncing,
                Action::OpenFolder,
                Action::StartAtLogin,
                Action::OpenLogs,
                Action::Quit
            ]
        );
    }

    /// Quitting while the daemon runs, or is being started, asks whether it goes on.
    #[test]
    fn quitting_asks_whether_to_keep_syncing() {
        let quit = Item::Submenu(
            format!("Quit {APP_NAME}"),
            vec![
                Item::Action(Action::Quit, "Keep syncing in the background".into()),
                Item::Action(Action::QuitAndStop, "Stop syncing too".into()),
            ],
        );
        for d in [
            running(status(State::Idle)),
            running(status(State::Paused)),
            Daemon::Starting(None),
        ] {
            let m = menu(&view(&d, &[]));
            assert_eq!(m.last(), Some(&quit), "{d:?}");
            assert!(!actions(&m).contains(&Action::StartSyncing), "{d:?}");
        }
        // Nothing to keep running.
        for d in [
            Daemon::NotSetUp,
            Daemon::Starting(Some("the daemon exited".into())),
        ] {
            let m = menu(&view(&d, &[]));
            assert_eq!(m.last(), Some(&super::quit()), "{d:?}");
        }
    }

    #[test]
    fn up_to_date_and_syncing() {
        let mut s = status(State::Idle);
        s.last_sync = Some(LastSync {
            at: NOW - 120,
            millis: 5,
            done: 1,
            downloaded_changes: 0,
            adopted: 0,
        });
        let d = running(s.clone());
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::UpToDate);
        assert_eq!(status_line(&v), "Up to date · synced 2 min ago");
        let a = actions(&menu(&v));
        assert!(a.contains(&Action::PauseFor(3600)) && a.contains(&Action::SyncNow));
        assert!(a.contains(&Action::LogOut) && !a.contains(&Action::LogIn));

        s.state = State::Syncing;
        s.progress = Some(Progress {
            files_done: 3,
            files_total: 12,
            bytes_done: 1_000_000,
            bytes_total: 40_000_000,
        });
        let d = running(s);
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Busy);
        assert_eq!(status_line(&v), "Syncing 3 of 12 files, 1.0 MB of 40 MB");

        // Start-up: catching up, until its first sync has files to move (it is syncing then).
        let d = running(status(State::Starting));
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Busy);
        assert_eq!(status_line(&v), "Catching up…");
        let mut s = status(State::Syncing);
        s.progress = Some(Progress {
            files_done: 1_234,
            files_total: 19_000,
            bytes_done: 0,
            bytes_total: 0,
        });
        let d = running(s);
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Busy);
        assert_eq!(status_line(&v), "Syncing 1,234 of 19,000 files");

        // A share with items waiting: busy. All of them on their way to its owner's server:
        // this computer is done.
        let mut share = status(State::Idle);
        share.sharer = Some("tom.example".into());
        share.path = "/home/anna/Homebase/Shared/tom.example".into();
        share.pending = 3;
        let d = Daemon::Running(with_share(share.clone()));
        assert_eq!(look(&view(&d, &[])), Look::Busy);
        share.on_their_way = 3;
        let d = Daemon::Running(with_share(share));
        assert_eq!(look(&view(&d, &[])), Look::UpToDate);
    }

    #[test]
    fn paused_offers_resume() {
        let mut s = status(State::Paused);
        s.paused_until = Some(NOW + 3 * 3600);
        let d = running(s);
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Quiet);
        assert_eq!(status_line(&v), "Paused · syncing again in 3 h");
        let a = actions(&menu(&v));
        assert!(a.contains(&Action::Resume));
        assert!(!a.contains(&Action::Pause) && !a.contains(&Action::SyncNow));
    }

    /// Paused while the identity refuses this computer: the refusal shows, with Log in again,
    /// and it can still be resumed.
    #[test]
    fn paused_and_refused_shows_the_refusal() {
        let mut s = status(State::Paused);
        s.refused_paused = true;
        let d = running(s);
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Attention);
        assert_eq!(
            status_line(&v),
            "Paused · log in again to authorize this computer"
        );
        let a = actions(&menu(&v));
        assert!(a.contains(&Action::LogInAgain) && a.contains(&Action::Resume));
        assert!(!a.contains(&Action::SyncNow));
    }

    #[test]
    fn what_needs_the_user_shows() {
        let mut s = status(State::Idle);
        s.held_deletes = Some(HeldDeletes {
            here: 100,
            remotely: 20,
            unfinished: 0,
            examples: vec![],
            token: "t".into(),
        });
        s.recent = vec![Note {
            at: NOW - 60,
            text: "report.docx: edited on two devices".into(),
        }];
        let d = running(s);
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Attention);
        let m = menu(&v);
        assert!(m.contains(&Item::Action(
            Action::ReviewDeletions,
            "Review 120 deletions…".into()
        )));
        assert!(m.iter().any(
            |i| matches!(i, Item::Submenu(t, inner) if t == "Problems (1)" && inner.len() == 1)
        ));
        // The account's own notes too, newest first.
        let Daemon::Running(mut both) = d else {
            panic!("running");
        };
        let mut account = hbsync_app::protocol::AccountStatus::new(&"anna.example.com".into());
        account.recent = vec![Note {
            at: NOW - 30,
            text: "Restoring from Recently deleted failed".into(),
        }];
        both.accounts.push(account);
        let d = Daemon::Running(both);
        let m = menu(&view(&d, &[]));
        let problems = m.iter().find_map(|i| match i {
            Item::Submenu(t, inner) if t == "Problems (2)" => Some(inner.clone()),
            _ => None,
        });
        let first = problems.and_then(|p| p.first().cloned());
        assert!(
            matches!(&first, Some(Item::Label(l)) if l.starts_with("Restoring")),
            "{first:?}"
        );

        let d = running(status(State::Denied));
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::Attention);
        assert!(actions(&menu(&v)).contains(&Action::LogInAgain));
    }

    /// A refusal says what to do, in the status line and the notification alike, and why
    /// where it is known: the private drive's key missing.
    #[test]
    fn a_refusal_says_to_log_in_again_and_why() {
        let mut s = status(State::Denied);
        s.error = Some("denied: 401".into());
        let mut keyless = s.clone();
        keyless.lacks_key = true;
        let menu = ". Log in again… is in the menu.";
        for (folder, key) in [(&s, false), (&keyless, true)] {
            let d = running(folder.clone());
            assert_eq!(status_line(&view(&d, &[])), words::refused(key));
        }
        assert_eq!(refused_notice(false), words::refused(false) + menu);
        assert_eq!(refused_notice(true), words::refused(true) + menu);
    }

    /// A login from before private drives is asked to log in again while it still syncs.
    #[test]
    fn a_login_without_the_zero_knowledge_key_offers_logging_in_again() {
        let synced = running(status(State::Idle));
        assert!(!actions(&menu(&view(&synced, &[]))).contains(&Action::LogInAgain));
        let Daemon::Running(mut s) = synced else {
            unreachable!()
        };
        let mut account = AccountStatus::new(&"anna.example.com".into());
        account.login_without_key = true;
        s.accounts.push(account);
        let d = Daemon::Running(s);
        let v = view(&d, &[]);
        assert_eq!(look(&v), Look::UpToDate);
        assert!(actions(&menu(&v)).contains(&Action::LogInAgain));
    }

    /// The icon shows the most urgent folder's look.
    #[test]
    fn the_most_urgent_folder_sets_the_look() {
        let mut held = status(State::Idle);
        held.path = PathBuf::from("/home/anna/Documents");
        held.held_deletes = Some(HeldDeletes {
            here: 60,
            remotely: 0,
            unfinished: 0,
            examples: Vec::new(),
            token: "t".into(),
        });
        let d = Daemon::Running(Box::new(DaemonStatus {
            version: hbsync_app::VERSION.into(),
            accounts: Vec::new(),
            folders: vec![status(State::Idle), held],
        }));
        assert_eq!(look(&view(&d, &[])), Look::Attention);
        assert_eq!(
            d.most_urgent().map(|f| f.path.clone()),
            Some(PathBuf::from("/home/anna/Documents")),
            "the status line tells of the folder that needs the user"
        );
        assert_eq!(
            d.status().map(|s| s.path.clone()),
            Some(PathBuf::from("/home/anna/Homebase")),
            "the menu shows the main folder"
        );
    }

    #[test]
    fn recently_synced_entries() {
        let recent = vec![
            Synced {
                at: NOW - 30,
                kind: SyncedKind::Uploaded,
                path: "Docs/report.txt".into(),
                files: 1,
                bytes: 10,
            },
            Synced {
                at: NOW - 7200,
                kind: SyncedKind::Downloaded,
                path: "Photos/2024".into(),
                files: 312,
                bytes: 1_000_000,
            },
            Synced {
                at: NOW - 60,
                kind: SyncedKind::DeletedLocally,
                path: "old.txt".into(),
                files: 1,
                bytes: 0,
            },
        ];
        let recent: Vec<RecentItem> = recent
            .into_iter()
            .map(|synced| RecentItem {
                folder: PathBuf::from("/home/anna/Homebase"),
                main: true,
                synced,
            })
            .collect();
        let d = running(status(State::Idle));
        let v = view(&d, &recent);
        let m = menu(&v);
        assert!(
            m.contains(&Item::Action(
                Action::RecentlyDeleted,
                "Recently deleted…".into()
            )),
            "{m:?}"
        );
        assert!(
            m.contains(&Item::Action(
                Action::OpenOnline("https://anna.example.com/apps/chat/#filesync".into()),
                "Browse files online".into()
            )),
            "{m:?}"
        );
        let Some(Item::Submenu(_, entries)) = m
            .iter()
            .find(|i| matches!(i, Item::Submenu(t, _) if t == "Recently synced"))
        else {
            panic!("{m:?}")
        };
        assert_eq!(
            entries[0],
            Item::Action(
                Action::Reveal(PathBuf::from("/home/anna/Homebase/Docs/report.txt")),
                "report.txt · uploaded · just now".into()
            )
        );
        assert_eq!(
            entries[1],
            Item::Action(
                Action::Reveal(PathBuf::from("/home/anna/Homebase/Photos/2024")),
                "Photos/2024 · 312 files downloaded · 2 h ago".into()
            )
        );
        assert!(
            matches!(&entries[2], Item::Label(_)),
            "a delete can't be shown"
        );
    }

    #[test]
    fn long_text_is_cut_in_the_middle() {
        let long = format!("Problem: {}", "x".repeat(100));
        let c = cut(&long);
        assert_eq!(c.chars().count(), WIDTH);
        assert!(c.starts_with("Problem: ") && c.contains('…'));
    }

    #[test]
    fn an_update_asks_for_a_restart() {
        let daemon = Daemon::NotSetUp;
        let mut v = view(&daemon, &[]);
        assert!(!actions(&menu(&v)).contains(&Action::Restart));
        v.updated = true;
        assert_eq!(
            menu(&v)[1],
            Item::Action(
                Action::Restart,
                format!("Restart {APP_NAME} to finish the update")
            )
        );
    }

    /// A tray replaced on disk restarts into the update by itself once it has settled, unless
    /// that would cut something off: a sync under way (a pause just asked for too), an emptying
    /// of Recently deleted, a daemon being started, a login waiting for the browser, a tray in
    /// use.
    #[test]
    fn an_update_goes_live_by_itself_when_nothing_is_cut_off() {
        let settled = UPDATE_SETTLES;
        let goes = |daemon: &Daemon| restarts_itself(daemon, settled, false, None);
        let idle = running(status(State::Idle));
        assert!(goes(&idle));
        for at_rest in [State::Offline, State::Failing, State::Denied] {
            assert!(goes(&running(status(at_rest))), "{at_rest:?}");
        }
        assert!(goes(&Daemon::Stopped) && goes(&Daemon::NotSetUp));
        for working in [State::Starting, State::Syncing, State::Paused] {
            assert!(!goes(&running(status(working))), "{working:?}");
            // One folder of several is enough.
            assert!(!goes(&Daemon::Running(with_share(status(working)))));
        }
        assert!(!goes(&Daemon::Starting(None)), "being started");
        let unanswered = Daemon::Starting(Some("it didn't answer".into()));
        assert!(!goes(&unanswered), "it may be syncing");
        assert!(!goes(&emptying()), "Recently deleted");

        let just_now = settled - Duration::from_secs(1);
        assert!(
            !restarts_itself(&idle, just_now, false, None),
            "not settled"
        );
        assert!(!restarts_itself(&idle, settled, true, None), "busy");
        let lately = Some(IN_USE - Duration::from_secs(1));
        assert!(!restarts_itself(&idle, settled, false, lately), "in use");
        assert!(restarts_itself(&idle, settled, false, Some(IN_USE)));
    }
}
