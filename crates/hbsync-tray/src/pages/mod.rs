//! The tray's pages, served on `127.0.0.1` and opened in the browser: logging in and choosing
//! the folder (the identity's approval happens in the browser anyway), and reviewing held
//! deletes. Every path starts with a random secret, so only the tray's own links reach them.

use std::collections::HashMap;
use std::net::{TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hbsync_app::control;
use hbsync_app::local_http::{escape, read_request, redirect, respond};
use hbsync_app::protocol::AccountControl;
use hbsync_app::setup::{self, Refusal};
use hbsync_app::words;
use hbsync_app::{APP_NAME, FolderStatus};
use hbsync_app::{Config, Paths};

use crate::{Event, Sender};

mod deleted;
mod folders;
mod login;

#[derive(Debug, Clone, PartialEq)]
enum Phase {
    Form,
    /// Waiting for the identity's approval, then setting up.
    Connecting,
    Done(Result<String, String>),
}

#[derive(Debug)]
struct Shared {
    identity: String,
    folder: Option<PathBuf>,
    /// The OS's folder picker is open.
    picking: bool,
    /// Asked to merge a folder with files in it.
    merge_asked: bool,
    error: Option<String>,
    phase: Phase,
    /// What goes on in the browser isn't a login: the owner is asked to let the app read
    /// what others share with them (the page that follows along says so).
    approval: bool,
    /// Gives up the login in progress (starting over): set, that login's outcome is ignored.
    cancel: Option<Arc<AtomicBool>>,
    /// A page of the identity's owner app the login goes on to (giving the app its drive
    /// back): where the page that follows along sends the browser, once.
    owner_page: Option<String>,
    /// The daemon's latest status, for the deletes page.
    status: Option<FolderStatus>,
    /// When one of the pages was last asked for.
    asked: Option<Instant>,
}

impl Shared {
    /// The form, fresh.
    fn clear_form(&mut self) {
        self.phase = Phase::Form;
        self.approval = false;
        self.owner_page = None;
        self.error = None;
        self.merge_asked = false;
    }

    /// The folder chosen, or the default one.
    fn folder(&self) -> Option<PathBuf> {
        self.folder.clone().or_else(|| setup::default_folder().ok())
    }
}

/// The pages' server.
#[derive(Debug, Clone)]
pub(crate) struct Pages {
    base: String,
    shared: Arc<Mutex<Shared>>,
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

impl Pages {
    /// Starts serving on a free port.
    pub(crate) fn start(paths: Paths, send: Sender) -> std::io::Result<Pages> {
        Self::start_with(paths, send, folders::OwnFolders::Os)
    }

    /// [`Pages::start`], the user's own folders taken from `own`.
    fn start_with(paths: Paths, send: Sender, own: folders::OwnFolders) -> std::io::Result<Pages> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let secret = uuid::Uuid::new_v4().simple().to_string();
        let base = format!(
            "http://127.0.0.1:{}/{secret}",
            listener.local_addr()?.port()
        );
        let pages = Pages {
            base,
            shared: Arc::new(Mutex::new(Shared {
                identity: String::new(),
                folder: None,
                picking: false,
                merge_asked: false,
                error: None,
                phase: Phase::Form,
                cancel: None,
                approval: false,
                owner_page: None,
                status: None,
                asked: None,
            })),
        };
        let server = Server {
            pages: pages.clone(),
            secret,
            paths,
            send,
            own,
            counting: Default::default(),
        };
        std::thread::Builder::new()
            .name("hbsync-tray-pages".into())
            .spawn(move || {
                for stream in listener.incoming().flatten() {
                    let server = server.clone();
                    std::thread::spawn(move || {
                        if let Err(e) = server.serve(stream) {
                            tracing::debug!("a page request failed: {e}");
                        }
                    });
                }
            })?;
        Ok(pages)
    }

    /// The URL of `page` (`setup`, `deletions`).
    pub(crate) fn url(&self, page: &str) -> String {
        format!("{}/{page}", self.base)
    }

    /// Opens the login page, with `identity` and `folder` filled in (logging in again). A login
    /// waiting for approval goes on (its page offers to start over).
    pub(crate) fn prepare_setup(&self, identity: &str, folder: Option<PathBuf>) {
        let mut s = lock(&self.shared);
        if s.phase != Phase::Connecting {
            s.clear_form();
        }
        if !identity.is_empty() {
            s.identity = identity.to_owned();
        }
        if folder.is_some() {
            s.folder = folder;
        }
    }

    /// Gives up the login in progress, if any, and shows the form again.
    fn start_over(&self) {
        let mut s = lock(&self.shared);
        if let Some(cancel) = s.cancel.take() {
            cancel.store(true, Ordering::Relaxed);
        }
        s.clear_form();
    }

    /// Something the tray shows while a login goes on.
    pub(crate) fn busy(&self) -> Option<&'static str> {
        (lock(&self.shared).phase == Phase::Connecting)
            .then_some("Waiting for your approval in the browser…")
    }

    pub(crate) fn set_status(&self, status: Option<FolderStatus>) {
        lock(&self.shared).status = status;
    }

    /// How long ago one of the pages was last asked for, if any was.
    pub(crate) fn asked(&self) -> Option<Duration> {
        lock(&self.shared).asked.map(|at| at.elapsed())
    }
}

