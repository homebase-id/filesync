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

/// What a test does once, between the next plan and its run (see [`once_after_plan`]).
type Then = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

/// A hook for a client's `EngineConfig::after_plan` and the slot a test fills with what a
/// user does while a sync is on its way: run once, after the next plan is made and before it
/// runs. Empty again, it ran.
fn once_after_plan() -> (hbsync_engine::testkit::AfterPlan, Then) {
    let then = Then::default();
    let slot = Arc::clone(&then);
    let hook = hbsync_engine::testkit::AfterPlan(Arc::new(move || {
        let then = slot.lock().ok().and_then(|mut t| t.take());
        if let Some(then) = then {
            then();
        }
    }));
    (hook, then)
}

/// The tree [`moved_while_its_sync_works_in_it`] moves in, made on `a` and synced.
fn a_folder_to_move(a: &mut Client) -> R {
    a.write("d/sub/in/f0.txt", "f0")?;
    a.write("d/sub/g0.txt", "g0")?;
    a.write("d/sub/g1.txt", "g1")?;
    a.write("e/keep.txt", "k")?;
    a.sync()?;
    Ok(())
}

/// Two syncs as the tests sync: each walks the folder first.
fn walked_twice(
    b: &mut Client,
) -> Result<Vec<hbsync_engine::SyncReport>, Box<dyn std::error::Error>> {
    Ok(vec![b.sync()?, b.sync()?])
}

/// `a` changes `d/sub` (an edit, a new file; `shared` once that is on the drive), and `b`,
/// whose `after_plan` hook is `then`'s, moves the folder to `e/sub` between its plan of that
/// and the run, as `syncs` syncs it: the operations find the folder gone from its place and
/// are left, and once the move is seen it goes up as a move, what `a` changed landing where
/// the folder is. Nothing in it is sent again or removed, and nothing comes back at its old
/// place.
fn moved_while_its_sync_works_in_it(
    a: &mut Client,
    b: &mut Client,
    then: &Then,
    shared: impl FnOnce(&Client) -> R,
    syncs: impl FnOnce(
        &mut Client,
    ) -> Result<Vec<hbsync_engine::SyncReport>, Box<dyn std::error::Error>>,
) -> R {
    a.write("d/sub/in/new.txt", "new")?;
    a.write("d/sub/g0.txt", "g0 edited")?;
    a.sync()?;
    shared(a)?;
    let root = b.root.clone();
    *then.lock().map_err(|_| "poisoned")? = Some(Box::new(move || {
        fs::rename(root.join("d/sub"), root.join("e/sub")).unwrap_or_else(|e| panic!("{e}"));
    }));
    let reports = syncs(b)?;
    assert!(
        then.lock().map_err(|_| "poisoned")?.is_none(),
        "the folder wasn't moved"
    );
    assert_eq!(sent_or_removed(&reports), [] as [&str; 0]);
    a.sync()?;
    let moved = [
        "d/",
        "e/",
        "e/keep.txt = k",
        "e/sub/",
        "e/sub/g0.txt = g0 edited",
        "e/sub/g1.txt = g1",
        "e/sub/in/",
        "e/sub/in/f0.txt = f0",
        "e/sub/in/new.txt = new",
    ];
    assert_eq!(b.tree_text(""), moved);
    assert_eq!(a.tree_text(""), moved);
    Ok(())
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
mod unread;
mod writers;
