//! Homebase Filesync in the tray (the menu bar on macOS): what the daemon does, at a glance, and
//! what to do about it. It keeps the daemon running while a folder is set up, unless syncing was
//! stopped on purpose; quitting it asks whether the daemon goes on syncing. Logging in and
//! reviewing held deletes happen in pages it serves to the browser (`pages`).

// No console window.
#![cfg_attr(windows, windows_subsystem = "windows")]

mod icons;
mod model;
mod os;
mod pages;
mod poll;

use std::collections::HashMap;
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hbsync_app::lock::{InstanceLock, LockError};
use hbsync_app::protocol::{DaemonControl, Pause, RecentItem, SharesFolder};
use hbsync_app::{APP_NAME, Paths, autostart, control, shell, words};
use hbsync_app::{FolderStatus, State};
use tray_icon::menu::{
    CheckMenuItem, Menu, MenuEvent, MenuId, MenuItem, PredefinedMenuItem, Submenu,
};
use tray_icon::{Icon, TrayIcon, TrayIconBuilder};

use model::{Action, Daemon, Item, Look, View};
use pages::Pages;

/// What reaches the tray's main thread.
#[derive(Debug)]
pub enum Event {
    /// The watcher's latest look at the daemon, the recently synced list, and the program
    /// that replaced this one on disk ([`os::replacement`]), with when it was found.
    Daemon(Daemon, Vec<RecentItem>, Option<(PathBuf, Instant)>),
    Menu(MenuId),
    /// The login page wants a folder chosen (the OS's picker runs on the main thread).
    PickFolder,
    /// Something changed: look again soon.
    Wake,
    /// Starting at login is now on (or off).
    StartAtLogin(bool),
    Exit,
}

/// Sends an [`Event`] to the main thread, from any thread.
pub type Sender = Arc<dyn Fn(Event) + Send + Sync>;

const PROGRAM: &str = autostart::TRAY;
/// A notification of one kind at most this often.
const NOTIFY_EVERY: Duration = Duration::from_secs(60);
/// A notification is on its way for this long (its own thread hands it to the desktop): the
/// tray doesn't restart into an update under it.
const NOTICE_SHOWS: Duration = Duration::from_secs(10);

fn main() -> ExitCode {
    if std::env::args().nth(1).as_deref() == Some("--version") {
        println!("{PROGRAM} {}", hbsync_app::VERSION);
        return ExitCode::SUCCESS;
    }
    let paths = match Paths::resolve() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("{PROGRAM}: {e}");
            return ExitCode::FAILURE;
        }
    };
    let _flush = match hbsync_app::logging::init(&paths, PROGRAM) {
        Ok(guard) => guard,
        Err(e) => {
            eprintln!("{PROGRAM}: can't log to {}: {e}", paths.logs.display());
            return ExitCode::FAILURE;
        }
    };
    let _lock = match InstanceLock::acquire_for(&paths, PROGRAM) {
        Ok(lock) => lock,
        // Started again (at logon, by hand): the one running is enough.
        Err(e @ LockError::Held { .. }) => {
            tracing::info!("{e}");
            return ExitCode::SUCCESS;
        }
        Err(e) => {
            tracing::error!("{e}");
            return ExitCode::FAILURE;
        }
    };
    tracing::info!("{PROGRAM} {} started", hbsync_app::VERSION);
    // Closed by an update, it comes back as if it had restarted into it.
    #[cfg(windows)]
    hbsync_app::install::restart_after_update();
    // Restarted into an update: the children of the tray before, the daemon say, are ours.
    #[cfg(target_os = "linux")]
    hbsync_app::adopt_children();
    // Started from a terminal, say: listed as itself, not as the terminal.
    #[cfg(target_os = "linux")]
    hbsync_app::unit::move_to_scope(std::process::id());
    // Before the daemon starts and reads them: entries an earlier version saved for the tray
    // alone, which made macOS ask for the daemon at every logon.
    #[cfg(target_os = "macos")]
    hbsync_app::share_credentials(&paths);
    os::name_notifications();
    if let Some(why) = hbsync_app::install::Install::current().not_settled() {
        os::notify(APP_NAME.into(), format!("To start at login, {why}."));
    }
    // A private instance (HBSYNC_HOME) mustn't replace the launcher of the real one.
    #[cfg(target_os = "linux")]
    if !control::dev_home() {
        std::thread::spawn(|| {
            if let Err(e) = autostart::add_launcher(icons::APP_256) {
                tracing::info!("no launcher: {e}");
            }
        });
    }
    match run(paths) {
        Ok(None) => ExitCode::SUCCESS,
        // Linux, after an update: the new program in this process's place. The lock is
        // released (its file is closed on exec), and the new tray takes it.
        #[cfg(unix)]
        Ok(Some(exe)) => {
            tracing::info!("restarting into {}", exe.display());
            drop(_flush);
            let e = std::os::unix::process::CommandExt::exec(
                std::process::Command::new(&exe).arg(hbsync_app::install::RESTARTED),
            );
            eprintln!("{PROGRAM}: can't restart into {}: {e}", exe.display());
            ExitCode::FAILURE
        }
        #[cfg(not(unix))]
        Ok(Some(_)) => ExitCode::SUCCESS,
        Err(e) => {
            tracing::error!("{e}");
            ExitCode::FAILURE
        }
    }
}