#[derive(Clone)]
struct Server {
    pages: Pages,
    secret: String,
    paths: Paths,
    send: Sender,
    /// Where the user's own folders are, for the folders page.
    own: folders::OwnFolders,
    /// The folders being counted for the folders page.
    counting: folders::Counting,
}

impl Server {
    fn serve(&self, mut stream: TcpStream) -> std::io::Result<()> {
        let Some(request) = read_request(&mut stream)? else {
            return respond(&mut stream, 400, "text/plain", b"bad request");
        };
        let prefix = format!("/{}/", self.secret);
        let Some(page) = request.path.strip_prefix(&prefix) else {
            return respond(&mut stream, 404, "text/plain", b"not here");
        };
        lock(&self.pages.shared).asked = Some(Instant::now());
        match (request.method.as_str(), page) {
            ("GET", "app-icon.png") => {
                respond(&mut stream, 200, "image/png", crate::icons::APP_256)
            }
            // While a login goes on, the page that follows along (and the owner page it goes
            // on to): the tray opens this one.
            ("GET", "setup") if lock(&self.pages.shared).phase != Phase::Form => {
                redirect(&mut stream, &self.pages.url("setup/done"))
            }
            ("GET", "setup") => self.html(&mut stream, self.setup_page()),
            // Signing in again (the tray opens it), unless a login goes on already.
            ("GET", "login") => redirect(&mut stream, &self.start_login()),
            // The owner's approval of reading what others share (the tray opens it), likewise.
            ("GET", "approve") => redirect(&mut stream, &self.start_approval()),
            ("POST", "approve/again") => {
                self.pages.start_over();
                (self.send)(Event::Wake);
                redirect(&mut stream, &self.pages.url("approve"))
            }
            ("POST", "setup/folder") => {
                self.choose_folder(&request.form);
                redirect(&mut stream, &self.pages.url("setup"))
            }
            ("POST", "setup") => match self.start_setup(&request.form) {
                Some(url) => redirect(&mut stream, &url),
                None => self.html(&mut stream, self.setup_page()),
            },
            ("GET", "setup/done") => {
                let owner_page = lock(&self.pages.shared).owner_page.take();
                match owner_page {
                    Some(url) => redirect(&mut stream, &url),
                    None => self.html(&mut stream, self.done_page()),
                }
            }
            ("POST", "setup/again") => {
                self.pages.start_over();
                (self.send)(Event::Wake);
                redirect(&mut stream, &self.pages.url("setup"))
            }
            ("GET", "deletions") => self.html(&mut stream, self.deletions_page()),
            ("POST", "deletions") => {
                let said = self.confirm_deletes(&request.form);
                self.html(
                    &mut stream,
                    format!("<h1>Deletions</h1><p>{}</p>", escape(&said)),
                )
            }
            ("GET", "folders") => self.html(&mut stream, self.folders_page(None)),
            ("POST", "folders/add") => {
                let said = self.change_folder(&request.form, true);
                self.html(&mut stream, self.folders_page(Some(&said)))
            }
            ("POST", "folders/rename") => {
                let said = self.rename_desktop(&request.form);
                self.html(&mut stream, self.folders_page(Some(&said)))
            }
            ("POST", "folders/remove") => {
                let said = self.change_folder(&request.form, false);
                self.html(&mut stream, self.folders_page(Some(&said)))
            }
            ("GET", "deleted") => self.html(&mut stream, self.deleted_page()),
            ("POST", "deleted/restore") => {
                let said = self.restore(&request.form);
                self.html(&mut stream, self.deleted_said(&said))
            }
            ("POST", "deleted/empty") => self.html(&mut stream, self.empty_page(&request.form)),
            ("POST", "deleted/empty/yes") => {
                let said = self.empty(&request.form);
                self.html(&mut stream, self.deleted_said(&said))
            }
            _ => respond(&mut stream, 404, "text/plain", b"not here"),
        }
    }

