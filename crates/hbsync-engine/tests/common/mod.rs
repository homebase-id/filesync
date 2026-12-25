//! The client harness shared by the engine's integration tests: [`TestClient`] on a shared
//! fake server.

// Each test file uses its own subset.
#![allow(dead_code)]

use std::ops::{Deref, DerefMut};
use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex};

use hbsync_engine::exec::Faults;
use hbsync_engine::testkit::TestClient;
use hbsync_engine::{EngineConfig, SyncReport};
use hbsync_remote::fake::{FakeRemote, FakeServer, ServerConfig};
use hbsync_state::StateDb;
use hbsync_state::testkit::{Commit, Hook, on_commit};

pub(crate) use hbsync_engine::testkit::Res;

pub(crate) fn server() -> Arc<Mutex<FakeServer>> {
    FakeServer::new(ServerConfig::default())
}

pub(crate) struct Client(TestClient<FakeRemote>);

impl Deref for Client {
    type Target = TestClient<FakeRemote>;
    fn deref(&self) -> &Self::Target {
        &self.0
    }
}

impl DerefMut for Client {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.0
    }
}

impl Client {
    pub(crate) fn new(server: &Arc<Mutex<FakeServer>>, name: &str) -> Res<Self> {
        Self::with_config(server, name, |_| {})
    }

    pub(crate) fn with_config(
        server: &Arc<Mutex<FakeServer>>,
        name: &str,
        tweak: impl Fn(&mut EngineConfig) + 'static,
    ) -> Res<Self> {
        Self::on(FakeRemote::new(server.clone()), name, tweak)
    }

    /// A client of `server` whose folder is read-only, moving out to a folder of its own (kept
    /// with it).
    pub(crate) fn read_only(
        server: &Arc<Mutex<FakeServer>>,
        name: &str,
    ) -> Res<(Self, tempfile::TempDir)> {
        Self::read_only_on(FakeRemote::new(server.clone()), name)
    }

    /// A client of the member `server`'s owner shares files with ([`FakeRemote::member`]): the
    /// owner's drive read as another identity's, in a read-only folder ([`Client::read_only`]).
    pub(crate) fn member(
        server: &Arc<Mutex<FakeServer>>,
        name: &str,
    ) -> Res<(Self, tempfile::TempDir)> {
        Self::read_only_on(FakeRemote::member(server.clone()), name)
    }

    fn read_only_on(remote: FakeRemote, name: &str) -> Res<(Self, tempfile::TempDir)> {
        let out = tempfile::tempdir()?;
        let to = out.path().to_path_buf();
        let client = Self::on(remote, name, move |cfg| {
            cfg.folder.read_only = Some(to.clone());
        })?;
        Ok((client, out))
    }

    pub(crate) fn on(
        remote: FakeRemote,
        name: &str,
        tweak: impl Fn(&mut EngineConfig) + 'static,
    ) -> Res<Self> {
        Ok(Client(TestClient::new(remote, name, move |cfg| {
            // No real pause between transient retries: the fake's faults are made up.
            cfg.exec.retry_pause = std::time::Duration::from_millis(1);
            tweak(cfg);
            Ok(())
        })?))
    }

    /// [`Client::with_config`] with test faults, which the test sets as it goes.
    pub(crate) fn with_faults(
        server: &Arc<Mutex<FakeServer>>,
        name: &str,
        tweak: impl Fn(&mut EngineConfig) + 'static,
    ) -> Res<(Self, Arc<Faults>)> {
        let faults = Arc::new(Faults::default());
        let failing = Arc::clone(&faults);
        let client = Self::with_config(server, name, move |cfg| {
            cfg.exec.hooks.faults = Arc::clone(&failing);
            tweak(cfg);
        })?;
        Ok((client, faults))
    }

    /// Scan, then sync until idle. The report accumulates every pass.
    pub(crate) fn sync(&mut self) -> Res<SyncReport> {
        self.0.sync_until_idle("2026-10-08", true, || {})
    }

    /// Syncs until idle as the daemon syncs a local change: reading the feed only if the
    /// drive isn't current.
    pub(crate) fn sync_unasked(&mut self) -> Res<SyncReport> {
        self.0.sync_until_idle("2026-10-08", false, || {})
    }

    /// Takes the drive's changes as announced from now on, as when the notifications connect
    /// and the read that follows works.
    pub(crate) fn announced(&self) {
        let drive = self.engine.drive();
        drive.announcing_from(drive.connection());
    }
}

/// `path` synced on `a` and `b` as "base", then edited on both: "theirs" on `a`, synced, and
/// "mine" on `b`, not yet: `b`'s next sync meets the conflict.
pub(crate) fn conflicted(a: &mut Client, b: &mut Client, path: &str) -> Res<()> {
    a.write(path, "base")?;
    a.sync()?;
    b.sync()?;
    a.write(path, "theirs")?;
    a.sync()?;
    b.write(path, "mine")?;
    Ok(())
}