/// The tray's state, on the main thread.
struct App {
    paths: Paths,
    send: Sender,
    wake: mpsc::Sender<poll::Poke>,
    pages: Pages,
    tray: Option<TrayIcon>,
    daemon: Daemon,
    recent: Vec<RecentItem>,
    start_at_login: bool,
    /// The program that replaced this one on disk ([`os::replacement`]), once seen, and since
    /// when: the tray restarts into it by itself once the update has settled and nothing is
    /// cut off ([`model::restarts_itself`]).
    updated: Option<(PathBuf, Instant)>,
    /// Set by Restart: the program to run in this one's place once the loop ends.
    restart: Option<PathBuf>,
    /// When the tray last did something the user asked for, or set a thread to it: a pick in
    /// its menu, a folder given its icon (its pages keep their own: [`Pages::asked`]).
    used: Option<Instant>,
    shown: Shown,
    notified: HashMap<&'static str, Instant>,
    /// The folders told refused ([`FolderStatus::refused`]) since they last synced, each with
    /// whether for want of the private drive's key: told once a reason, not again as their
    /// tries come and go ([`refused_untold`]).
    told_denied: HashMap<PathBuf, bool>,
    /// The folder given its icon and shortcut ([`shell`]) by this run.
    decorated: Option<PathBuf>,
    /// Its folder of shares as the daemon last told of it, given its icon by this run.
    decorated_shares: Option<PathBuf>,
    /// A stop found at the watcher's first look is told; not after restarting into an update
    /// ([`hbsync_app::install::RESTARTED`]).
    tell_stopped: bool,
}

/// What the tray shows now, to change only what changed.
#[derive(Default)]
struct Shown {
    look: Option<Look>,
    tooltip: String,
    items: Vec<Item>,
    /// The menu's entries, in the order [`flatten`] lists the items.
    handles: Vec<Handle>,
    actions: HashMap<MenuId, Action>,
}

enum Handle {
    Item(MenuItem),
    Check(CheckMenuItem),
    Sub(Submenu),
    Separator,
}

impl App {
    fn new(paths: Paths, send: Sender) -> Result<App, Box<dyn std::error::Error>> {
        let pages = Pages::start(paths.clone(), send.clone())?;
        let wake = poll::spawn(paths.clone(), send.clone())?;
        {
            let send = send.clone();
            MenuEvent::set_event_handler(Some(move |e: MenuEvent| send(Event::Menu(e.id))));
        }
        // The icon's own events (a hover, a click) aren't used: taken and dropped, or they
        // would pile up in tray-icon's channel for the tray's life.
        tray_icon::TrayIconEvent::set_event_handler(Some(|_| {}));
        {
            let send = send.clone();
            std::thread::spawn(move || {
                send(Event::StartAtLogin(autostart::installed().unwrap_or(false)));
            });
        }
        Ok(App {
            paths,
            send,
            wake,
            pages,
            tray: None,
            daemon: Daemon::Starting(None),
            recent: Vec::new(),
            // Asked from a thread (the MSIX startup task takes a moment): Event::StartAtLogin.
            start_at_login: false,
            updated: None,
            used: None,
            restart: None,
            shown: Shown::default(),
            notified: HashMap::new(),
            told_denied: HashMap::new(),
            decorated: None,
            decorated_shares: None,
            tell_stopped: !hbsync_app::install::restarted(),
        })
    }

    /// Makes the tray icon: on the main thread, once its event loop runs.
    fn show(&mut self) -> Result<(), Box<dyn std::error::Error>> {
        let look = Look::Quiet;
        let (icon, template) = tray_icon_for(look)?;
        let builder = TrayIconBuilder::new()
            .with_tooltip(APP_NAME)
            .with_menu(Box::new(Menu::new()));
        #[cfg(target_os = "macos")]
        let builder = if template {
            builder.with_icon_templated(icon)
        } else {
            builder.with_icon(icon)
        };
        #[cfg(not(target_os = "macos"))]
        let builder = {
            debug_assert!(!template);
            builder.with_icon(icon)
        };
        self.tray = Some(builder.build()?);
        self.shown.look = Some(look);
        self.render();
        Ok(())
    }