    fn html(&self, stream: &mut TcpStream, body: String) -> std::io::Result<()> {
        let page = frame(&self.pages.url("app-icon.png"), &body);
        respond(stream, 200, "text/html; charset=utf-8", page.as_bytes())
    }
}

/// A page in Homebase's look (design manual v2: the purple to blue gradient, Montserrat where
/// installed). Nothing is loaded from elsewhere.
fn frame(icon: &str, body: &str) -> String {
    format!(
        "<!doctype html><html lang=en><meta charset=utf-8>\
         <meta name=viewport content=\"width=device-width, initial-scale=1\">\
         <title>{APP_NAME}</title><link rel=icon href=\"{icon}\">\
         <style>{STYLE}</style>\
         <header><img src=\"{icon}\" alt=\"\"><span>{APP_NAME}</span></header>\
         <main>{body}</main></html>"
    )
}

const STYLE: &str = "\
:root{--purple:#603e90;--blue:#425985;--ink:#1d1d1b;--magenta:#eb00eb}\
*{box-sizing:border-box}\
body{margin:0;font:16px/1.5 Montserrat,'Open Sans',system-ui,sans-serif;color:var(--ink);\
background:#f4f2f8}\
header{display:flex;align-items:center;gap:12px;padding:20px 32px;color:#fff;font-weight:600;\
background:linear-gradient(120deg,var(--purple),var(--blue))}\
header img{width:36px;height:36px;border-radius:8px}\
main{max-width:560px;margin:32px auto;padding:32px;background:#fff;border-radius:16px;\
box-shadow:0 2px 12px rgba(0,0,0,.08)}\
h1{font-weight:600;font-size:24px;margin:0 0 12px}\
label{display:block;margin:20px 0 6px;font-weight:600}\
label.check{font-weight:400}\
input:not([type]),input[type=text]{width:100%;padding:10px 12px;font:inherit;\
border:1px solid #c9c3d6;border-radius:8px}\
.folder{display:flex;gap:12px;align-items:center}\
.folder code{flex:1;padding:10px 12px;background:#f4f2f8;border-radius:8px;overflow-wrap:anywhere}\
button{margin-top:24px;padding:10px 24px;font:inherit;font-weight:600;color:#fff;border:0;\
border-radius:999px;background:var(--purple);cursor:pointer}\
button.secondary{margin:0;color:var(--purple);background:#fff;border:1px solid var(--purple)}\
button.enter{position:absolute;left:-10000px}\
.error{color:#a0006e;background:#fde7f8;padding:10px 12px;border-radius:8px}\
.small{color:#666;font-size:14px}\
ul.deleted{padding:0;list-style:none}\
ul.deleted li{padding:8px 0;border-bottom:1px solid #eee;overflow-wrap:anywhere}\
ul.deleted button{margin-left:8px;padding:4px 14px}";

