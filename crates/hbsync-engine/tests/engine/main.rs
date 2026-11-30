//! The executor and engine end to end: real folders, a real state DB, the fake remote.

use std::collections::HashMap;
use std::fs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hbsync_engine::deleted::Going;
use hbsync_engine::exec::{CrashPoint, FailPoint};
use hbsync_engine::walk;
use hbsync_remote::fake::FakeRemote;
use hbsync_remote::{
    ChangesPage, NodeMeta, RefsPage, Remote, RemoteHeader, Result as RemoteResult, Upload,
};
use hbsync_state::StateDb;
use hbsync_state::testkit::Commit;
use hbsync_types::{NodeId, RemoteFileId, RemoteRef, Target};

#[path = "../common/mod.rs"]
mod common;

use common::{Client, conflicted, gone_unheard, node_named, server};

type R = Result<(), Box<dyn std::error::Error>>;

/// What a user does while a sync is on its way: a hook for a client's
/// `EngineConfig::after_plan` that, once armed, renames `from` to `to` in the client's
/// folder (set into the slot once the client is made), after a plan is made and before it
/// runs. Returns the hook, the switch that arms it and the slot.
#[allow(clippy::type_complexity)]
fn moving_meanwhile(
    from: &'static str,
    to: &'static str,
) -> (
    hbsync_engine::testkit::AfterPlan,
    Arc<AtomicBool>,
    Arc<Mutex<Option<std::path::PathBuf>>>,
) {
    let armed = Arc::new(AtomicBool::new(false));
    let root: Arc<Mutex<Option<std::path::PathBuf>>> = Arc::default();
    let (once, at) = (Arc::clone(&armed), Arc::clone(&root));
    let hook = hbsync_engine::testkit::AfterPlan(Arc::new(move || {
        if once.swap(false, Ordering::SeqCst) {
            let root = at.lock().ok().and_then(|r| r.clone());
            let root = root.unwrap_or_else(|| panic!("no folder set"));
            fs::rename(root.join(from), root.join(to)).unwrap_or_else(|e| panic!("{e}"));
        }
    }));
    (hook, armed, root)
}

/// What `reports` say was sent up or removed on the drive: the paths.
fn sent_or_removed(reports: &[hbsync_engine::SyncReport]) -> Vec<String> {
    use hbsync_types::activity::SyncedKind::{DeletedRemotely, Uploaded};
    let synced = reports.iter().flat_map(|r| &r.synced);
    synced
        .filter(|s| matches!(s.kind, Uploaded | DeletedRemotely))
        .map(|s| format!("{:?} {}", s.kind, s.path))
        .collect()
}

/// Every file of `server`'s drive at its version, marked live or in Recently deleted: the
/// same before and after means nothing was written there (no change, removal, restore or
/// delete for good).
fn drive_versions(server: &Arc<Mutex<hbsync_remote::fake::FakeServer>>) -> Vec<(bool, RemoteRef)> {
    let server = server.lock().expect("server");
    let live = server.live().map(|h| (true, h.at()));
    let mut all: Vec<(bool, RemoteRef)> = live
        .chain(server.removed().map(|h| (false, h.at())))
        .collect();
    all.sort_by_key(|(live, r)| (r.file_id, *live));
    all
}

fn ignoring(rules: &'static str) -> impl Fn(&mut hbsync_engine::EngineConfig) {
    move |cfg| {
        cfg.folder.filter = std::sync::Arc::new(
            hbsync_local::Filter::from_rules(rules, false).expect("valid rules"),
        );
    }
}

/// Whether nothing of what `c` deleted is kept in its `.hbsync`: nothing aside.
fn nothing_kept(c: &Client) -> bool {
    fs::read_dir(c.root.join(".hbsync/aside")).map_or(true, |mut d| d.next().is_none())
}

/// Another app removes what on the drive `doomed` names, folders first: what is in a removed
/// folder and not named is taken along, live.
fn remove_on_drive(
    server: &Arc<Mutex<hbsync_remote::fake::FakeServer>>,
    doomed: &dyn Fn(&str) -> bool,
) -> R {
    let doomed: Vec<_> = {
        let srv = server.lock().map_err(|_| "poisoned")?;
        let mut doomed: Vec<_> = srv
            .live()
            .filter(|h| h.state().is_some_and(|s| doomed(&s.name)))
            .map(|h| (h.file_id, h.version, h.parent))
            .collect();
        doomed.sort_by_key(|(_, _, parent)| !parent.is_root());
        doomed
    };
    let other = FakeRemote::new(server.clone());
    for (file_id, version, _) in doomed {
        let target = Target {
            at: RemoteRef { file_id, version },
            token: Some(hbsync_remote::fake::token_of(file_id)),
        };
        other.set_removed(&[target], true)?;
    }
    server.lock().map_err(|_| "poisoned")?.tick();
    Ok(())
}

mod crash;
mod deleted;
mod filters;
mod guard;
mod member_writes;
mod outages;
mod pages;
mod read_only;
mod refusals;
mod sending;
mod shared;
mod sync;
mod writers;