    /// Handles one event; false to end.
    fn handle(&mut self, event: Event) -> bool {
        match event {
            Event::Daemon(daemon, recent, updated) => {
                // Started while syncing is stopped: it asks to be started from the menu.
                if std::mem::take(&mut self.tell_stopped) && daemon == Daemon::Stopped {
                    self.notify_once(
                        "stopped",
                        "Syncing is stopped",
                        "To sync your files again, choose Start syncing in the menu.".into(),
                    );
                }
                self.notices(&daemon);
                // The main folder only: a role folder or the Desktop is the user's own.
                if let Some(s) = daemon.status()
                    && s.is_main()
                {
                    if self.decorated.as_ref() != Some(&s.path) && s.path.is_dir() {
                        // Off this thread: some file managers take their time (PowerShell).
                        let (paths, folder, identity) =
                            (self.paths.clone(), s.path.clone(), s.identity.clone());
                        std::thread::spawn(move || {
                            shell::decorate(&paths, &folder, &identity, icons::FOLDER)
                        });
                        self.used = Some(Instant::now());
                        self.decorated = Some(s.path.clone());
                    }
                    // Its folder of shares, while it is there: an icon of its own. Where it
                    // is no more (renamed, gone), what is left of the icon by that path is
                    // forgotten, and one made again there gets the icon anew.
                    let name = match &s.shares {
                        Some(SharesFolder::At { name }) => Some(name),
                        _ => None,
                    };
                    let at = name.map(|name| s.path.join(name));
                    if at != self.decorated_shares {
                        let was = std::mem::replace(&mut self.decorated_shares, at);
                        self.used = Some(Instant::now());
                        let (paths, folder, identity, name) = (
                            self.paths.clone(),
                            s.path.clone(),
                            s.identity.clone(),
                            name.cloned(),
                        );
                        std::thread::spawn(move || {
                            if let Some(was) = was {
                                shell::forget_shares(&paths, &folder, &was);
                            }
                            if let Some(name) = name {
                                let icons = icons::SHARES;
                                shell::decorate_shares(&paths, &folder, &identity, &name, icons);
                            }
                        });
                    }
                }
                self.pages.set_status(daemon.held_or_main().cloned());
                self.updated = updated;
                self.daemon = daemon;
                self.recent = recent;
                // Not a tray that is quitting (its icon gone, the watcher still to end).
                if let Some((_, since)) = &self.updated
                    && self.tray.is_some()
                    && os::updates_whole()
                {
                    let told = |at: &Instant| at.elapsed() < NOTICE_SHOWS;
                    let busy = self.pages.busy().is_some() || self.notified.values().any(told);
                    let used = self.used.map(|at| at.elapsed());
                    let used = used.into_iter().chain(self.pages.asked()).min();
                    if model::restarts_itself(&self.daemon, since.elapsed(), busy, used)
                        && !self.restart_into_update()
                    {
                        return false;
                    }
                }
            }
            Event::Menu(id) => {
                if let Some(action) = self.shown.actions.get(&id).cloned() {
                    self.used = Some(Instant::now());
                    return self.act(action);
                }
            }
            Event::PickFolder => {
                let home = hbsync_app::paths::home().unwrap_or_default();
                let picked = os::pick_folder("Choose the folder to sync", &home);
                self.pages.picked(picked);
            }
            Event::Wake => {
                let _ = self.wake.send(poll::Poke::Look);
            }
            Event::StartAtLogin(on) => self.start_at_login = on,
            Event::Exit => return false,
        }
        self.render();
        true
    }

    fn status(&self) -> Option<&FolderStatus> {
        self.daemon.status()
    }