#[cfg(test)]
mod tests {
    use std::io::{Read, Write};

    use super::*;

    type R = Result<(), Box<dyn std::error::Error>>;

    /// Sends a request to the pages, returns the whole answer (failing, not hanging, if they
    /// don't answer).
    fn request(url: &str, method: &str, form: &str) -> std::io::Result<String> {
        let rest = url.trim_start_matches("http://");
        let (host, path) = rest.split_once('/').unwrap_or((rest, ""));
        let mut s = TcpStream::connect(host)?;
        s.set_read_timeout(Some(Duration::from_secs(10)))?;
        write!(
            s,
            "{method} /{path} HTTP/1.1\r\nHost: {host}\r\nContent-Length: {}\r\n\r\n{form}",
            form.len()
        )?;
        let mut out = String::new();
        s.read_to_string(&mut out)?;
        Ok(out)
    }

    #[test]
    fn the_login_page_starts_nothing_until_the_form_is_right() -> R {
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("Mine");
        std::fs::create_dir(&folder)?;
        std::fs::write(folder.join("notes.txt"), "x")?;
        let send: Sender = Arc::new(|_| {});
        let pages = Pages::start(Paths::under(&dir.path().join("home")), send)?;
        pages.prepare_setup("", Some(folder.clone()));
        let nothing_started = || {
            let s = lock(&pages.shared);
            s.phase == Phase::Form && s.cancel.is_none()
        };

        let page = request(&pages.url("setup"), "POST", "identity=anna")?;
        assert!(page.contains("value=\"anna\""), "kept what was typed");
        // Enter in the address submits with the form's first button: Continue, not Change….
        let (_, form) = page.split_once("<form").ok_or("no form")?;
        let first = form.split("<button").nth(1).ok_or("no button")?;
        assert!(first.starts_with(" class=enter"), "{form}");
        assert!(first.contains(">Continue</button>"), "{form}");
        let choose = format!("formaction=\"{}\"", pages.url("setup/folder"));
        assert!(form.contains(&choose), "{form}");
        assert_eq!(
            lock(&pages.shared)
                .error
                .as_deref()
                .map(|e| e.contains("look like")),
            Some(true)
        );
        assert!(nothing_started());

        request(&pages.url("setup"), "POST", "identity=anna.example.com")?;
        assert!(lock(&pages.shared).merge_asked);
        assert!(nothing_started());
        // A new login starts with a clean form.
        pages.prepare_setup("", None);
        assert!(!lock(&pages.shared).merge_asked);
        Ok(())
    }

    #[test]
    fn the_folders_page_lists_the_roles_once_logged_in() -> R {
        let dir = tempfile::tempdir()?;
        let send: Sender = Arc::new(|_| {});
        let paths = Paths::under(&dir.path().join("home"));
        // (Its own folders under the test's: the page counts what they hold, and this
        // computer's real Pictures, Music and Videos aren't the test's to read, #613.)
        let own = folders::OwnFolders::Under(dir.path().join("own"));
        std::fs::create_dir_all(dir.path().join("own/Pictures/2026"))?;
        std::fs::write(dir.path().join("own/Pictures/2026/a.jpg"), "12345")?;
        let pages = Pages::start_with(paths.clone(), send, own)?;
        let page = request(&pages.url("folders"), "GET", "")?;
        assert!(page.contains("Log in to Homebase first"), "{page}");

        std::fs::create_dir_all(&paths.config)?;
        Config::update_for_test(&paths.config_file(), |c| {
            c.roots.push(hbsync_app::Root::main(
                &"anna.example.com".into(),
                &dir.path().join("Homebase"),
            ))
        })?;
        let page = request(&pages.url("folders"), "GET", "")?;
        for role in hbsync_types::Role::ALL {
            assert!(page.contains(role.name()), "{role:?}: {page}");
        }
        assert!(
            page.contains("1 files, 5 bytes"),
            "Pictures counted: {page}"
        );
        assert!(page.contains("Not recommended"), "Downloads");
        // Only roles it knows; nothing set up on this computer's real folders here.
        let page = request(&pages.url("folders/add"), "POST", "role=papers")?;
        assert!(page.contains("Nothing changed"), "{page}");
        Ok(())
    }