/// The node of the file named `name` on the server, live or removed.
pub(crate) fn node_named(server: &Arc<Mutex<FakeServer>>, name: &str) -> hbsync_types::NodeId {
    header_named(server, name)
        .node()
        .expect("found by its name")
}

/// `name` deleted for good on the drive (a tombstone), which the feed tells: its file id.
pub(crate) fn deleted_for_good(
    server: &Arc<Mutex<FakeServer>>,
    name: &str,
) -> Res<hbsync_types::RemoteFileId> {
    let at = header_named(server, name).at();
    let mut s = server.lock().map_err(|_| "poisoned")?;
    s.delete(at.file_id, at.version)?;
    s.tick();
    Ok(at.file_id)
}

/// `name` deleted for good on the drive (a tombstone), the feed not telling yet: its file id.
pub(crate) fn gone_unheard(
    server: &Arc<Mutex<FakeServer>>,
    name: &str,
) -> Res<hbsync_types::RemoteFileId> {
    let at = header_named(server, name).at();
    let mut s = server.lock().map_err(|_| "poisoned")?;
    s.delete(at.file_id, at.version)?;
    s.unlist(at.file_id);
    Ok(at.file_id)
}

/// Whether the drive has the file named `name` as executable (`x`).
pub(crate) fn x_on_drive(server: &Arc<Mutex<FakeServer>>, name: &str) -> bool {
    match header_named(server, name).body {
        hbsync_remote::RemoteBody::Live { content, .. } => content.x,
        hbsync_remote::RemoteBody::Deleted => false,
    }
}

/// Whether the file at `path` is executable here (not where the OS has no such bit).
pub(crate) fn executable(path: &std::path::Path) -> Res<bool> {
    Ok(hbsync_platform::stat(path)?.executable == Some(true))
}

/// The header of the file named `name` on the server, live or removed.
pub(crate) fn header_named(
    server: &Arc<Mutex<FakeServer>>,
    name: &str,
) -> hbsync_remote::RemoteHeader {
    let server = server.lock().expect("server");
    server
        .live()
        .chain(server.removed())
        .find(|h| match &h.body {
            hbsync_remote::RemoteBody::Live { content, .. } => content.name == name,
            hbsync_remote::RemoteBody::Deleted => false,
        })
        .cloned()
        .expect("on the server")
}

/// The panic that crashes a client.
struct Crash;

/// How much of its state DB a crashed client keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Kept {
    /// Every commit: the process crashed.
    All,
    /// Up to its last durable commit, or its `n`-th commit of the sync if later (`None`: no
    /// other): an OS crash or a power cut, which keeps some of the commits since.
    Durable(Option<usize>),
}

/// Syncs `c` until it crashes where `when` says, given the moment and the commit's number in
/// the sync (just before a commit: that operation's DB changes are lost, what it did on disk or
/// on the drive stays), the DB keeping what `kept` says, then starts it again. Returns whether
/// it crashed.
pub(crate) fn crash(
    c: &mut Client,
    kept: Kept,
    when: impl Fn(Commit, usize) -> bool + Send + Sync + 'static,
) -> Res<bool> {
    Ok(crash_with(c, kept, when, |_| {})?.0)
}

/// [`crash`], `ready` run on the client once it started (before the sync: what lives in its
/// engine's memory, an answer of the user's, is given again there); with the sync's report
/// where it didn't crash.
pub(crate) fn crash_with(
    c: &mut Client,
    kept: Kept,
    when: impl Fn(Commit, usize) -> bool + Send + Sync + 'static,
    ready: impl FnOnce(&mut Client),
) -> Res<(bool, Option<SyncReport>)> {
    let power_cut = kept != Kept::All;
    let db = c.db_path();
    // What is on the disk: every sync ends durably.
    let durable = db.with_file_name("durable.db");
    let keep = {
        let (db, durable) = (db.clone(), durable.clone());
        move || {
            let _ = std::fs::remove_file(&durable);
            StateDb::open_account(&db)
                .and_then(|mut db| db.copy_to(&durable))
                .expect("copying the state DB");
        }
    };
    if power_cut {
        keep();
    }
    let commits = std::sync::atomic::AtomicUsize::new(0);
    let hook = Hook(Arc::new(move |at| {
        let n = commits.load(std::sync::atomic::Ordering::SeqCst);
        if when(at, n) {
            std::panic::panic_any(Crash);
        }
        if at == Commit::Before {
            return;
        }
        commits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if power_cut && (at == Commit::Durable || kept == Kept::Durable(Some(n))) {
            keep();
        }
    }));
    on_commit(&db, Some(hook));
    c.restart()?;
    ready(c);
    let synced = std::panic::catch_unwind(AssertUnwindSafe(|| c.sync()));
    on_commit(&db, None);
    let report = match synced {
        Ok(synced) => Some(synced?),
        Err(e) if e.is::<Crash>() => None,
        Err(e) => std::panic::resume_unwind(e),
    };
    let crashed = report.is_none();
    if crashed && power_cut {
        StateDb::open_account(&db)?.restore_from(&durable)?;
    }
    c.restart()?;
    Ok((crashed, report))
}