    fn act(&mut self, action: Action) -> bool {
        tracing::info!("menu: {action:?}");
        match action {
            Action::LogIn => {
                self.pages.prepare_setup("", None);
                os::open(self.pages.url("setup"));
            }
            Action::LogInAgain => {
                // A refused login is set up again (which asks for the drive too); one from
                // before private drives, still accepted, has only the login replaced.
                let mut page = "setup";
                if let Some(s) = self.status() {
                    if !s.refused() && self.daemon.login_without_key(&s.identity) {
                        page = "login";
                    }
                    let (identity, folder) = (s.identity.clone(), s.path.clone());
                    self.pages.prepare_setup(&identity, Some(folder));
                }
                os::open(self.pages.url(page));
            }
            // The owner's approval of what the app lacks to read what others share, or to
            // change it: asked on the page that follows along, as a login is (one at a time;
            // it can be started over).
            Action::Approve => {
                if let Some(s) = self.status() {
                    let (identity, folder) = (s.identity.clone(), s.path.clone());
                    self.pages.prepare_setup(&identity, Some(folder));
                }
                os::open(self.pages.url("approve"));
            }
            Action::OpenFolder => {
                let folder = match self.status() {
                    Some(s) => Some(s.path.clone()),
                    None => control::configured(&self.paths)
                        .ok()
                        .flatten()
                        .map(|r| r.folder),
                };
                if let Some(folder) = folder {
                    os::open(folder);
                }
            }
            Action::OpenOnline(url) => os::open(url),
            Action::Reveal(path) => {
                std::thread::spawn(move || os::reveal(&path));
            }
            Action::PauseFor(secs) => {
                self.send_control(DaemonControl::Pause(Pause::ending_at(words::now() + secs)))
            }
            Action::Pause => self.send_control(DaemonControl::Pause(Pause::UNTIL_RESUMED)),
            Action::Resume => self.send_control(DaemonControl::Resume),
            Action::SyncNow => self.send_control(DaemonControl::SyncNow),
            Action::ReviewDeletions => os::open(self.pages.url("deletions")),
            Action::RecentlyDeleted => os::open(self.pages.url("deleted")),
            Action::Folders => os::open(self.pages.url("folders")),
            Action::StartAtLogin => {
                let (on, send) = (!self.start_at_login, self.send.clone());
                std::thread::spawn(move || {
                    let result = if on {
                        autostart::logon_program().and_then(|exe| autostart::install(&exe))
                    } else {
                        autostart::uninstall()
                    };
                    if let Err(e) = result {
                        os::notify("Start at login".into(), e.to_string());
                    }
                    send(Event::StartAtLogin(autostart::installed().unwrap_or(on)));
                });
            }
            Action::LogOut => {
                // Unlinking takes the folder's icon and shortcut off too.
                self.decorated = None;
                self.decorated_shares = None;
                let (paths, send) = (self.paths.clone(), self.send.clone());
                std::thread::spawn(move || {
                    let done = control::log_out(&paths).and_then(|_| control::unlink(&paths));
                    if let Err(e) = done {
                        os::notify("Log out".into(), e.to_string());
                    }
                    send(Event::Wake);
                });
            }
            Action::OpenLogs => os::open(&self.paths.logs),
            Action::Restart => {
                // A login waiting for the browser comes back to this tray's pages.
                if let Some(busy) = self.pages.busy() {
                    os::notify(
                        "Restart".into(),
                        format!("After the login: {}", busy.to_lowercase()),
                    );
                    return true;
                }
                if self.restart_into_update() {
                    // Nothing to restart into after all (its package removed since).
                    let gone = "The new version is no longer on this computer.";
                    os::notify("Restart".into(), gone.into());
                    return true;
                }
                return false;
            }
            Action::StartSyncing => {
                if let Err(e) = control::clear_stopped(&self.paths) {
                    os::notify("Start syncing".into(), e.to_string());
                }
                let _ = self.wake.send(poll::Poke::Look);
            }
            Action::Quit | Action::QuitAndStop => {
                #[cfg(windows)]
                hbsync_app::install::no_restart_after_update();
                // The icon goes at once; the watcher quits after a start in flight (the daemon
                // may first finish a transfer).
                self.tray = None;
                let stop = action == Action::QuitAndStop;
                return self.wake.send(poll::Poke::Quit { stop }).is_ok();
            }
        }
        self.render();
        true
    }

    /// Sends `c` to the daemon from a thread (it may take a moment), then looks again.
    fn send_control(&self, c: DaemonControl) {
        let (paths, send) = (self.paths.clone(), self.send.clone());
        std::thread::spawn(move || {
            if let Err(e) = control::daemon(&paths, c) {
                os::notify(APP_NAME.into(), e.to_string());
            }
            send(Event::Wake);
        });
    }

    fn notices(&mut self, next: &Daemon) {
        for (kind, summary, body) in notices(&self.daemon, next) {
            self.notify_once(kind, summary, body);
        }
        // Told only once shown: one held back (a notification of its kind a moment ago) is
        // told at the next look.
        let refused = refused_untold(next, &mut self.told_denied);
        for (kind, lacks_key, body, folders) in refused_notices(&refused) {
            if self.notify_once(kind, "Log in again", body) {
                let told = folders.into_iter().map(|path| (path, lacks_key));
                self.told_denied.extend(told);
            }
        }
    }