    /// The Desktop synced is shown with its folder's name on the drive to change (the name its
    /// first sync gives it, until that has made the folder there) and Stop syncing; renamed
    /// from the page as `hbsync add desktop --name` renames it (a name the drive won't take
    /// refused, the name it has there already nothing to do), with no daemon running it is
    /// named so at its start.
    #[test]
    fn the_desktop_is_renamed_from_the_folders_page() -> R {
        let dir = tempfile::tempdir()?;
        let send: Sender = Arc::new(|_| {});
        let paths = Paths::under(&dir.path().join("home"));
        let own = folders::OwnFolders::Under(dir.path().join("own"));
        let pages = Pages::start_with(paths.clone(), send, own)?;
        let a: hbsync_app::Identity = "anna.example.com".into();
        let (main, desk) = (dir.path().join("Homebase"), dir.path().join("Desk"));
        std::fs::create_dir_all(&main)?;
        std::fs::create_dir_all(&desk)?;
        std::fs::create_dir_all(&paths.config)?;
        let add = |root, name| hbsync_app::folders::add(&paths, &root, name, false).map(drop);
        add(hbsync_app::Root::main(&a, &main), None).map_err(|e| e.to_string())?;
        let top = hbsync_types::NodeId::new();
        add(hbsync_app::Root::desktop(&a, &desk, top), Some("Laptop"))
            .map_err(|e| e.to_string())?;
        // Just added, its folder not on the drive yet: the name its first sync gives it, not
        // an empty box.
        let page = request(&pages.url("folders"), "GET", "")?;
        assert!(page.contains("value=\"Laptop\""), "{page}");
        // Renamed on another computer, as the drive has it.
        hbsync_app::folders::put_desktops(&paths.account_db(&a), &[(top, "Old laptop")])?;

        let page = request(&pages.url("folders"), "GET", "")?;
        assert!(
            page.contains("folders/rename") && page.contains("Stop syncing"),
            "{page}"
        );
        assert!(page.contains(&desk.display().to_string()), "{page}");
        assert!(page.contains("value=\"Old laptop\""), "{page}");

        let page = request(&pages.url("folders/rename"), "POST", "name=Work%2Flaptop")?;
        assert!(page.contains("can't name"), "{page}");
        let page = request(&pages.url("folders/rename"), "POST", "name=Old+laptop")?;
        assert!(page.contains("named Old laptop already"), "{page}");
        let page = request(&pages.url("folders/rename"), "POST", "name=Work+laptop")?;
        assert!(page.contains("named Work laptop once"), "{page}");

        let page = request(&pages.url("folders/remove"), "POST", "role=desktop")?;
        assert!(page.contains("Desktop is no longer synced"), "{page}");
        Ok(())
    }