    /// Shows a notification of `kind`, unless one was shown a moment ago; whether it did.
    fn notify_once(&mut self, kind: &'static str, summary: &str, body: String) -> bool {
        if self
            .notified
            .get(kind)
            .is_some_and(|at| at.elapsed() < NOTIFY_EVERY)
        {
            return false;
        }
        self.notified.insert(kind, Instant::now());
        os::notify(summary.into(), body);
        true
    }

    /// Ends this tray for the program that replaced it on disk, which is run in its place once
    /// the loop ends: false, to end it (true with none to run, or none there any more). The
    /// daemon goes on; the new tray restarts it if it's of another build.
    fn restart_into_update(&mut self) -> bool {
        let Some((exe, _)) = self.updated.clone() else {
            return true;
        };
        // Gone since it was found (its package removed): this tray stays. (Asked at every
        // look while so: not worth a line in the log each time.)
        if !exe.is_file() {
            tracing::debug!("{} is no longer there: not restarting", exe.display());
            return true;
        }
        tracing::info!("replaced by an update: restarting into it");
        self.tray = None;
        self.restart = Some(exe);
        false
    }

    /// Brings the icon, tooltip and menu up to date, changing only what changed.
    fn render(&mut self) {
        let Some(tray) = &self.tray else { return };
        let busy = self.pages.busy();
        let view = View {
            daemon: &self.daemon,
            recent: &self.recent,
            start_at_login: self.start_at_login,
            updated: self.updated.is_some(),
            busy,
            now: words::now(),
        };
        let look = model::look(&view);
        if self.shown.look != Some(look) {
            let set = tray_icon_for(look).and_then(|(icon, template)| {
                #[cfg(target_os = "macos")]
                if template {
                    return Ok(tray.set_icon_templated(Some(icon))?);
                }
                debug_assert!(!template || cfg!(target_os = "macos"));
                Ok(tray.set_icon(Some(icon))?)
            });
            if let Err(e) = set {
                tracing::warn!("the icon: {e}");
            }
            self.shown.look = Some(look);
        }
        let tooltip = model::tooltip(&view);
        if self.shown.tooltip != tooltip {
            let _ = tray.set_tooltip(Some(&tooltip));
            self.shown.tooltip = tooltip;
        }
        let items = model::menu(&view);
        if items == self.shown.items {
            return;
        }
        if same_shape(&items, &self.shown.items) {
            // Only texts and ticks changed: those are set, and an open menu stays open.
            let was = flatten(&self.shown.items);
            for ((item, before), handle) in flatten(&items).iter().zip(was).zip(&self.shown.handles)
            {
                if *item == before {
                    continue;
                }
                match (item, handle) {
                    (Item::Label(t) | Item::Action(_, t), Handle::Item(h)) => h.set_text(t),
                    (Item::Check(_, t, on), Handle::Check(h)) => {
                        h.set_text(t);
                        h.set_checked(*on);
                    }
                    (Item::Submenu(t, _), Handle::Sub(h)) => h.set_text(t),
                    _ => {}
                }
            }
        } else {
            let menu = Menu::new();
            let mut handles = Vec::new();
            let mut actions = HashMap::new();
            for item in &items {
                let _ = menu.append(build(item, &mut handles, &mut actions).as_ref());
            }
            tray.set_menu(Some(Box::new(menu)));
            self.shown.handles = handles;
            self.shown.actions = actions;
        }
        self.shown.items = items;
    }
}

/// Notifications for what changed and needs the user, in any folder or account: a new
/// conflict or failure, held deletes. A refused login is told apart ([`refused_untold`]).
fn notices(before: &Daemon, next: &Daemon) -> Vec<(&'static str, &'static str, String)> {
    let (Daemon::Running(before), Daemon::Running(now)) = (before, next) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for now in &now.folders {
        if let Some(before) = before.folders.iter().find(|f| f.path == now.path) {
            out.extend(folder_notices(before, now));
        }
    }
    for now in &now.accounts {
        if let Some(before) = before.accounts.iter().find(|a| a.identity == now.identity) {
            out.extend(problem_notice(
                before.notes_added,
                now.notes_added,
                &now.recent,
            ));
        }
    }
    out
}