    /// Choosing the folder answers at once, the page saying where the picker is until it
    /// closes; one picker at a time, and no login while it's open; it keeps the address typed.
    #[test]
    fn choosing_the_folder_keeps_the_address() -> R {
        let dir = tempfile::tempdir()?;
        // The pickers asked for (before the request is answered), answered by hand.
        let (tx, rx) = mpsc::channel();
        let send: Sender = Arc::new(move |e| {
            if matches!(e, Event::PickFolder) {
                let _ = tx.send(());
            }
        });
        let asked = || rx.try_iter().count();
        let pages = Pages::start(Paths::under(&dir.path().join("home")), send)?;
        pages.prepare_setup("", None);
        let answer = request(
            &pages.url("setup/folder"),
            "POST",
            "identity=anna.example.com",
        )?;
        assert!(
            answer.contains(&format!("Location: {}", pages.url("setup"))),
            "{answer}"
        );
        assert_eq!(asked(), 1);
        let page = request(&pages.url("setup"), "GET", "")?;
        assert!(page.contains("the window that opened"), "{page}");
        assert!(page.contains("http-equiv=refresh"), "{page}");
        // A second click while it's open opens no second picker; Continue (from another tab)
        // starts nothing.
        request(&pages.url("setup/folder"), "POST", "identity=bob")?;
        assert_eq!(asked(), 0);
        let page = request(&pages.url("setup"), "POST", "identity=anna.example.com")?;
        assert!(page.contains("the window that opened"), "{page}");
        assert_eq!(lock(&pages.shared).phase, Phase::Form);

        let chosen = dir.path().join("Chosen");
        pages.picked(Some(chosen.clone()));
        let page = request(&pages.url("setup"), "GET", "")?;
        assert!(page.contains("value=\"anna.example.com\""), "{page}");
        assert!(
            page.contains(&*escape(&chosen.display().to_string())),
            "{page}"
        );
        assert!(!page.contains("the window that opened"), "{page}");

        // Closed without a choice: the folder stays.
        request(&pages.url("setup/folder"), "POST", "")?;
        assert_eq!(asked(), 1);
        pages.picked(None);
        assert_eq!(lock(&pages.shared).folder.as_ref(), Some(&chosen));
        Ok(())
    }

    /// While a login runs, a stale page's *Change…* does nothing, and a folder chosen in a
    /// picker that closes only now leaves the login alone.
    #[test]
    fn a_login_under_way_keeps_its_folder() -> R {
        let dir = tempfile::tempdir()?;
        let send: Sender = Arc::new(|_| {});
        let pages = Pages::start(Paths::under(&dir.path().join("home")), send)?;
        let folder = dir.path().join("Mine");
        pages.prepare_setup("anna.example.com", Some(folder.clone()));
        {
            let mut s = lock(&pages.shared);
            s.phase = Phase::Connecting;
            s.picking = true;
        }
        pages.picked(Some(dir.path().join("Late")));
        {
            let s = lock(&pages.shared);
            assert_eq!(
                (s.phase.clone(), s.folder.as_ref(), s.picking),
                (Phase::Connecting, Some(&folder), false)
            );
        }
        request(
            &pages.url("setup/folder"),
            "POST",
            "identity=bob.example.com",
        )?;
        let s = lock(&pages.shared);
        assert_eq!(
            (s.phase.clone(), s.identity.as_str()),
            (Phase::Connecting, "anna.example.com")
        );
        Ok(())
    }

    #[test]
    fn one_login_at_a_time_and_start_over() -> R {
        let dir = tempfile::tempdir()?;
        let send: Sender = Arc::new(|_| {});
        let pages = Pages::start(Paths::under(&dir.path().join("home")), send)?;
        pages.prepare_setup("", Some(dir.path().join("New")));
        // As if a login waits for approval: a second submit joins it, starting nothing.
        let cancel = Arc::new(AtomicBool::new(false));
        {
            let mut s = lock(&pages.shared);
            s.phase = Phase::Connecting;
            s.cancel = Some(Arc::clone(&cancel));
        }
        let answer = request(&pages.url("setup"), "POST", "identity=anna.example.com")?;
        assert!(
            answer.contains(&format!("Location: {}", pages.url("setup/done"))),
            "{answer}"
        );
        assert!(
            lock(&pages.shared)
                .cancel
                .as_ref()
                .is_some_and(|c| Arc::ptr_eq(c, &cancel))
        );
        assert!(pages.busy().is_some());
        // Starting over gives the waiting login up.
        request(&pages.url("setup/again"), "POST", "")?;
        assert!(cancel.load(Ordering::Relaxed));
        let s = lock(&pages.shared);
        assert_eq!((s.phase.clone(), s.cancel.is_none()), (Phase::Form, true));
        Ok(())
    }