/// The folders refused and not in `told` with their reason (whether for want of the private
/// drive's key): `told` keeps those told until they sync (idle, nothing wrong), go, or are
/// refused for the other reason (told again so), all until nothing is set up or syncing stops;
/// the caller adds those it told.
fn refused_untold<'a>(
    next: &'a Daemon,
    told: &mut HashMap<PathBuf, bool>,
) -> Vec<&'a FolderStatus> {
    let now = match next {
        Daemon::Running(now) => now,
        Daemon::NotSetUp | Daemon::Stopped => {
            told.clear();
            return Vec::new();
        }
        Daemon::Starting(_) => return Vec::new(),
    };
    let synced = |f: &FolderStatus| f.state == State::Idle && f.error.is_none();
    let kept = |f: &FolderStatus, key: bool| !synced(f) && (!f.refused() || f.lacks_key == key);
    told.retain(|path, key| now.folders.iter().any(|f| f.path == *path && kept(f, *key)));
    now.folders
        .iter()
        .filter(|f| f.refused() && told.get(&f.path) != Some(&f.lacks_key))
        .collect()
}

/// The notifications for the folders `refused`: one for those refused for want of the
/// private drive's key, one for the others, each in its words, of its own kind (each at most
/// once a minute); with the folders each tells.
fn refused_notices(refused: &[&FolderStatus]) -> Vec<(&'static str, bool, String, Vec<PathBuf>)> {
    [("denied", false), ("denied-key", true)]
        .into_iter()
        .filter_map(|(kind, lacks_key)| {
            let folders: Vec<PathBuf> = (refused.iter())
                .filter(|f| f.lacks_key == lacks_key)
                .map(|f| f.path.clone())
                .collect();
            let body = model::refused_notice(lacks_key);
            (!folders.is_empty()).then_some((kind, lacks_key, body, folders))
        })
        .collect()
}

/// The notice for the notes added since the last look (`before` and `now` counted so far,
/// `recent` newest last), if any.
fn problem_notice(
    before: u64,
    now: u64,
    recent: &[hbsync_app::protocol::Note],
) -> Option<(&'static str, &'static str, String)> {
    let added = now.saturating_sub(before) as usize;
    let fresh = &recent[recent.len().saturating_sub(added)..];
    let first = fresh.first()?;
    let body = match fresh.len() {
        1 => first.text.clone(),
        n => format!("{} (and {} more)", first.text, n - 1),
    };
    Some(("problem", "Something needs a look", body))
}

fn folder_notices(
    before: &FolderStatus,
    now: &FolderStatus,
) -> Vec<(&'static str, &'static str, String)> {
    let mut out = Vec::new();
    out.extend(problem_notice(
        before.notes_added,
        now.notes_added,
        &now.recent,
    ));
    let token = |s: &FolderStatus| s.held_deletes.as_ref().map(|h| h.token.clone());
    if let Some(held) = &now.held_deletes
        && token(before) != token(now)
    {
        out.push((
            "deletes",
            "Deletions to review",
            format!(
                "{} deletions to review, in the menu: nothing is deleted until you answer.",
                held.total()
            ),
        ));
    }
    out
}

/// The tray icon for `look`, and whether it is a template image (macOS).
fn tray_icon_for(look: Look) -> Result<(Icon, bool), Box<dyn std::error::Error>> {
    let (image, template) = icons::tray(look)?;
    Ok((
        Icon::from_rgba(image.pixels, image.width, image.height)?,
        template,
    ))
}

/// The menu entry for `item` (and its children), with its handles in [`flatten`]'s order.
fn build(
    item: &Item,
    handles: &mut Vec<Handle>,
    actions: &mut HashMap<MenuId, Action>,
) -> Box<dyn tray_icon::menu::IsMenuItem> {
    let mut id = |action: &Action| {
        let id = MenuId::new(actions.len().to_string());
        actions.insert(id.clone(), action.clone());
        id
    };
    match item {
        Item::Label(text) => {
            let h = MenuItem::new(text, false, None);
            handles.push(Handle::Item(h.clone()));
            Box::new(h)
        }
        Item::Action(action, text) => {
            let h = MenuItem::with_id(id(action), text, true, None);
            handles.push(Handle::Item(h.clone()));
            Box::new(h)
        }
        Item::Check(action, text, on) => {
            let h = CheckMenuItem::with_id(id(action), text, true, *on, None);
            handles.push(Handle::Check(h.clone()));
            Box::new(h)
        }
        Item::Submenu(text, children) => {
            let h = Submenu::new(text, true);
            handles.push(Handle::Sub(h.clone()));
            for child in children {
                let _ = h.append(build(child, handles, actions).as_ref());
            }
            Box::new(h)
        }
        Item::Separator => {
            handles.push(Handle::Separator);
            Box::new(PredefinedMenuItem::separator())
        }
    }
}