    /// The owner's approval of reading what others share is asked on the page that follows
    /// along, in its own words; starting over gives the asking up and asks anew; and what it
    /// came to isn't shown to a login that follows.
    #[test]
    fn the_approval_follows_along_in_its_own_words_and_starts_over() -> R {
        let dir = tempfile::tempdir()?;
        let send: Sender = Arc::new(|_| {});
        let pages = Pages::start(Paths::under(&dir.path().join("home")), send)?;
        let cancel = Arc::new(AtomicBool::new(false));
        let show = |phase: Phase| -> Result<String, Box<dyn std::error::Error>> {
            {
                let mut s = lock(&pages.shared);
                (s.phase, s.approval) = (phase, true);
                s.cancel = Some(Arc::clone(&cancel));
            }
            Ok(request(&pages.url("setup/done"), "GET", "")?)
        };
        let waiting = show(Phase::Connecting)?;
        assert!(waiting.contains("Waiting for your approval"), "{waiting}");
        assert!(waiting.contains(&pages.url("approve/again")), "{waiting}");
        assert!(show(Phase::Done(Ok("May read.".into())))?.contains("<h1>Approved</h1>"));
        let refused = show(Phase::Done(Err("Not given.".into())))?;
        assert!(refused.contains("<h1>Not approved</h1>"), "{refused}");
        assert!(refused.contains(&pages.url("approve/again")), "{refused}");

        // Starting over gives the asking up, and asks anew.
        show(Phase::Connecting)?;
        let again = request(&pages.url("approve/again"), "POST", "")?;
        assert!(
            again.contains(&format!("Location: {}", pages.url("approve"))),
            "{again}"
        );
        assert!(cancel.load(Ordering::Relaxed));
        assert_eq!(lock(&pages.shared).phase, Phase::Form);

        // A login after it starts from its form, not from what the approval came to.
        show(Phase::Done(Ok("May read.".into())))?;
        pages.prepare_setup("anna.example.com", None);
        let s = lock(&pages.shared);
        assert_eq!((s.phase.clone(), s.approval), (Phase::Form, false));
        Ok(())
    }

    /// Giving the app its drive back goes on from the page that follows along: it sends the
    /// browser to the owner app's page once, then follows along again.
    #[test]
    fn the_page_that_follows_along_goes_on_to_the_owner_page_once() -> R {
        let dir = tempfile::tempdir()?;
        let send: Sender = Arc::new(|_| {});
        let pages = Pages::start(Paths::under(dir.path()), send)?;
        let owner = "https://anna.example.com/owner/appupdate?x=1";
        {
            let mut s = lock(&pages.shared);
            s.phase = Phase::Connecting;
            s.owner_page = Some(owner.into());
        }
        // The tray opens the login page (Log in, again): it goes on to the one that follows.
        let opened = request(&pages.url("setup"), "GET", "")?;
        let done = pages.url("setup/done");
        assert!(
            opened.contains(&format!("Location: {done}\r\n")),
            "{opened}"
        );
        let first = request(&done, "GET", "")?;
        assert!(first.contains(&format!("Location: {owner}\r\n")), "{first}");
        let again = request(&pages.url("setup/done"), "GET", "")?;
        assert!(again.contains("Connecting"), "{again}");
        Ok(())
    }

    #[test]
    fn only_the_secret_paths_answer() -> R {
        let dir = tempfile::tempdir()?;
        let send: Sender = Arc::new(|_| {});
        let pages = Pages::start(Paths::under(dir.path()), send)?;
        let page = request(&pages.url("setup"), "GET", "")?;
        assert!(page.starts_with("HTTP/1.1 200"), "{page}");
        assert!(page.contains("Connect to your Homebase"));
        let base = pages.url("setup");
        let host = base
            .trim_start_matches("http://")
            .split('/')
            .next()
            .unwrap_or("");
        let guess = request(&format!("http://{host}/setup"), "GET", "")?;
        assert!(guess.starts_with("HTTP/1.1 404"), "{guess}");
        Ok(())
    }
}