/// The items depth first, as [`build`] makes their handles.
fn flatten(items: &[Item]) -> Vec<&Item> {
    let mut out = Vec::new();
    for item in items {
        out.push(item);
        if let Item::Submenu(_, children) = item {
            out.extend(flatten(children));
        }
    }
    out
}

/// The same entries and actions, whatever their texts: the menu can be updated in place.
fn same_shape(a: &[Item], b: &[Item]) -> bool {
    a.len() == b.len()
        && a.iter().zip(b).all(|pair| match pair {
            (Item::Label(_), Item::Label(_)) | (Item::Separator, Item::Separator) => true,
            (Item::Action(x, _), Item::Action(y, _)) | (Item::Check(x, ..), Item::Check(y, ..)) => {
                x == y
            }
            (Item::Submenu(_, x), Item::Submenu(_, y)) => same_shape(x, y),
            _ => false,
        })
}

/// Linux: the tray (StatusNotifierItem over D-Bus) runs on threads of its own; this thread
/// waits for events.
#[cfg(target_os = "linux")]
fn run(paths: Paths) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    let (tx, rx) = mpsc::channel();
    let tx = std::sync::Mutex::new(tx);
    let send: Sender = Arc::new(move |e| {
        if let Ok(tx) = tx.lock() {
            let _ = tx.send(e);
        }
    });
    let mut app = App::new(paths, send)?;
    app.show()?;
    for event in rx {
        if !app.handle(event) {
            break;
        }
    }
    Ok(app.restart.take())
}

/// Windows and macOS: the tray lives in the main thread's event loop.
#[cfg(not(target_os = "linux"))]
fn run(paths: Paths) -> Result<Option<PathBuf>, Box<dyn std::error::Error>> {
    use tao::event::{Event as TaoEvent, StartCause};
    use tao::event_loop::{ControlFlow, EventLoopBuilder};

    #[allow(unused_mut)]
    let mut event_loop = EventLoopBuilder::<Event>::with_user_event().build();
    // A menu bar app: no Dock icon, no app menu.
    #[cfg(target_os = "macos")]
    {
        use tao::platform::macos::{ActivationPolicy, EventLoopExtMacOS};
        event_loop.set_activation_policy(ActivationPolicy::Accessory);
    }
    let proxy = std::sync::Mutex::new(event_loop.create_proxy());
    let send: Sender = Arc::new(move |e| {
        if let Ok(p) = proxy.lock() {
            let _ = p.send_event(e);
        }
    });
    let mut app = App::new(paths, send)?;
    event_loop.run(move |event, _, flow| {
        *flow = ControlFlow::Wait;
        match event {
            TaoEvent::NewEvents(StartCause::Init) => {
                if let Err(e) = app.show() {
                    tracing::error!("can't show the tray icon: {e}");
                    *flow = ControlFlow::Exit;
                }
            }
            TaoEvent::UserEvent(e) => {
                if !app.handle(e) {
                    *flow = ControlFlow::Exit;
                }
            }
            _ => {}
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes() {
        let a = vec![
            Item::Label("Up to date".into()),
            Item::Submenu(
                "Recently synced".into(),
                vec![Item::Action(Action::OpenFolder, "x".into())],
            ),
        ];
        let mut b = a.clone();
        b[0] = Item::Label("Syncing 3 of 12 files".into());
        assert!(same_shape(&a, &b), "only a text changed");
        b[1] = Item::Submenu(
            "Recently synced".into(),
            vec![Item::Action(Action::SyncNow, "x".into())],
        );
        assert!(!same_shape(&a, &b), "an action changed");
        assert_eq!(flatten(&a).len(), 3);
    }

    /// An account's new notes are noticed as a folder's are: the oldest new one, and how many
    /// more.
    #[test]
    fn an_accounts_new_notes_are_noticed() {
        use hbsync_app::protocol::{AccountStatus, Note};
        let daemon = |added: u64, texts: &[&str]| {
            let mut account = AccountStatus::new(&"anna.example.com".into());
            account.notes_added = added;
            account.recent = texts
                .iter()
                .map(|t| Note {
                    at: 1,
                    text: (*t).into(),
                })
                .collect();
            Daemon::Running(Box::new(hbsync_app::DaemonStatus {
                version: hbsync_app::VERSION.into(),
                accounts: vec![account],
                folders: Vec::new(),
            }))
        };
        let before = daemon(1, &["old"]);
        let now = daemon(3, &["old", "Restoring failed", "a file can't be synced"]);
        let told = notices(&before, &now);
        assert_eq!(told.len(), 1, "{told:?}");
        assert_eq!(told[0].2, "Restoring failed (and 1 more)");
        assert!(notices(&now, &now).is_empty(), "nothing new");
    }

    /// Folders refused for want of the key and for the login are told apart, each in its
    /// words and of its own kind, each folder with the reason it was told.
    #[test]
    fn refusals_are_told_by_their_reason() {
        let folder = |path: &str, lacks_key| {
            let mut f = FolderStatus::new(&"anna.example.com".into(), std::path::Path::new(path));
            (f.state, f.lacks_key) = (State::Denied, lacks_key);
            f
        };
        let (main, documents) = (folder("/h/Homebase", true), folder("/h/Documents", false));
        let told = refused_notices(&[&main, &documents]);
        let said: Vec<_> = told
            .iter()
            .map(|(kind, key, body, folders)| (*kind, *key, body.clone(), folders.clone()))
            .collect();
        assert_eq!(
            said,
            [
                (
                    "denied",
                    false,
                    model::refused_notice(false),
                    vec![documents.path]
                ),
                (
                    "denied-key",
                    true,
                    model::refused_notice(true),
                    vec![main.path]
                ),
            ]
        );
    }

    /// A refused folder is told once, also as first seen: not again until it has synced (not
    /// as its tries come and go), nor while held back; forgotten when gone or stopped, not
    /// while the daemon is being started.
    #[test]
    fn a_refusal_is_told_once_until_the_folder_syncs_again() {
        let daemon = |folders: &[(&str, State, Option<&str>)]| {
            let folders = folders
                .iter()
                .map(|(path, state, error)| {
                    let mut f =
                        FolderStatus::new(&"anna.example.com".into(), std::path::Path::new(path));
                    (f.state, f.error) = (*state, error.map(Into::into));
                    f
                })
                .collect();
            Daemon::Running(Box::new(hbsync_app::DaemonStatus {
                version: hbsync_app::VERSION.into(),
                accounts: Vec::new(),
                folders,
            }))
        };
        let one = |state, error| daemon(&[("/h/Homebase", state, error)]);
        let told = &mut HashMap::new();
        // As the tray does, the notification shown (or not).
        let mut tell = |next: &Daemon, shown: bool| {
            let refused = refused_untold(next, told);
            if shown {
                told.extend(refused.iter().map(|f| (f.path.clone(), f.lacks_key)));
            }
            refused.len()
        };
        let denied = one(State::Denied, Some("refused"));
        assert_eq!(tell(&denied, false), 1, "first seen, held back");
        assert_eq!(tell(&denied, true), 1, "told at the next look");
        assert_eq!(tell(&denied, true), 0);
        // A runner's look an hour on; paused; resumed, what was wrong still shown.
        for (state, error) in [
            (State::Syncing, None),
            (State::Paused, Some("refused")),
            (State::Idle, Some("refused")),
        ] {
            assert_eq!(tell(&one(state, error), true), 0, "{state:?}");
            assert_eq!(tell(&denied, true), 0, "after {state:?}");
        }
        assert_eq!(tell(&one(State::Idle, None), true), 0);
        assert_eq!(tell(&denied, true), 1, "refused after it synced");

        // Refused for another reason: told again, in its words; and back.
        let mut keyless = denied.clone();
        if let Daemon::Running(s) = &mut keyless {
            s.folders[0].lacks_key = true;
        }
        assert_eq!(tell(&keyless, true), 1, "now for the key");
        assert_eq!(tell(&keyless, true), 0);
        assert_eq!(tell(&one(State::Offline, Some("dns")), true), 0);
        assert_eq!(tell(&keyless, true), 0, "the same reason after no answer");
        assert_eq!(tell(&denied, true), 1, "the login again");

        let other = daemon(&[("/h/Documents", State::Denied, Some("refused"))]);
        assert_eq!(tell(&other, true), 1, "another folder");
        assert_eq!(tell(&denied, true), 1, "set up again");
        assert_eq!(tell(&Daemon::Starting(Some("timed out".into())), true), 0);
        assert_eq!(tell(&denied, true), 0, "kept while being started");
        assert_eq!(tell(&Daemon::Stopped, true), 0);
        assert_eq!(tell(&denied, true), 1, "syncing stopped, then started");

        // Paused while refused (before the pause or since): told as refused; resumed and still
        // refused, not told again.
        let mut paused = one(State::Paused, Some("refused"));
        if let Daemon::Running(s) = &mut paused {
            s.folders[0].refused_paused = true;
        }
        assert_eq!(tell(&one(State::Idle, None), true), 0);
        assert_eq!(tell(&paused, true), 1, "refused while paused");
        assert_eq!(tell(&paused, true), 0);
        assert_eq!(tell(&denied, true), 0, "resumed, still refused");
    }
}
