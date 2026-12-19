//! Everything that mirrors the engine: planning, the executor's steps and guards, the delete,
//! unparking and settling. Each function calls the engine or says what of it it copies, but
//! for the scope check (`breaches`, `planned_writable`), which the oracle records: it reads the
//! engine's `Op`, which the oracle may not import.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::convert::Infallible;
use std::sync::Arc;

use hbsync_engine::Against;
use hbsync_engine::mask::masked;
use hbsync_engine::pages::subtree_any_side;
use hbsync_engine::plan::{Acts, Met, TagWrite, not_reached, prior_tags, tags_written};
use hbsync_engine::reconcile::{
    Agreement, BaseExtra, DeleteGuard, DriveVersion, Guarding, Input, Masking, Op, Options,
    Removed, reconcile_with_known,
};
use hbsync_engine::tree::{Tree, first_free_by, numbered_names};
use hbsync_local::layout::parked_name;
use hbsync_platform::{Os, executable_on_disk, holds_executable, synced_executable};
use hbsync_state::{Answer, FolderKind, RemovedRow, StateDb, StateError};
use hbsync_types::{
    ContentHash, ContentState, DESKTOPS_NAME, FileContent, NodeId, NodeKind, NodeState, RemoteRef,
    Role, Tags, VersionTag,
};

use crate::Sim;
use crate::action::NAMES;
use crate::model::client::{Client, SeenRemoved, keeps_in, rekey_client, rekey_marks, verdict};
use crate::model::server::{Server, ServerNode, time};
use crate::oracle::{PlanSeen, Planned, What, view_with};
use crate::outbox::{Held, Write};

/// What an operation read of the drive before its write, for its commit (the executor's).
#[derive(Debug, Clone)]
pub(crate) enum Read {
    /// The version the download just put in place acted on.
    Download(DriveVersion),
    Mkdir(MkdirRead),
}

/// What a folder made here reads of the drive before its write, at once, as the executor's
/// `mkdir` reads its mirror: the planned version, else what its mirror holds of it (live or in
/// Recently deleted), and whether that is live.
#[derive(Debug, Clone, Default)]
pub(crate) struct MkdirRead {
    version: Option<DriveVersion>,
    planned: bool,
    removed: bool,
    synced_before: bool,
    pub(crate) live: bool,
}

impl MkdirRead {
    /// The version it acts on (the executor's `acted`): the plan's, else, for one synced here
    /// before, the live one in its mirror.
    pub(crate) fn acted(&self) -> Option<&DriveVersion> {
        let acts = self.planned || self.synced_before && !self.removed;
        self.version.as_ref().filter(|_| acts)
    }

    /// The version its write-ahead record is on (one synced here before): the one it acts on,
    /// or the one in Recently deleted it is made again from (for recovery only).
    pub(crate) fn record(&self) -> Option<&DriveVersion> {
        let kept = self.planned || self.synced_before;
        self.version.as_ref().filter(|_| kept)
    }

    /// With no drive version planned: the version in Recently deleted its mirror holds.
    pub(crate) fn removed(&self) -> Option<&DriveVersion> {
        self.version.as_ref().filter(|_| self.removed)
    }
}

impl Sim {
    /// Node `node` of client `c`'s folder in the drive's Recently deleted, as its feed records
    /// it, in the folder's coordinates: not one `outside` its part (`Scope::outside`), nor in a
    /// version no client reads.
    pub(crate) fn removed_as_seen(
        &self,
        c: usize,
        node: NodeId,
        outside: &BTreeSet<NodeId>,
    ) -> Option<(NodeState, RemoteRef)> {
        let coords = self.clients[c].coords;
        let drive = coords.to_drive(node);
        if outside.contains(&node) || self.server.unreadable.contains_key(&drive) {
            return None;
        }
        let n = self.server.removed.get(&drive)?;
        let state = NodeState {
            parent: coords.from_drive(n.state.parent),
            ..n.state.clone()
        };
        Some((state, n.remote))
    }

    /// What the operation just done read before its write ([`Read`]): a download's version, a
    /// folder's [`MkdirRead`] (empty for anything else).
    pub(crate) fn take_read(&mut self) -> (Option<DriveVersion>, MkdirRead) {
        match self.read.take() {
            Some(Read::Download(d)) => (Some(d), MkdirRead::default()),
            Some(Read::Mkdir(m)) => (None, m),
            None => (None, MkdirRead::default()),
        }
    }

    /// What client `c`'s executor reads of `node` in its mirror: its state and version, and
    /// whether that is in Recently deleted (the store holds a node live or there, never both).
    /// A run that pulls ([`Client::pulls`]) reads the drive as it is; another the mirror as its
    /// plan had it, with its own writes since.
    pub(crate) fn mirror_read(&self, c: usize, node: NodeId) -> Option<(DriveVersion, bool)> {
        let client = &self.clients[c];
        let version = |(state, at)| DriveVersion {
            state,
            at,
            base_at: None,
        };
        let live = match client.pulls {
            false => (client.planned_remote.get(node).cloned())
                .zip(client.planned_refs.get(&node).copied()),
            true => self.server_version(c, node),
        };
        if let Some(live) = live {
            return Some((version(live), false));
        }
        let removed = match client.pulls {
            false => (client.planned_removed.get(&node))
                .and_then(|r| Some((client.plan_saw.get(node)?.clone(), r.version))),
            true => self.removed_as_seen(c, node, &client.scope().outside),
        };
        removed.map(|r| (version(r), true))
    }

    /// What a folder made here (`node`, its planned drive version `drive`) of client `c` reads
    /// before its write ([`MkdirRead`]): its mirror once ([`Sim::mirror_read`]).
    fn mkdir_read(&self, c: usize, node: NodeId, drive: Option<&DriveVersion>) -> MkdirRead {
        let client = &self.clients[c];
        let synced_before = client.base.contains(node);
        if let Some(d) = drive {
            let live = match client.pulls {
                false => client.planned_remote.contains(node),
                true => self.server_state(c, node).is_some(),
            };
            return MkdirRead {
                version: Some(d.clone()),
                planned: true,
                removed: false,
                synced_before,
                live,
            };
        }
        let Some((read, removed)) = self.mirror_read(c, node) else {
            return MkdirRead::default();
        };
        let base_at = (client.extra.get(&node).and_then(|e| e.version)).filter(|_| synced_before);
        MkdirRead {
            version: Some(DriveVersion { base_at, ..read }),
            planned: false,
            removed,
            synced_before,
            live: !removed,
        }
    }

    /// In pages ([`Sim::with_small_pages`]): client `c`'s plan ran out: its next pages are
    /// planned, as the engine's next rounds (into the next sweep: a sync goes on till a sweep
    /// does nothing), till one has work (or holds deletes) or a whole sweep's worth had none.
    /// Whether one had.
    pub(crate) fn next_page_planned(&mut self, c: usize) -> bool {
        if let Some(planned) = self.as_member(c, |sim| sim.next_page_planned(c)) {
            return planned;
        }
        let Some(size) = self.faults.page_size else {
            return false;
        };
        let client = &self.clients[c];
        // The marks a round keeps may be of nodes no side holds any more (read clean once
        // planned): a sweep's worth counts those too.
        let gone = client
            .pages
            .borrow()
            .marks
            .iter()
            .filter(|n| {
                !client.base.contains(**n)
                    && !client.local.contains(**n)
                    && !self.server.live.contains_key(n)
            })
            .count();
        let nodes = client.base.len() + client.local.len() + self.server.live.len() + gone;
        // A sweep's worth of pages, and what they wait for, each a page of its own (a chain of
        // waits grows a page at a time; bounded: each such page is larger).
        let mut planned = 0;
        while planned < nodes / size + 2
            || (planned < 2 * nodes + 2 && !self.clients[c].pages.borrow().own.is_empty())
        {
            planned += 1;
            // Another round of the same sync: what was on its way in it stays so, and how
            // many in a row (the engine's `OnTheirWay`, a sync long).
            let on_its_way = self.clients[c].on_its_way.clone();
            let waits = self.clients[c].waits;
            self.plan(c);
            self.clients[c].on_its_way.extend(on_its_way);
            self.clients[c].waits = waits;
            // A page that holds deletes is one too: the user answers it (`Sim::quiesce`).
            let client = &self.clients[c];
            if !client.plan.is_empty() || !client.held.is_empty() {
                return true;
            }
        }
        false
    }

    /// What client `c`'s executor records after writing `node`: the server's state as its
    /// folder sees it.
    fn record_remote(&mut self, c: usize, node: NodeId) {
        if let Some(state) = self.server_state(c, node) {
            self.clients[c].planned_remote.insert(node, state);
        }
        if let Some(n) = self.server.live.get(&node) {
            self.clients[c].planned_refs.insert(node, n.remote);
        }
    }

    /// The drive's folder `node`, made in `parent` under `name` unless it is live or comes
    /// back from Recently deleted (as the engine's `Drive::ensure_folder`). Whether it was made.
    fn ensure_folder(
        &mut self,
        node: NodeId,
        parent: NodeId,
        name: impl FnOnce(&Self) -> String,
    ) -> bool {
        if self.server.live.contains_key(&node) {
            return false;
        }
        if self.server.removed.contains_key(&node) {
            // One whose folders in Recently deleted loop (each waiting for the other to come
            // back) comes back here, named, and then what was deleted with it, as the engine's
            // `Drive::ensure_folder` (a restore would bring it back where it breaks the loop);
            // else a restore brings it back. One that doesn't come back so (no free name) waits,
            // as the engine's sync fails.
            if !self.in_removed_loop(node) {
                self.restore_with(node);
                return false;
            }
            let name = name(self);
            let along: Vec<NodeId> = (self.server.group(node).into_iter())
                .filter(|&n| n != node)
                .collect();
            self.restore_as(node, parent, name);
            self.restore_all(&along);
            return true;
        }
        let name = name(self);
        self.server.put(node, NodeState::folder(parent, &name));
        // Made again after it went for good: a delete that won settles its tags.
        self.restored_on_drive(node);
        true
    }

    /// Client `c`'s Desktop's folder on the drive, made or restored in Desktops; one that is
    /// there takes its computer's name where that changed since it was last given, as far as
    /// it is free there (as the engine's `Drive::ensure_desktop`).
    fn ensure_desktop(&mut self, c: usize) {
        let top = self.clients[c].coords.top;
        let name = self.clients[c].desktop_name.clone();
        let rename = self.clients[c].desktop_named.as_deref() != Some(name.as_str());
        // Desktops first, whenever it isn't live (a delete of it stopped half way leaves the
        // computer's folder live in it).
        self.ensure_folder(NodeId::DESKTOPS, NodeId::ROOT, |sim| {
            sim.free_name(NodeId::ROOT, DESKTOPS_NAME, NodeId::DESKTOPS)
        });
        if !self.server.live.contains_key(&NodeId::DESKTOPS) {
            return;
        }
        let mut named = false;
        if rename && let Some(parent) = self.server.live.get(&top).map(|n| n.state.parent) {
            let free = self.free_name(parent, &name, top);
            let version = VersionTag(self.server.uuid());
            let n = self.server.live.get_mut(&top).expect("live");
            if n.state.name != free {
                n.state.name = free;
                n.remote.version = version;
            }
            named = true;
        }
        named |= self.ensure_folder(top, NodeId::DESKTOPS, |sim| {
            sim.free_name(NodeId::DESKTOPS, &name, top)
        });
        if named {
            self.clients[c].desktop_named = Some(name);
        }
    }

    /// The first of `name`'s numbered names (`name` itself first) no live node but `node` has
    /// in `parent` on the drive; `name` where none is.
    fn free_name(&self, parent: NodeId, name: &str, node: NodeId) -> String {
        let tree = self.server.tree();
        hbsync_engine::tree::free_name(name, |n| tree.child_named(parent, n, Some(node)).is_none())
    }

    /// Client `c` starts a sync: recovers, unparks, and plans from the server as its folder sees
    /// it, as the engine's sync does (its view's input, then `reconcile_with_known`).
    pub(crate) fn plan(&mut self, c: usize) {
        if !self.clients[c].added || self.as_member(c, |sim| sim.plan(c)).is_some() {
            return;
        }
        // A new sync: what was on its way is asked again, and it hears afresh (a page of the
        // same sweep keeps both: `Sim::next_page_planned`).
        self.clients[c].on_its_way.clear();
        self.clients[c].waits = 0;
        // A run whose operations are left undone stopped (the engine's sync stopped: what its
        // sweep held stays dirty).
        if !self.clients[c].plan.is_empty() {
            self.clients[c].pages.get_mut().busy = true;
        }
        // The main folder leaves out what the computer's other folders added hold (the engine
        // reads them at every round).
        let tops = (self.computers.iter())
            .filter(|(main, other)| *main == c && self.clients[*other].added)
            .map(|(_, other)| self.clients[*other].coords.top)
            .collect();
        self.clients[c].own_tops = tops;
        self.clients[c].run_filter = Arc::clone(&self.clients[c].filter);
        // A new run: what the last one fetched and didn't put in place is gone (its temporary
        // file is fetched again, for what the drive holds then); a lost commit is recovered.
        self.clients[c].fetched.clear();
        self.recover(c);
        // A role folder that isn't on the drive comes back from Recently deleted with what was
        // deleted with it (node schema: in it, removed no earlier than it; not what was restored
        // from it since and deleted again elsewhere), or is made, by the first of its devices to
        // sync (as `Drive::ensure_role`), named like the users' items. A Desktop's folder so
        // too, in Desktops, made or restored first (as `Drive::ensure_desktop`).
        let top = self.clients[c].coords.top;
        match self.clients[c].kind {
            FolderKind::Desktop => self.ensure_desktop(c),
            FolderKind::Role => {
                let _ = self.ensure_folder(top, NodeId::ROOT, |_| NAMES[0].into());
            }
            FolderKind::Main => {}
        }
        // Nothing is synced into a top that isn't on the drive: the engine's sync fails.
        if !top.is_root() && !self.server.live.contains_key(&top) {
            self.clients[c].plan.clear();
            return;
        }
        self.unpark(c);
        self.release_filtered(c);
        self.hear_not_theres(c);
        let remote = self.drive_seen(c);
        self.recover_unrecorded(c, &remote);
        // The pull before the plan: the files it brings that the client hadn't read (§11).
        let server = &self.server;
        let on_drive: Vec<NodeId> = (server.live.keys().chain(server.removed.keys()))
            .copied()
            .collect();
        for node in on_drive {
            self.made_again(c, node);
        }
        // Left to be hashed on send: a new file, till its first upload's commit. One that
        // isn't free to send so is read first (the engine reads it and plans again).
        let client = &mut self.clients[c];
        let send_hash = std::mem::take(&mut client.send_hash);
        client.send_hash = send_hash
            .into_iter()
            .filter(|&n| client.free_to_send(n, &remote))
            .collect();
        let client = &self.clients[c];
        // A parked node is reported at its original place ([`at_place`]): the temporary name
        // is the executor's business and must never reach the remote.
        let mut local_view = client.local.clone();
        // A file hashed on send has no hash before it is sent: the view's marker.
        for &n in &client.send_hash {
            if let Some(state) = local_view.get(n).cloned() {
                let content = state.content.map(|c| FileContent {
                    hash: ContentHash::ON_SEND,
                    ..c
                });
                local_view.insert(n, NodeState { content, ..state });
            }
        }
        let mut parked = HashSet::new();
        for &node in client.parked.keys() {
            if let Some(state) = client.local.get(node) {
                let placed = at_place(client, node, state);
                if placed.name != state.name {
                    parked.insert(node);
                }
                local_view.insert(node, placed);
            }
        }
        // The scanner never reports filtered items (judged by their names on disk).
        for n in masked(&client.local, &client.filter) {
            local_view.remove(n);
            parked.remove(&n);
        }
        // A file not hashed yet is reported without content: the plan defers it.
        for n in client.unhashed_now() {
            if let Some(state) = local_view.get(n).cloned() {
                local_view.insert(
                    n,
                    NodeState {
                        content: None,
                        ..state
                    },
                );
            }
        }
        // What the client can't hold of the tags and the executable bit is the drive's, as the
        // engine's view has it.
        see_held(client, &mut local_view, &remote);
        // Of the items the scan reports (as the engine's view marks its rows).
        let local_unhashed = client
            .unhashed_now()
            .filter(|n| local_view.contains(*n))
            .collect();
        let mut input = Input {
            base: client.base.clone(),
            local: local_view,
            remote: remote.clone(),
            base_extra: client.extra.clone(),
            remote_complete: true,
            local_unhashed,
            parked,
            ..Default::default()
        };
        // On the drive, in a version no client reads ([`Action::NewerFolder`]).
        input.unreadable = self
            .server
            .unreadable_on_drive()
            .map(|(n, _)| client.coords.from_drive(*n))
            .collect();
        input.remote_refs = self
            .server
            .live
            .iter()
            .filter(|(id, n)| {
                !client.coords.hides(**id) && !client.gone.contains(&n.remote.file_id)
            })
            .map(|(id, n)| (*id, n.remote))
            .collect();
        // What a member that writes may change (the engine's view: the mirror's `writable`).
        if client.writes {
            let editable = &self.server.editable;
            let may = |(_, at): &(&NodeId, &RemoteRef)| editable.contains(&at.file_id);
            input.writable = (input.remote_refs.iter().filter(may))
                .map(|(node, _)| *node)
                .collect();
        }
        // The folders in Recently deleted that live nodes are in, and the removed ones above
        // them, and the server's time of each live node's version, as the engine's view has them.
        let removed_refs;
        (input.removed, input.changed_at, removed_refs) = self.removed_seen(c, &remote);
        input.dirty = client
            .base
            .ids()
            .chain(client.local.ids())
            .chain(remote.ids())
            .collect();
        let mut piece = false;
        // What the engine's scan and feed mark dirty, for pages and the guard's totals, and in
        // pages the marks its rounds keep (`Pages::marks`: what an earlier plan left unsettled,
        // a clash's loser it was sent for; the narrow checks add a plan's own:
        // `narrow::engine_dirty`).
        let all: BTreeSet<NodeId> = match self.faults.page_size.is_some() || self.guard.is_some() {
            true => crate::narrow::kept_dirty(client, &input),
            false => BTreeSet::new(),
        };
        // In pages, as the engine: the next page of the sweep over what is dirty, what else is
        // to plan waits as it is.
        if let Some(size) = self.faults.page_size {
            let page;
            (page, piece) = next_page(client, &input, &all, size);
            input.dirty = page.iter().copied().collect();
            let scope = client.scope();
            let mut pending = SimPending {
                trees: [
                    input.base.clone(),
                    input.local.clone(),
                    input.remote.clone(),
                ],
                all: &all,
            };
            let masking = Masking {
                filter: &client.filter,
                scope: &scope,
                read_only: client.read_only,
            };
            let Ok(()) = hbsync_engine::pages::dirty_elsewhere(&mut input, masking, &mut pending);
        }
        // The guard's totals over the whole dirty set, as the engine's store counts them
        // (`holding::guard_counts`, which `narrow::counts_differ` holds this to), and of them
        // those outside the page (for the oracle):
        // - each dirty synced file gone here (but one whose base keeps its absence: online-only,
        //   wanted) or gone there (`pending_file_deletes`);
        // - what a folder's removal took along (`taken_files`): those this device removes from
        //   the drive on the gone here side, the synced ones on the gone there side;
        // - less what the dirty confirmed deletes cover (`confirmed_file_deletes`): the node
        //   itself gone here, with what in its subtree here a removal took along (removed from
        //   the drive with its delete here, §7), and of its subtree here what is gone there
        //   (taken along by a removal in that subtree or above the node on the drive, if so),
        //   each file once.
        // Not modelled: the engine counts at a sync's start and again only when another
        // connection wrote, never below the counts before (`HeldDeletes::recount`); the
        // simulator counts afresh at each plan.
        let synced_file = |n: NodeId| input.base.get(n).is_some_and(|s| s.kind == NodeKind::File);
        let gone_here = |n: NodeId| {
            synced_file(n) && !input.content_state(n).keeps_absence() && !input.local.contains(n)
        };
        let gone_there = |n: NodeId| synced_file(n) && !input.remote.contains(n);
        let (mut here, mut there): (Vec<NodeId>, Vec<NodeId>) = (
            all.iter().copied().filter(|n| gone_here(*n)).collect(),
            all.iter().copied().filter(|n| gone_there(*n)).collect(),
        );
        let taken = hbsync_engine::reconcile::taken_along(&input, &HashSet::new());
        // Of the taken-along files gone there, outside the page: see below, once planned.
        let mut taken_there: Vec<NodeId> = Vec::new();
        if !all.is_empty() {
            for &n in &taken {
                // A file on the drive, synced as a file or not synced (`taken_files`).
                let removes = input
                    .remote
                    .get(n)
                    .is_some_and(|s| s.kind == NodeKind::File)
                    && match input.base.get(n) {
                        None => all.contains(&n),
                        Some(b) => b.kind == NodeKind::File && !(all.contains(&n) && gone_here(n)),
                    };
                if removes {
                    here.push(n);
                }
                if synced_file(n) {
                    taken_there.push(n);
                }
            }
        }
        // What the dirty confirmed deletes cover: each one's own node gone here; and gone there,
        // what has one at or above it here (a taken-along file only where the removal that took
        // it is in that one's subtree here or above it on the drive).
        let confirmed_dirty = |n: &NodeId| client.confirmed.contains(n) && all.contains(n);
        if client.confirmed.iter().any(confirmed_dirty) {
            // And what a confirmed folder's delete here takes that its removal took along,
            // removed from the drive with it (§7).
            // (Taken by a removed folder in that one here, or by the one that took it along:
            // as the store counts them, and as the plan removes them.)
            here.retain(|n| {
                if confirmed_dirty(n) {
                    return false;
                }
                let by = match taken.contains(n) {
                    true => hbsync_engine::reconcile::taken_by(&input, *n),
                    false => None,
                };
                let Some(by) = by else {
                    return true;
                };
                !input.local.ancestors(*n).into_iter().any(|c| {
                    confirmed_dirty(&c)
                        && (by == c
                            || input.local.ancestors(by).contains(&c)
                            || hbsync_engine::reconcile::taken_by(&input, c) == Some(by))
                })
            });
            let covering = |n: NodeId| {
                std::iter::once(n)
                    .chain(input.local.ancestors(n))
                    .filter(confirmed_dirty)
                    .collect::<Vec<NodeId>>()
            };
            there.retain(|&n| covering(n).is_empty());
            taken_there.retain(|&n| {
                let Some(r) = hbsync_engine::reconcile::taken_by(&input, n) else {
                    return true;
                };
                let removed_here = input.local.ancestors(r);
                !covering(n).into_iter().any(|c| {
                    r == c || removed_here.contains(&c) || input.remote.ancestors(c).contains(&r)
                })
            });
        }
        let pending = (here.len(), there.len() + taken_there.len());
        let outside_page = |n: &&NodeId| !input.dirty.contains(*n);
        let mut outside = (
            here.iter().filter(outside_page).count(),
            there.iter().filter(outside_page).count(),
        );
        let confirmed = Arc::new(client.confirmed.clone());
        // Held as every synced file: until answered, by the engine's rule (it keeps
        // `guard.wiped` so), over what its store has: the mirror (the plan's view of the drive)
        // and what the scanner reports here.
        let sides = crate::world::ModelSides {
            base: &client.base,
            local: &input.local,
            live: &|n| remote.contains(n),
            taken: &|n| taken.contains(&n),
            drive: &|n| remote.get(n).map(|s| s.parent),
            server: &self.server,
            coords: client.coords,
        };
        let wiped: HashSet<NodeId> = client
            .wiped
            .iter()
            .copied()
            .filter(|n| {
                let Ok(keep) = hbsync_engine::held::keep_held(*n, confirmed.contains(n), &sides);
                keep
            })
            .collect();
        let synced_files = client
            .base
            .iter()
            .filter(|(_, s)| s.kind == NodeKind::File)
            .count();
        let scope = client.scope();
        let opts = Options {
            device: client.name.clone(),
            computer: client.computer.clone(),
            date: "2026-10-08".into(),
            guarding: Guarding {
                settings: DeleteGuard {
                    min: self.guard.unwrap_or_default(),
                    fraction: 0.0,
                    allow: self.guard.is_none() || self.faults.engine_unguarded,
                },
                synced: synced_files,
                confirmed: Arc::clone(&confirmed),
                wiped: Arc::new(wiped.clone()),
                pending,
                ..Guarding::default()
            },
            piece,
            ..Options::default()
        };
        let masking = Masking {
            filter: &client.filter,
            scope: &scope,
            read_only: client.read_only,
        };
        // Ids the client or the server knows are taken, as in the executor's state DB.
        let known = |id: NodeId| {
            client.local.contains(id) || client.base.contains(id) || self.server.ever.contains(&id)
        };
        let plan = reconcile_with_known(&input, &opts, masking, known);
        // A member that writes plans only what it may (§13): a change of a node it may change,
        // where the drive has it, or its move between two folders it may change (or into one
        // the plan makes there); a node made in such a folder (or in one the plan makes
        // there); a node it may change removed, a folder only with all it reads in it.
        // Nothing at the top, and no name another node of the drive holds, as it reads it.
        if client.writes {
            // (Not onto its own name spelled otherwise: what holds that with it did before.)
            let taken = |node: NodeId, parent: NodeId, name: &str| {
                let key = hbsync_platform::name::name_key;
                let its_own = (input.remote.get(node))
                    .is_some_and(|r| r.parent == parent && key(&r.name) == key(name));
                !its_own && input.remote.child_named(parent, name, Some(node)).is_some()
            };
            let made: HashSet<NodeId> = (plan.ops.iter().chain(&plan.held))
                .filter(|op| matches!(op, Op::RemoteCreate { .. }))
                .map(Op::node)
                .collect();
            let adds_to = |folder: &NodeId| input.writable.contains(folder);
            let overstep = (plan.ops.iter().chain(&plan.held)).find(|op| match op {
                Op::RemoteUpdate {
                    node, parent, name, ..
                } => {
                    // Into a folder it may add to, or one this plan makes in such a folder.
                    let into = adds_to(parent) || made.contains(parent);
                    let moves =
                        |r: &NodeState| r.parent != *parent && !(into && adds_to(&r.parent));
                    !input.writable.contains(node)
                        || input.remote.get(*node).is_none_or(moves)
                        || taken(*node, *parent, name)
                }
                Op::RemoteTags { node, .. } => !input.writable.contains(node),
                // A removal: of a node it may change, a folder with all it reads in it.
                Op::RemoteDelete { node, .. } => {
                    let may = |n: &NodeId| input.writable.contains(n);
                    !input.remote.subtree(*node).iter().all(may)
                }
                Op::RemoteCreate {
                    node, parent, name, ..
                } => {
                    input.remote.contains(*node)
                        || !(adds_to(parent) || made.contains(parent))
                        || taken(*node, *parent, name)
                }
                op => op.writes_remote(),
            });
            let name = &client.name;
            self.ledger
                .read_only_wrote(|| overstep.map(|op| format!("{name} planned {op:?}")));
        }
        // A file outside the page whose removal from the drive the plan makes or holds (what a
        // folder's delete here took along, planned with it) is the plan's own, not another
        // page's.
        if outside.0 > 0 {
            let removing: HashSet<NodeId> = plan
                .ops
                .iter()
                .chain(&plan.held)
                .filter(|op| matches!(op, Op::RemoteDelete { .. }))
                .map(Op::node)
                .collect();
            outside.0 -= here
                .iter()
                .filter(|n| outside_page(n) && removing.contains(n))
                .count();
        }
        // A taken-along file gone there is outside the page unless it is in it, or this plan's
        // delete here takes it (what that expects: not what the plan moves out of it first),
        // held or not: a held one's files are counted with what is held.
        if !taken_there.is_empty() {
            let deleted: HashSet<NodeId> = plan
                .ops
                .iter()
                .chain(&plan.held)
                .filter_map(|op| match op {
                    Op::LocalDelete { subtree, .. } => Some(subtree.iter().copied()),
                    _ => None,
                })
                .flatten()
                .collect();
            outside.1 += taken_there
                .iter()
                .filter(|n| !input.dirty.contains(n) && !deleted.contains(n))
                .count();
        }
        if self.faults.page_size.is_some() {
            client
                .pages
                .borrow_mut()
                .own
                .add(&plan.waits_for_pages, &plan.waits_together);
        }
        // Every fourth plan (each costs a state DB and three more plans), until a difference
        // is found (it is reported).
        let mut counted = false;
        if self.faults.narrow_check && !self.ledger.found_narrow_differs() {
            self.faults.narrow_rounds += 1;
            if self.faults.narrow_rounds.is_multiple_of(4) {
                let round = self.faults.narrow_rounds / 4;
                let what = self.check_narrow(c, &input, &opts, &known, &plan, round, &all);
                self.ledger.narrow_differs(|| what);
                counted = true;
            }
        }
        if self.faults.held_check && !self.ledger.found_narrow_differs() {
            let what = self.check_held(c, &input, &opts, &known, &plan, &all, !counted);
            self.ledger.narrow_differs(|| what);
        }
        // The files here not hashed yet (as the engine's view holds them: a row without a state
        // only waits), for the oracle's checks of the plan.
        let unhashed: HashSet<NodeId> = input
            .local_unhashed
            .iter()
            .copied()
            .filter(|n| input.local.contains(*n))
            .collect();
        let (ops, held_ops) = (planned(&plan.ops), planned(&plan.held));
        self.ledger.plan_made(
            &PlanSeen {
                client: &client.name,
                local: &input.local,
                base: &input.base,
                remote: &remote,
                filter: &client.filter,
                unhashed: &unhashed,
                named: (&plan.unhashed, &plan.waiting),
                ops: &ops,
                held: &held_ops,
                all_ops: &plan.ops,
                all_held: &plan.held,
                synced_files,
                confirmed: &confirmed,
                wiped: &wiped,
                pending,
                outside,
            },
            self.guard,
        );
        if !plan.ops.is_empty() {
            self.note(|sim| format!("plan {}: {:?}", sim.clients[c].name, plan.ops));
            self.note(|sim| {
                let (client, blobs) = (&sim.clients[c], sim.ledger.blobs());
                format!(
                    "  local:  {:?}\n  base:   {:?}\n  remote: {:?}",
                    view_with(&client.local, blobs),
                    view_with(&client.base, blobs),
                    view_with(&remote, blobs)
                )
            });
        }
        self.conflicts += plan.conflicts.len();
        // For the oracle: what a delete had taken along when this plan was made.
        let taken = self
            .taken_along()
            .into_iter()
            .map(|n| (n, self.server.live[&n].remote.version))
            .collect();
        self.ledger.planned_with(c, taken);
        // What the drive refused as it is isn't sent again (as `Engine::refused_out`).
        let (ops, refused) = if !self.faults.refusing {
            (plan.ops.clone(), Vec::new())
        } else {
            let client = &self.clients[c];
            let split = hbsync_engine::refused::take_refused(
                plan.ops.clone(),
                |op| {
                    Ok::<_, Infallible>(
                        client.refused.get(&(op.node(), op.kind())).is_some_and(
                            |(key, refused)| *refused && *key == refusal_key(client, op),
                        ),
                    )
                },
                |node| {
                    let local = client.local.get(node).map(|s| (s.parent, s.name.clone()));
                    let folders = [&client.local, &client.base, &remote]
                        .iter()
                        .filter_map(|t| t.get(node).map(|s| s.parent))
                        .collect();
                    Ok(hbsync_engine::refused::Place { local, folders })
                },
                client.os != Os::Linux,
            );
            let Ok(split) = split;
            split
        };
        let waiting: Vec<Op> = match self.faults.refusing {
            true => plan
                .ops
                .iter()
                .filter(|op| !ops.contains(op) && !refused.contains(op))
                .cloned()
                .collect(),
            false => Vec::new(),
        };
        let client = &mut self.clients[c];
        // As the engine's round, once its checks have read the marks, unless its view reached
        // the held deletes out of the dirty set (`HeldDeletes::take_reached`: they are dirty
        // again, `plan_again`, and the round changes no mark): the page's marks read clean go,
        // the rest of them stay; what its held deletes take out of the dirty set
        // (`held::out_of_dirty`) is kept for the sweep's end (`Pages::held_out`, as the engine's
        // `HoldOut::add`: what a page plans again is its own again); and a clash's loser outside
        // the page the run is sent to rename (`pages::losers_sent`) is marked.
        if self.faults.page_size.is_some() {
            let pages = client.pages.get_mut();
            // Whether the view reached the held deletes out of the dirty set (`held::reaches`:
            // this view is the trees whole, with nothing of the drive outside it to read).
            let reached = !pages.out.is_empty() && {
                let out: HashSet<NodeId> = pages.out.iter().copied().collect();
                hbsync_engine::held::touches(&input, &out)
            };
            if reached {
                let out = std::mem::take(&mut pages.out);
                pages.marks.extend(out);
            } else {
                let clean: HashSet<NodeId> = plan.clean.iter().copied().collect();
                let page: Vec<NodeId> = input.dirty.iter().copied().collect();
                let (_, out) = hbsync_engine::held::out_of_dirty(&plan, &page);
                let losers = hbsync_engine::pages::clash_losers(&plan.conflicts, &page);
                pages.held_out.retain(|n| !input.dirty.contains(n));
                pages.held_out.extend(out);
                for n in page {
                    if clean.contains(&n) {
                        pages.marks.remove(&n);
                    } else {
                        pages.marks.insert(n);
                    }
                }
                pages
                    .marks
                    .extend(hbsync_engine::pages::losers_sent(losers, &ops));
            }
        }
        client.blocked = refused
            .into_iter()
            .map(|op| (op, true))
            .chain(waiting.into_iter().map(|op| (op, false)))
            .collect();
        // A confirmation lasts while the plan deletes its node, or its delete waits for a hash;
        // one another page plans, while still dirty, till that page does (the engine's
        // `after_plan`: one undone, clean again, is forgotten).
        let deleting: HashSet<NodeId> = plan
            .ops
            .iter()
            .filter_map(Op::deletes)
            .chain(plan.delete_waits.iter().copied())
            .collect();
        client.confirmed = confirmed
            .iter()
            .copied()
            .filter(|n| deleting.contains(n) || (all.contains(n) && !input.dirty.contains(n)))
            .collect();
        client.held = plan.held.iter().map(Op::node).collect();
        client.wiped = wiped;
        client.wiped.extend(plan.held_wipes.iter().copied());
        if self.faults.refusing {
            client.last_plan = ops.clone();
        }
        client.plan = ops.into_iter().map(|op| (op, 0)).collect();
        // Written by the next plan (hashed then): the scan asks for it.
        client.hashing = !client.writing.is_empty();
        client.writing.clear();
        client.removed_by_plan.clear();
        client.unremoved.clear();
        // A plan made since sends what the user does from now on.
        self.ledger.tags.planned(c);
        client.planned_local = client.local.clone();
        client.planned_remote = remote;
        client.planned_refs = std::mem::take(&mut input.remote_refs).into_iter().collect();
        client.planned_removed = (input.removed.iter())
            .map(|(f, r)| {
                let (kind, version) = (r.state.kind, removed_refs[f]);
                (*f, SeenRemoved { kind, version })
            })
            .collect();
        self.faults.plans += 1;
        client.pulls = (self.faults.pulls).unwrap_or(self.faults.plans.is_multiple_of(2));
        client.planned_changed = std::mem::take(&mut input.changed_at).into_iter().collect();
        let server = &self.server;
        client.planned_drive_waits = (server.live.keys().copied())
            .filter(|n| server.waits_for_unreadable(*n))
            .collect();
        let at_base = |n: &NodeId| {
            let n = client.coords.from_drive(*n);
            let base = client.base.get(n);
            (client.local.get(n)).is_some_and(|l| base.is_some_and(|b| l.same_place(b)))
        };
        client.planned_waits = (client.planned_drive_waits.iter().copied())
            .filter(|n| (server.chain_to_unreadable(*n)).is_some_and(|c| c.iter().all(at_base)))
            .collect();
        client.run_settled.clear();
        client.plan_saw = std::mem::take(&mut input.remote);
        for (folder, r) in input.removed {
            if !client.plan_saw.contains(folder) {
                client.plan_saw.insert(folder, r.state);
            }
        }
    }

    /// The scanner keeps no rows for filtered items: one that was tracked loses its node id,
    /// and gets a new one if it ever becomes visible again.
    fn release_filtered(&mut self, c: usize) {
        let hidden = masked(&self.clients[c].local, &self.clients[c].filter);
        let mut tracked: Vec<NodeId> = hidden
            .into_iter()
            .filter(|n| {
                self.clients[c].base.contains(*n)
                    || self.server.ever.contains(n)
                    || self.clients[c].planned_remote.contains(*n)
            })
            .collect();
        tracked.sort();
        for n in tracked {
            let client = &mut self.clients[c];
            client.parked.remove(&n);
            // Its row goes from the scan, and with it the mark of a hash still to read.
            client.unhashed.remove(&n);
            // The user's rule took it out of what this client syncs (§10).
            self.make_new(c, n);
        }
    }

    /// Client `c`'s item of `node` is another item from now on, with a new id of its own (as
    /// the scan gives one it doesn't know). The node has no item here any more: where it was
    /// synced here, its removal from the drive is the user's, as a delete's (the item lives
    /// on as the new one).
    pub(crate) fn make_new(&mut self, c: usize, node: NodeId) {
        let new = self.ids.fresh();
        rekey_client(&mut self.clients[c], node, new);
        self.retrack(c, node, new);
        self.user_removed(c, node);
        self.note(|_| format!("c{c}: {node:?}'s item is a new one, {new:?}"));
    }

    /// The folders in Recently deleted that the live nodes of `remote` (client `c`'s view of
    /// the drive) are in, and the removed ones above them, and the server's time of each live
    /// node's version, as the engine's view has them; and each removed one's version there.
    pub(crate) fn removed_seen(
        &self,
        c: usize,
        remote: &Tree,
    ) -> (
        HashMap<NodeId, Removed>,
        HashMap<NodeId, i64>,
        HashMap<NodeId, RemoteRef>,
    ) {
        let client = &self.clients[c];
        let outside = client.scope().outside;
        let mut removed: HashMap<NodeId, Removed> = HashMap::new();
        let mut refs = HashMap::new();
        for mut folder in hbsync_engine::view::looked_up_removed(remote, client.coords.top) {
            while !removed.contains_key(&folder)
                && let Some((state, version)) = self.removed_as_seen(c, folder, &outside)
            {
                let parent = state.parent;
                // Known at once, the engine's own removal's too: the write's answer has it.
                let at = time(version.version);
                removed.insert(folder, Removed { at, state });
                refs.insert(folder, version);
                folder = parent;
            }
        }
        let changed_at = remote
            .ids()
            .filter_map(|id| {
                let n = self.server.live.get(&client.coords.to_drive(id))?;
                Some((id, time(n.remote.version)))
            })
            .collect();
        (removed, changed_at, refs)
    }

    /// What the removals of folders took along of client `c`'s view of the drive `remote`, by
    /// the plan's rule (`reconcile::taken_along`).
    pub(crate) fn taken_seen(&self, c: usize, remote: &Tree) -> HashSet<NodeId> {
        let (removed, changed_at, _) = self.removed_seen(c, remote);
        let input = Input {
            remote: remote.clone(),
            removed,
            changed_at,
            ..Default::default()
        };
        hbsync_engine::reconcile::taken_along(&input, &HashSet::new())
    }

    /// Whether a member's `op` is a write it may make, by what the drive says now (the
    /// engine's `Executor::may_change`): a change of a file it may change, where the drive
    /// has it, or its move between two folders it may change; a node made in such a folder.
    pub(crate) fn may_change(&self, op: &Op) -> bool {
        let editable = |node: NodeId| self.server.editable_node(node);
        let changes = |to: Option<NodeId>| {
            editable(op.node()).is_some_and(|on_drive| match to {
                Some(to) if to != on_drive.state.parent => {
                    editable(to).is_some() && editable(on_drive.state.parent).is_some()
                }
                _ => true,
            })
        };
        match op {
            Op::RemoteUpdate { parent, .. } => changes(Some(*parent)),
            Op::RemoteTags { .. } => changes(None),
            // (A folder's removal: with all the member reads in it its to change, now.)
            Op::RemoteDelete { node, .. } => {
                let tree = self.server.tree();
                changes(None) && (tree.subtree(*node).into_iter()).all(|n| editable(n).is_some())
            }
            Op::RemoteCreate { parent, .. } => editable(*parent).is_some(),
            _ => false,
        }
    }

    /// Executes the next planned operation. Returns `false` if the plan is empty.
    pub(crate) fn step(&mut self, c: usize) -> bool {
        if !self.clients[c].added {
            return false;
        }
        if let Some(ran) = self.as_member(c, |sim| sim.step(c)) {
            return ran;
        }
        let Some((op, attempts)) = self.clients[c].plan.pop_front() else {
            return false;
        };
        let node = op.node();
        // What a pull brought since the plan, where the run reads the drive as it is.
        if self.clients[c].pulls {
            self.made_again(c, node);
        }
        // Every remote write that lands stays in the folder's part of the drive (§12): what it
        // writes, and where to (judged before it runs; one refused on its version wrote nothing).
        let breach = self.breaches(c, &op);
        // A move to where the item already is puts nothing in place.
        let moves = match &op {
            Op::LocalMove { parent, name, .. } => self.clients[c]
                .local
                .get(node)
                .is_none_or(|l| (&l.parent, &l.name) != (parent, name)),
            _ => true,
        };
        let placement = matches!(op, Op::LocalDownload { .. } | Op::LocalMkdir { .. });
        let synced_before = self.clients[c].base.contains(node);
        // What the item held of tags before the operation (nothing where there was none).
        let local_before = self.clients[c].local.get(node).cloned();
        let before_tags = local_before.as_ref().map(|l| l.tags.clone());
        let fresh = local_before.is_none();
        // The version of its file a remote write replaces (none: a file it makes).
        let replaced = match self.clients[c].meanwhile {
            Some(_) => self.server.node(node).map(|(n, r)| (n.clone(), r)),
            None => None,
        };
        if self.clients[c].read_only && !self.clients[c].writes && op.writes_remote() {
            let name = &self.clients[c].name;
            self.ledger
                .read_only_wrote(|| Some(format!("{name} {op:?}")));
        }
        // Whether the operation writes what waits for a folder no client reads, judged as the
        // plan saw it and as the drive is now (`Client::planned_waits`, as the client's folder
        // sees the drive: a member reads such a node at its top): a write of a node that waits,
        // or into one; or a placement here of one. One moved there after the plan keeps its
        // version, under a folder moved there: what was planned before lands, as it would have
        // just before.
        let waits = |n: NodeId, planned: &BTreeSet<NodeId>| {
            let n = self.clients[c].coords.to_drive(n);
            planned.contains(&n) && self.server.waits_for_unreadable(n)
        };
        let (held, there) = (
            &self.clients[c].planned_waits,
            &self.clients[c].planned_drive_waits,
        );
        // Not checked: a delete of one (a user's delete here of what is in a folder moved there
        // is rightly sent); a write of one held here elsewhere than its base has it, or below a
        // folder so held (the engine may rightly send it); a placement of one that waits only
        // through a folder in Recently deleted.
        let waited = match &op {
            Op::RemoteUpdate { parent, .. } => waits(node, held) || waits(*parent, held),
            Op::RemoteTags { .. } => waits(node, held),
            Op::RemoteCreate { parent, .. } => waits(*parent, held),
            Op::LocalMkdir { .. } | Op::LocalDownload { .. } => waits(node, there),
            _ => false,
        };
        // A member that writes: what the engine's executor leaves for a later plan unsent
        // first (on its way in this sync, into a folder on its way, held after three in a
        // row: [`Sim::held_back`]); then its last guard, by what the drive says as the write
        // runs (a share turned back to reading since the plan stops it here); then what its
        // own server answers ([`Sim::member_sends`]). On its way, the op is left for a later
        // plan (the engine's `Outcome::Wait`: dirty, not refused), not asked again in this
        // sync.
        let member_write = self.clients[c].writes && op.writes_remote();
        let held_back = match member_write {
            true => self.held_back(c, &op),
            false => None,
        };
        let outcome = if let Some(why) = held_back {
            self.clients[c].on_its_way.insert(node);
            self.note(|_| format!("  Waiting ({why}) {op:?}"));
            Outcome::Skip
        } else if member_write && !self.may_change(&op) {
            Outcome::Skip
        } else if member_write {
            match self.member_sends(c, &op) {
                Some(MemberAnswer::OnItsWay) => {
                    let client = &mut self.clients[c];
                    client.waits += 1;
                    client.on_its_way.insert(node);
                    self.note(|_| format!("  Wait (on its way) {op:?}"));
                    Outcome::Skip
                }
                Some(MemberAnswer::Landed) => {
                    self.record_remote(c, node);
                    Outcome::Done
                }
                None => self.execute(c, &op),
            }
        } else {
            self.execute(c, &op)
        };
        // A remote write done: their server takes this identity's writes (`Heard::ended`).
        if matches!(outcome, Outcome::Done | Outcome::Landed) && op.writes_remote() {
            self.clients[c].waits = 0;
        }
        // What it read before its write, as the executor's (a pull landing before its commit
        // changes nothing of it).
        let (mut placed_from, read) = self.take_read();
        // Checked and done here, not committed yet: another device's change of the node may
        // be pulled now ([`Action::PullMidLocal`]).
        if outcome == Outcome::Done
            && let Some((on, change)) = self.clients[c].pull_mid_local
            && pulled_on(&op, on)
        {
            self.clients[c].pull_mid_local = None;
            self.pull_mid_local(c, node, change);
        }
        let landed = outcome == Outcome::Landed;
        let remote_write = outcome == Outcome::Done && op.writes_remote();
        let outcome = if landed { Outcome::Done } else { outcome };
        if outcome == Outcome::Done {
            // The sweep did something: its held deletes stay dirty (the engine's `progress`).
            self.clients[c].pages.get_mut().busy = true;
            self.clients[c].refused.remove(&(node, op.kind()));
            let name = &self.clients[c].name;
            self.ledger
                .wrote_outside_scope(|| breach.then(|| format!("{name} {op:?}")));
            self.ledger
                .wrote_waiting(|| (waited && !landed).then(|| format!("{name} {op:?}")));
            let server = &self.server;
            self.ledger.dangling_write(|| {
                let parent_unknown = server.live.get(&node).is_some_and(|n| {
                    !n.state.parent.is_root() && !server.ever.contains(&n.state.parent)
                });
                parent_unknown.then(|| format!("c{c} {op:?}"))
            });
        }
        if outcome != Outcome::Done {
            self.note(|_| format!("  {outcome:?} {op:?}"));
        }
        let retried = outcome == Outcome::Retry && attempts < 3;
        if retried {
            self.clients[c].plan.push_back((op.clone(), attempts + 1));
        }
        // A folder's removal that ended without removing it holds back what is in it until
        // the next plan (the executor's `Schedule`).
        if matches!(op, Op::RemoteDelete { .. }) && outcome != Outcome::Done && !retried {
            self.clients[c].unremoved.insert(node);
        }
        if matches!(outcome, Outcome::Fetched | Outcome::Aside) {
            // Put in place and committed (a download), or checked and unlinked (a delete), by
            // the next step, whatever happens meanwhile.
            self.clients[c].plan.push_front((op, attempts));
            return true;
        }
        // Now and then a tag write fails (the item keeps what it held, a placed one holds none,
        // read so), or a placement's commit fails once its item is in place.
        let (mut tag_failed, mut commit_failed) = (false, false);
        let writes_tags = placement || matches!(op, Op::LocalTags { .. });
        if outcome == Outcome::Done && writes_tags && !landed {
            self.faults.writes += 1;
            let os = self.clients[c].os;
            // A folder made with none to write holds none, the write failing or not (the
            // executor's: it claims none).
            let nothing = matches!(&op, Op::LocalMkdir { tags, .. }
                if !tags.iter().any(|t| hbsync_platform::tags::holds(t, os)));
            tag_failed = os != Os::Windows
                && !nothing
                && (std::mem::take(&mut self.faults.fail_tags_next)
                    || self.faults.writes % 13 == 7);
            let recorded = matches!(op, Op::LocalDownload { .. })
                || matches!(op, Op::LocalMkdir { .. }) && synced_before && read.acted().is_some();
            commit_failed = recorded
                && (std::mem::take(&mut self.faults.fail_commit_next)
                    || self.faults.writes % 11 == 5);
        }
        // A tag write that fails leaves the item as it was (a tag write: nothing recorded), or a
        // placed item with none (what it holds, as read, is what settles: the executor's; where
        // that read fails too, it takes what the item held before, which is the same).
        if tag_failed {
            // A download whose failed write would lose a tag the item there holds and the drive
            // doesn't, or forget one removed here (the user's, not sent up yet) isn't put in
            // place: the item stays as it was, for a retry, the plan sending the change up
            // meanwhile (the executor's).
            if let Op::LocalDownload { tags, .. } = &op
                && let Some(record) = &placed_from
                && before_tags.as_ref().is_some_and(|held| {
                    let (os, drive) = (self.clients[c].os, &record.state.tags);
                    hbsync_engine::exec::tags_lost(held, tags, drive, os)
                        || hbsync_engine::exec::removal_forgotten(held, tags, drive)
                })
            {
                let client = &mut self.clients[c];
                match local_before {
                    Some(state) => client.local.insert(node, state),
                    None => client.local.remove(node),
                };
                self.note(|_| format!("  tags not written, not placed: {op:?}"));
                if attempts < 3 {
                    self.clients[c].plan.push_back((op, attempts + 1));
                }
                return true;
            }
            let client = &mut self.clients[c];
            if let Some(mut state) = client.local.get(node).cloned() {
                state.tags = match &op {
                    Op::LocalTags { .. } => before_tags.clone().unwrap_or_default(),
                    _ => Tags::default(),
                };
                client.local.insert(node, state);
            }
            if let Op::LocalDownload { tags, .. } | Op::LocalMkdir { tags, .. } = &op {
                let refused = before_tags.iter().flat_map(Tags::iter).chain(tags.iter());
                for tag in refused {
                    // The item no longer holds what this client's user added to it: the add
                    // stays with the node (on the drive, or nowhere), not with the item (a
                    // conflict copy made of it later doesn't take it along).
                    self.ledger.tags.detach((c, node, tag.name.clone()));
                }
            }
        }
        if commit_failed {
            let record = match &op {
                Op::LocalDownload { .. } => placed_from.take(),
                _ => read.acted().cloned(),
            };
            if let Some(record) = record {
                let client = &self.clients[c];
                let windows = client.os == Os::Windows;
                let written = client.local.get(node).map(|l| l.tags.held_by(client.os));
                // Where the volume keeps no tags, the record claims none (the executor's
                // `placed_tags`), a folder's as a file's.
                let tags = match &op {
                    _ if tag_failed || windows => None,
                    _ => written,
                };
                let prior = match &op {
                    Op::LocalDownload { .. } if windows => None,
                    Op::LocalDownload { .. } => Some(before_tags.clone().unwrap_or_default()),
                    _ => Some(Tags::default()),
                };
                // The operation ends, and recovery settles what it put in place right away, by
                // that item alone (no other is read again, as the executor's).
                self.keep_record(c, &op, record, tags, prior, fresh);
                if let Some(p) = self.clients[c].placing.get(&node).cloned()
                    && self.record_there(c, node, &p)
                {
                    self.clients[c].placing.remove(&node);
                    // Gone as its mirror reads: a folder's, as its step read it.
                    let gone = match &op {
                        Op::LocalMkdir { .. } if self.clients[c].pulls => !read.live,
                        _ => self.gone_for(c, node),
                    };
                    if !self.settle_record(c, node, &p, gone) {
                        self.clients[c].placing.insert(node, p);
                    }
                    self.ops_executed += 1;
                    let client = &mut self.clients[c];
                    if let Some(state) = client.local.get(node).cloned() {
                        client.planned_local.insert(node, state);
                    }
                }
                return true;
            }
        }
        if outcome == Outcome::Done {
            // A remote write sends up what this client's user added to the node's tags; a create
            // that found the node there (another device brought it back) wrote nothing.
            if let Op::RemoteTags { tags, .. }
            | Op::RemoteUpdate { tags, .. }
            | Op::RemoteCreate { tags, .. } = &op
                && !landed
            {
                let now = self.server.now();
                for tag in tags.iter() {
                    self.ledger.tags.sent(c, node, &tag.name, now);
                }
            }
            if matches!(
                op,
                Op::LocalMove { .. }
                    | Op::LocalDelete { .. }
                    | Op::LocalFork { .. }
                    | Op::LocalDownload { .. }
            ) {
                self.clients[c].parked.remove(&node);
            }
            self.ops_executed += 1;
            if let Op::LocalFork { new_node, .. } = op
                && let Some(at) = self.settle(c, new_node)
            {
                self.clients[c].run_settled.insert(new_node, at);
            }
            // The executor's row follows its own local write: a later write in the plan checks
            // the item against that, not against the plan's view of it.
            if matches!(
                op,
                Op::LocalMkdir { .. }
                    | Op::LocalMove { .. }
                    | Op::LocalTags { .. }
                    | Op::LocalDownload { .. }
            ) {
                let client = &mut self.clients[c];
                if let Some(state) = client.local.get(node).cloned() {
                    client.planned_local.insert(node, state);
                }
            }
            // A local write settles against the drive's version it acted on; a download against
            // its record, with the bytes it fetched.
            if matches!(
                op,
                Op::LocalMkdir { .. } | Op::LocalDownload { replace: false, .. }
            ) {
                self.placed_back(c, node);
            }
            let record = placed_from.take();
            let against = match &op {
                Op::LocalDownload { .. } => Against::placed(record.as_ref()),
                Op::LocalMkdir { .. } => Against::placed(read.acted()),
                Op::LocalMove { .. } if moves => Against::placed(op.drive()),
                _ => Against::acted(op.drive()),
            };
            // A transfer just made the bytes equal; one that landed earlier holds what the item
            // held then: compared (as the executor does).
            // A placement settles as its recovery would: not by what the plan settled.
            let ours = match &op {
                Op::LocalDownload { .. } | Op::LocalMkdir { .. } => None,
                _ => self.clients[c].run_settled.get(&node).copied(),
            };
            // What it did to the item's tags, as the executor records it.
            let client = &self.clients[c];
            let windows = client.os == Os::Windows;
            let written = client.local.get(node).map(|l| l.tags.clone());
            let (before, written) = (before_tags.unwrap_or_default(), written.unwrap_or_default());
            let wrote = TagWrite::Wrote {
                before: &before,
                written: &written,
            };
            let tags = match &op {
                // A failed tag write: what the item holds read back, unchanged (the executor's).
                Op::LocalTags { .. } if tag_failed => wrote,
                _ if tag_failed => TagWrite::Unknown,
                Op::LocalTags { .. } if windows => TagWrite::Nothing,
                Op::LocalDownload { .. } if windows => TagWrite::Unknown,
                Op::LocalMkdir { .. } if read.acted().is_none() => TagWrite::Agreed,
                // Where the volume keeps no tags, the record claims none it wrote, and recovery
                // reads that so: not known (the executor's `placed_tags`, from its record).
                Op::LocalMkdir { .. } if windows => TagWrite::Unknown,
                Op::LocalTags { .. } | Op::LocalDownload { .. } | Op::LocalMkdir { .. } => wrote,
                Op::LocalMove { .. } => TagWrite::Nothing,
                _ => TagWrite::Agreed,
            };
            // A folder made from Recently deleted (restored, its RemoteCreate to follow) settles
            // against the version there, as any placement does: the base until the restore
            // settles, as the executor's.
            let restored = match &op {
                Op::LocalMkdir { drive: None, .. } if !self.clients[c].base.contains(node) => {
                    read.removed()
                }
                _ => None,
            };
            // One synced here before, its tag write failed, keeps its base but for a tag that
            // didn't reach it and the drive's last version holds (the executor's).
            if let Op::LocalMkdir { drive: None, .. } = &op
                && tag_failed
                && read.acted().is_none()
                && let Some(b) = self.clients[c].base.get(node).cloned()
                && let Some(held) = self.clients[c].local.get(node).map(|l| l.tags.clone())
            {
                let last = read.removed().map(|d| &d.state.tags);
                let tags = not_reached(&b.tags, &held, last.unwrap_or(&b.tags));
                self.clients[c].base.insert(node, NodeState { tags, ..b });
            }
            let against = match restored {
                Some(d) => Against::placed(Some(d)),
                None => against,
            };
            // A fork settles its copy only (above): the node's base stays as it is, wanted (the
            // executor's).
            let at = match op {
                Op::LocalFork { .. } => None,
                // A move out settles nothing: the bases stay, planned again (the executor's).
                Op::LocalEvict { .. } => None,
                // A folder made here with nothing to settle against, its mirror holding no live
                // version of it: the base stays (the executor's settle finds no mirror row).
                Op::LocalMkdir { drive: None, .. } if restored.is_none() && !read.live => None,
                _ => self.settle_against(c, node, against, op.is_transfer() && !landed, tags, ours),
            };
            if let Some(at) = at {
                self.clients[c].run_settled.insert(node, at);
            }
            if fresh && matches!(op, Op::LocalDownload { .. } | Op::LocalMkdir { .. }) {
                let from = restored.or(read.acted());
                self.new_item_settled(c, node, from.map(|d| &d.state));
            }
            // Committed: the old version a download replaced goes, if still what it was.
            if matches!(op, Op::LocalDownload { .. }) && !self.faults.keep_replaced {
                self.unlink_replaced(c, node);
            }
        }
        if remote_write && let Some(pick) = self.clients[c].meanwhile.take() {
            self.meanwhile(c, node, replaced, pick);
            if let Op::RemoteTags { tags, .. }
            | Op::RemoteUpdate { tags, .. }
            | Op::RemoteCreate { tags, .. } = &op
            {
                self.ledger.tags.answer_superseded(c, node, tags);
            }
        }
        true
    }

    /// Client `c` settled `node`'s base once it put a new item there (none was there before),
    /// from `drive` (the version it came from, if known): a tag the base keeps that neither the
    /// item nor that version holds is the known limit (`Limit::NewItemKeepsBaseTag`).
    pub(crate) fn new_item_settled(&mut self, c: usize, node: NodeId, drive: Option<&NodeState>) {
        let client = &self.clients[c];
        let lacks =
            |s: Option<&NodeState>, name: &str| s.is_none_or(|s| s.tags.get(name).is_none());
        let item = client.local.get(node);
        let kept: Vec<String> = client
            .base
            .get(node)
            .iter()
            .flat_map(|b| b.tags.iter())
            .map(|t| t.name.clone())
            .filter(|name| lacks(item, name) && lacks(drive, name))
            .collect();
        for name in kept {
            self.ledger.tags.kept_on_new_item(c, node, &name);
        }
    }

    /// Another device changes `node` between client `c`'s local operation's check and its
    /// commit, and the account pulls it ([`Action::PullMidLocal`], `change`): edits it where
    /// it is a file (`change` not 2), else removes it, or restores it from Recently deleted.
    ///
    /// [`Action::PullMidLocal`]: crate::Action::PullMidLocal
    fn pull_mid_local(&mut self, c: usize, node: NodeId, change: usize) {
        if node == NodeId::RECOVERED || Role::of(node).is_some() {
            return;
        }
        if let Some(what) = self.drive_change(node, change % 3 != 2) {
            self.note(|_| format!("  pulled mid-commit of c{c} {node}: {what}"));
        }
    }

    /// Another device changes `node` on the drive: restores it where it is removed, else edits
    /// it where it is a file and `edit` says so, else removes it. What it did; `None` where the
    /// drive never had it.
    fn drive_change(&mut self, node: NodeId, edit: bool) -> Option<&'static str> {
        let (kind, removed) = self
            .server
            .node(node)
            .map(|(n, removed)| (n.state.kind, removed))?;
        Some(match (kind, removed) {
            (_, true) => {
                self.restore_with(node);
                "restored"
            }
            (NodeKind::File, false) if edit => {
                let version = VersionTag(self.server.uuid());
                self.edit_on_drive(node, version);
                "edited"
            }
            _ => {
                self.remove_live([node], true);
                "removed"
            }
        })
    }

    /// Another device changes `node`, which client `c`'s remote write over `replaced` (the
    /// node as the drive had it, removed or not; `None`: a node it made) just left on the
    /// drive, and the account pulls that change before the write's answer is recorded
    /// ([`Action::Meanwhile`], `pick`). The node has settled against the answer already (as the
    /// executor's settle does where a pull superseded it: as if the pull came after). The
    /// store's record of the answer ([`AccountTx::answered`]) is checked on a store holding the
    /// node as before the write: alone, the answer goes in; after the pull's change, that
    /// stays.
    ///
    /// [`Action::Meanwhile`]: crate::Action::Meanwhile
    /// [`AccountTx::answered`]: hbsync_state::AccountTx::answered
    fn meanwhile(
        &mut self,
        c: usize,
        node: NodeId,
        replaced: Option<(ServerNode, bool)>,
        pick: usize,
    ) {
        if node == NodeId::RECOVERED || Role::of(node).is_some() {
            return;
        }
        let Some(answer) = self.server.node(node).map(|(n, r)| (n.clone(), r)) else {
            return;
        };
        let alone = self.answer_lands(node, replaced.as_ref(), &answer, None);
        self.drive_change(node, pick % 2 == 1);
        self.note(|_| format!("  meanwhile {node}: removed {}, pick {pick}", answer.1));
        // What the pull recorded: the drive's node now.
        let Some(now) = self.server.node(node).map(|(n, r)| (n.clone(), r)) else {
            return;
        };
        let raced = self.answer_lands(node, replaced.as_ref(), &answer, Some(&now));
        let name = &self.clients[c].name;
        let held = |n: &(ServerNode, bool)| match n.1 {
            true => (None, Some(n.0.remote.version)),
            false => (Some(n.0.remote.version), None),
        };
        let (want_alone, want_raced) = (held(&answer), held(&now));
        self.ledger.answer_undid(|| match (alone, raced) {
            (Ok(alone), Ok(raced)) if alone == want_alone && raced == want_raced => None,
            got => Some(format!(
                "{name} {node}: the store holds {got:?} (alone, after the pull; live, removed), \
                 the drive {want_alone:?} then {want_raced:?}"
            )),
        });
    }

    /// Where a store holding `node` as `replaced` (live or removed; `None`: not at all), then as
    /// `pulled` (if a pull recorded that), has the node once the answer `answer` (the node as
    /// written, live or removed) is recorded over `replaced`: (its live version, its removed
    /// one). The store is left empty for the next.
    fn answer_lands(
        &mut self,
        node: NodeId,
        replaced: Option<&(ServerNode, bool)>,
        answer: &(ServerNode, bool),
        pulled: Option<&(ServerNode, bool)>,
    ) -> Result<(Option<VersionTag>, Option<VersionTag>), StateError> {
        let removed_at = |n: &ServerNode| Some(time(n.remote.version));
        let row = |n: &ServerNode| crate::narrow::mirror_row(node, &n.state, n.remote);
        let record =
            |s: hbsync_state::AccountTx<'_>, (n, removed): &(ServerNode, bool)| match removed {
                true => s.move_to_removed(&RemovedRow {
                    row: row(n),
                    removed_at: removed_at(n),
                }),
                false => s.put_live(&row(n)),
            };
        let expected = replaced.map(|(n, _)| n.remote.version);
        let answered = match answer.1 {
            true => Answer::removal(expected, row(&answer.0)),
            false => Answer::live(expected, row(&answer.0)),
        };
        let db = match &mut self.answers_db {
            Some(db) => db,
            empty => empty.insert(StateDb::open_in_memory()?),
        };
        db.write(|s| {
            let s = s.account();
            replaced
                .into_iter()
                .chain(pulled)
                .try_for_each(|n| record(s, n))?;
            // As the executor records its own write's answer.
            s.answered_in_run(&answered).map(drop)
        })?;
        db.write(|s| {
            let picture = (
                s.get_mirror(node)?.map(|m| m.version),
                s.removed_by_node(node)?.map(|r| r.row.version),
            );
            // Gone for good long ago, then forgotten: nothing of it left.
            let s = s.account();
            s.forget_file(answer.0.remote.file_id, Some(0))?;
            s.prune_gone(1, 1)?;
            Ok(picture)
        })
    }

    /// Whether `op` of client `c` would write outside its folder's part of the drive: not a copy
    /// of the engine, the scope check [`Sim::step`] records for the oracle.
    fn breaches(&self, c: usize, op: &Op) -> bool {
        let coords = self.clients[c].coords;
        let touched = match op {
            Op::RemoteCreate { parent, .. } => vec![*parent],
            Op::RemoteUpdate { node, parent, .. } => vec![*node, *parent],
            Op::RemoteTags { node, .. } | Op::RemoteDelete { node, .. } => vec![*node],
            _ => Vec::new(),
        };
        // Outside now, unless its plan saw it where it may write: another device moved it
        // since (a race no client can rule out; a decision on what it saw is what counts).
        touched.iter().any(|n| {
            let on_drive = coords.to_drive(*n);
            coords.is_outside(*n)
                || self.known_outside(c, on_drive) && !self.planned_writable(c, *n)
        })
    }

    /// Whether client `c`'s plan saw `node` (in its coordinates) where it may write: in its
    /// part of the drive (a chain of parents reaching its root past no folder it leaves out),
    /// or, for the main folder, at no known place (it repairs such nodes, §12).
    fn planned_writable(&self, c: usize, node: NodeId) -> bool {
        let client = &self.clients[c];
        let main = client.coords.top.is_root();
        let outside = client.scope().outside;
        let left_out = |n: NodeId| outside.contains(&n);
        // Where the plan saw it, whatever the plan's own writes did since; a node the plan made
        // itself is where it made it.
        let parent = |n: NodeId| {
            client
                .plan_saw
                .get(n)
                .or_else(|| client.planned_remote.get(n))
                .map(|s| s.parent)
        };
        let mut at = node;
        let steps = client.plan_saw.len() + client.planned_remote.len();
        for _ in 0..=steps {
            if at.is_root() {
                return true;
            }
            if left_out(at) {
                return false;
            }
            match parent(at) {
                Some(p) => at = p,
                None => return main && at != node,
            }
        }
        main
    }

    /// Applies one op if its guards pass.
    pub(crate) fn execute(&mut self, c: usize, op: &Op) -> Outcome {
        use Outcome::{Done, Retry, Skip};
        let unchanged = |client: &Client, node: NodeId| {
            client.local.get(node) == client.planned_local.get(node)
        };
        // The executor's server-side order guards, against the client's mirror.
        match ready(&self.clients[c], op) {
            Met::Yes => {}
            Met::Later => return Retry,
            Met::NextPlan => return Skip,
        }
        // The drive refuses it as it is: recorded, the operation isn't sent again as it is (a
        // download once its bytes didn't match twice: the first time the drive is read again).
        if self.drive_refuses(c, op) {
            let key = refusal_key(&self.clients[c], op);
            let record = self.clients[c].refused.get(&(op.node(), op.kind()));
            let refused = !matches!(op, Op::LocalDownload { .. })
                || record.is_some_and(|(k, refused)| !refused && *k == key);
            self.clients[c]
                .refused
                .insert((op.node(), op.kind()), (key, refused));
            return Skip;
        }
        // No placement over a record an earlier sync left (recovery kept it): the next plan,
        // once recovery settled it.
        if matches!(op, Op::LocalDownload { .. } | Op::LocalMkdir { .. })
            && self.clients[c].placing.contains_key(&op.node())
        {
            return Skip;
        }
        // Nothing is placed, made or moved into a folder that isn't where the client's rows
        // have it (the user moved or renamed it, or a folder above it, since the plan): the
        // next plan decides, once a scan has seen what is (the executor's look at the folder as
        // it places, `still_goes_into`: the row at that path, and what is on the disk there).
        if let Op::LocalDownload { parent, .. }
        | Op::LocalMkdir { parent, .. }
        | Op::LocalMove { parent, .. } = op
            && !where_its_rows_have_it(&self.clients[c], *parent)
        {
            return Skip;
        }
        let coords = self.clients[c].coords;
        match op.clone() {
            Op::LocalFork {
                node,
                new_node,
                name,
            } => {
                let client = &mut self.clients[c];
                let Some(state) = client.local.get(node).cloned() else {
                    return Skip;
                };
                if !unchanged(client, node) || client.local.contains(new_node) {
                    return Skip;
                }
                // As the executor: a leaving holder is parked; one that stays leaves the copy a
                // numbered name.
                let mut name = name;
                if !park_occupant(client, state.parent, &name, None) {
                    match numbered_name(client, None, state.parent, &name, false) {
                        Some(n) => name = n,
                        None => return Retry,
                    }
                }
                client.local.remove(node);
                client.local.insert(new_node, NodeState { name, ..state });
                // The node's base is wanted (§5), as the executor's.
                if let Some(e) = client.extra.get_mut(&node)
                    && e.content_state.after_fork() != e.content_state
                {
                    e.content_state = e.content_state.after_fork();
                    e.local_hash = None;
                }
                rekey_marks(client, node, new_node);
                self.ledger.tags.forked(c, node);
                self.retrack(c, node, new_node);
                Done
            }
            Op::LocalMkdir {
                node,
                parent,
                name,
                tags,
                drive,
            } => {
                let client = &self.clients[c];
                if client.local.contains(node) {
                    return Skip;
                }
                if !client.local.exists(parent) {
                    return Retry;
                }
                let read = self.mkdir_read(c, node, drive.as_deref());
                let client = &self.clients[c];
                let held = tags.held_by(client.os);
                // Made from Recently deleted, never synced here, with tags to write: restored,
                // changed or purged since the plan (as its mirror reads), the version there may
                // no longer hold them (the executor's).
                let waits = drive.is_none()
                    && !client.base.contains(node)
                    && !held.is_empty()
                    && !read.removed().is_some_and(|d| {
                        hbsync_engine::exec::holds_tags(&tags, &d.state.tags, client.os)
                    });
                self.read = Some(Read::Mkdir(read));
                let client = &mut self.clients[c];
                if waits {
                    return Skip;
                }
                if !park_occupant(client, parent, &name, None) {
                    return Retry;
                }
                client.local.insert(
                    node,
                    NodeState {
                        tags: held,
                        ..NodeState::folder(parent, name)
                    },
                );
                Done
            }
            Op::LocalTags { node, tags, drive } => {
                let remote = match drive {
                    Some(d) => d.base_at.is_none().then_some(d.state),
                    None => self.server_state(c, node),
                };
                let client = &mut self.clients[c];
                let Some(state) = client.local.get(node).cloned() else {
                    return Skip;
                };
                if !unchanged(client, node) {
                    return Skip;
                }
                // No base to record what it writes, and none it founds: it waits (the
                // executor's `tags_recorded`).
                let here = at_place(client, node, &state);
                // Read as the executor's view reads it against that version: what this client
                // doesn't hold (a launcher's bit, tags) is the drive's.
                let founds = |r: &NodeState| {
                    let seen = NodeState {
                        tags: held_tags(client, Some(r), node, &here.tags),
                        content: seen_content(client, Some(r), node, &here),
                        ..here.clone()
                    };
                    Agreement::of(&seen, r, false).founds_base(false)
                };
                if !client.base.contains(node)
                    && !(verdict(client, node).is_sync() && remote.as_ref().is_some_and(founds))
                {
                    return Skip;
                }
                let tags = tags.held_by(client.os);
                client.local.insert(node, NodeState { tags, ..state });
                Done
            }
            Op::LocalDownload {
                node,
                parent,
                name,
                replace,
                keep_x,
                tags,
                ..
            } => {
                let record = match self.clients[c].fetched.remove(&node) {
                    Some(record) => record,
                    None => {
                        // The bytes fetched are the server's current ones; they must be the
                        // mirror's (the executor checks the hash it expects).
                        let client = &self.clients[c];
                        let (Some(server), Some(mirror), Some(&mirror_at)) = (
                            self.server.live.get(&node),
                            client.planned_remote.get(node),
                            client.planned_refs.get(&node),
                        ) else {
                            return Skip;
                        };
                        let content = server.state.content;
                        if !same_bytes(mirror.content, content) {
                            return Skip;
                        }
                        // What it acts on, as the executor decides it: the version the plan
                        // saw while the mirror holds it, or the one this run's own write made
                        // of it since.
                        let ours = client.run_settled.get(&node).map(|v| RemoteRef {
                            version: *v,
                            ..mirror_at
                        });
                        let base_at = client
                            .extra
                            .get(&node)
                            .and_then(|e| e.version)
                            .filter(|_| client.base.contains(node));
                        let expected = content.map(|c| c.hash);
                        let acts = DriveVersion::acted_by_download(
                            op.drive(),
                            mirror_at,
                            expected,
                            ours,
                            base_at,
                        );
                        let record = match acts {
                            Acts::Plan(d) => d.clone(),
                            Acts::Mirror => DriveVersion {
                                state: mirror.clone(),
                                at: mirror_at,
                                base_at,
                            },
                            Acts::Stale => return Skip,
                        };
                        if self.faults.split_downloads {
                            self.clients[c].fetched.insert(node, record);
                            return Outcome::Fetched;
                        }
                        record
                    }
                };
                let content = record.state.content;
                let client = &mut self.clients[c];
                if replace != client.local.contains(node) || !unchanged(client, node) {
                    return Skip;
                }
                self.replaced_checked(c, node, content);
                let client = &mut self.clients[c];
                if !client.local.exists(parent)
                    || client.local.contains(node) && client.local.would_cycle(node, parent)
                    || !park_occupant(client, parent, &name, Some(node))
                {
                    return Retry;
                }
                // An earlier version still aside waits for the next sync's recovery.
                if client.aside.contains_key(&node) {
                    return Skip;
                }
                // The bit the file has here, where the plan keeps it (§1: changed here alone).
                let here = (self.clients[c].local.get(node))
                    .and_then(|l| l.content)
                    .map(|c| c.executable)
                    .filter(|_| keep_x);
                // From another folder: the old version goes aside first (the executor's).
                self.replace_aside(c, node, parent, &name);
                let client = &mut self.clients[c];
                let tags = tags.held_by(client.os);
                // The bit set either way: what the client holds of the drive's (§1), or of
                // the one kept.
                let content = content.map(|c| FileContent {
                    executable: executable_on_disk(client.os, &name, here.unwrap_or(c.executable)),
                    ..c
                });
                client.trusted.remove(&node);
                client.local.insert(
                    node,
                    NodeState {
                        parent,
                        name,
                        kind: NodeKind::File,
                        content,
                        tags,
                    },
                );
                self.read = Some(Read::Download(record));
                Done
            }
            Op::LocalMove {
                node,
                parent,
                name,
                drive,
            } => {
                let client = &mut self.clients[c];
                let Some(state) = client.local.get(node).cloned() else {
                    return Skip;
                };
                if !unchanged(client, node) {
                    return Skip;
                }
                if !client.local.exists(parent)
                    || client.local.would_cycle(node, parent)
                    || !park_occupant(client, parent, &name, Some(node))
                {
                    return Retry;
                }
                // A new name that changes whether the client holds the bit gives the file what
                // it holds now: none for a launcher, else the drive's (the executor's, §1). The
                // name it had is its own, a parked one's at its place.
                let held = |n: &str| holds_executable(client.os, n);
                let had = at_place(client, node, &state).name;
                let mut content = state.content;
                if let Some(c) = content.as_mut()
                    && held(&had) != held(&name)
                {
                    let drive_x = match &drive {
                        Some(d) => d.state.content.map(|c| c.executable),
                        None => client
                            .planned_remote
                            .get(node)
                            .and_then(|r| r.content)
                            .map(|c| c.executable),
                    };
                    c.executable = executable_on_disk(client.os, &name, drive_x == Some(true));
                    client.trusted.remove(&node);
                }
                client.local.insert(
                    node,
                    NodeState {
                        parent,
                        name,
                        content,
                        ..state
                    },
                );
                Done
            }
            Op::LocalDelete { node, subtree } => self.delete_here(c, node, &subtree),
            Op::LocalEvict { node, subtree } => {
                // As the executor: the item as the plan saw it, with what is below it but for a
                // synced item it doesn't expect; out with it, the bases stay. (Of a member that
                // writes, the bases go: one left would read as a delete here, which it sends
                // where the node may be changed.)
                let client = &mut self.clients[c];
                if !client.local.contains(node) || !unchanged(client, node) {
                    return Skip;
                }
                let below = client.local.subtree(node);
                let unexpected = |n: &NodeId| subtree.binary_search(n).is_err();
                if below
                    .iter()
                    .any(|n| unexpected(n) && client.base.contains(*n))
                {
                    return Skip;
                }
                let mut out = Tree::new();
                for n in below {
                    if let Some(state) = client.local.remove(n) {
                        out.insert(n, state);
                    }
                    client.parked.remove(&n);
                    if client.writes {
                        client.base.remove(n);
                        client.extra.remove(&n);
                    }
                }
                client.moved_out.push(out);
                Done
            }
            Op::RemoteCreate {
                node,
                parent,
                name,
                kind,
                tags,
            } => {
                if self.server.live.contains_key(&node) {
                    return Outcome::Landed; // 4105: another device brought it back
                }
                // In Recently deleted: restored at its file id (an edit wins over the delete),
                // unless it holds a version this client never had: that one stays, and this
                // version becomes a new item (as the executor detaches it).
                let (file_id, over) = self
                    .server
                    .removed
                    .get(&node)
                    .map(|r| (r.remote.file_id, r.state.clone()))
                    .unzip();
                let client = &self.clients[c];
                // The local node must still be there, as planned (the executor reads it).
                if !client.local.contains(node) || !unchanged(client, node) {
                    return Skip;
                }
                // A member's, under the id of a node of theirs it doesn't read: their server
                // refuses the new file, and the item gets an id of its own (the executor's
                // `sent_under_an_id_of_its_own`, §13). Nothing was written.
                let theirs_unread = |whole: &Server| whole.node(node).is_some();
                if self.whole.as_ref().is_some_and(theirs_unread)
                    && !self.server.removed.contains_key(&node)
                {
                    let new_node = self.ids.fresh();
                    self.execute(c, &Op::LocalDetach { node, new_node });
                    return Skip;
                }
                let content = match kind {
                    NodeKind::Folder => None,
                    NodeKind::File => sent_content_over(client, node, over.as_ref()),
                };
                if let Some(over) = &over
                    && never_had_over(client, node, over.content, content)
                {
                    let new_node = self.ids.fresh();
                    return self.execute(c, &Op::LocalDetach { node, new_node });
                }
                if kind == NodeKind::File && client.send_hash.contains(&node) {
                    self.ledger.sent_on_send += 1;
                }
                let was = over.as_ref().and_then(|o| o.content).map(|c| c.executable);
                self.x_sent(c, node, was, content);
                // A restore keeps the tags the removed version has (the executor merges them).
                let tags = match &over {
                    Some(o) => self.merged_with_drive(c, node, &tags, &o.tags),
                    None => tags,
                };
                let state = NodeState {
                    parent,
                    name,
                    kind,
                    content,
                    tags,
                };
                // Back on the drive: from Recently deleted, or made again after the purge.
                self.server.removed.remove(&node);
                self.restored_on_drive(node);
                let state = NodeState {
                    parent: coords.to_drive(state.parent),
                    ..state
                };
                // (A new file is shared as its folder is; one put back keeps its own shares.)
                self.server.put_as(node, state, file_id);
                self.record_remote(c, node);
                Done
            }
            Op::RemoteUpdate {
                node,
                expected,
                parent,
                name,
                upload,
                tags,
                ..
            } => {
                let local_content = sent_content(&self.clients[c], node);
                // Over a version this client never had (taken along by a folder's delete):
                // that one stays, and this version becomes a new item (as the executor
                // detaches it).
                if upload
                    && let Some(server) = self.server.live.get(&node)
                    && server.remote.version == expected
                    && never_had_over(&self.clients[c], node, server.state.content, local_content)
                {
                    let client = &self.clients[c];
                    if !client.local.contains(node) || !unchanged(client, node) {
                        return Skip;
                    }
                    let new_node = self.ids.fresh();
                    return self.execute(c, &Op::LocalDetach { node, new_node });
                }
                let version = VersionTag(self.server.uuid());
                let drive = self.server.live.get(&node).map(|n| n.state.tags.clone());
                let tags = self.merged_with_drive(c, node, &tags, &drive.unwrap_or_default());
                let Some(server) = self.server.live.get_mut(&node) else {
                    return Skip;
                };
                if server.remote.version != expected {
                    return Skip; // 4160
                }
                let mut was = None;
                if upload {
                    let Some(content) = local_content else {
                        return Skip;
                    };
                    was = server.state.content.map(|c| c.executable);
                    server.state.content = Some(content);
                }
                let (from, into) = (server.state.parent, coords.to_drive(parent));
                server.state.parent = into;
                server.state.name = name;
                server.state.tags = tags;
                server.remote.version = version;
                // The owner's move takes the node's shares along: what the folder it is in
                // now shares (a member's write is its update: `Remote::update_from`).
                if from != into && !self.clients[c].member {
                    self.server.moved(node, from, into);
                }
                self.x_sent(c, node, was, local_content);
                self.record_remote(c, node);
                Done
            }
            Op::RemoteTags {
                node,
                expected,
                tags,
                ..
            } => {
                let version = VersionTag(self.server.uuid());
                let drive = self.server.live.get(&node).map(|n| n.state.tags.clone());
                let tags = self.merged_with_drive(c, node, &tags, &drive.unwrap_or_default());
                let Some(server) = self.server.live.get_mut(&node) else {
                    return Skip;
                };
                if server.remote.version != expected {
                    return Skip; // 4160
                }
                server.state.tags = tags;
                server.remote.version = version;
                self.record_remote(c, node);
                Done
            }
            Op::RemoteDelete { node, expected, .. } => match self.server.live.get(&node) {
                Some(server) if server.remote.version != expected => Skip, // changed meanwhile
                // Removed to Recently deleted now, or already gone: done either way.
                _ => {
                    // (As a member reads it now, or as the whole drive has it: the place a
                    // member reads changes with its folder's share, which is no move.)
                    let now = [self.on_drive(node), self.on_whole_drive(node)];
                    // Rightly so where a user deleted it as it is now, or a folder's removal had
                    // taken it along when the plan was made: anything else the engine removes no
                    // user wanted gone.
                    let version = self.server.live.get(&node).map(|n| n.remote.version);
                    let rightly = now.iter().flatten().any(|now| {
                        self.ledger.deleted_by_user(node, now)
                            || self.ledger.removed_by_lost_commit(c, node, now)
                    }) || version
                        .is_some_and(|v| self.ledger.plan_saw_taken(c, node, v));
                    if let Some(n) = self.server.live.remove(&node) {
                        let parent = n.state.parent;
                        self.remove_on_drive(node, n, rightly);
                        let client = &mut self.clients[c];
                        self.ledger.folder_removed_after_contents(|| {
                            let r = client.removed_by_plan.get(&node)?;
                            Some(format!("{} removed {node} after {r} in it", client.name))
                        });
                        client.removed_by_plan.entry(parent).or_insert(node);
                    }
                    self.clients[c].planned_remote.remove(node);
                    // The write's answer puts it in the mirror's Recently deleted.
                    let outside = self.clients[c].scope().outside;
                    if let Some((state, version)) = self.removed_as_seen(c, node, &outside) {
                        let kind = state.kind;
                        (self.clients[c].planned_removed)
                            .insert(node, SeenRemoved { kind, version });
                    }
                    // Its tags go with it: a tag change loses to a delete (§11).
                    self.deleted_now(node);
                    Done
                }
            },
            Op::Settle { .. } => Done,
            Op::LocalDetach { node, new_node } => {
                let client = &mut self.clients[c];
                if !client.local.contains(node) {
                    return if client.local.contains(new_node) {
                        Done
                    } else {
                        Skip
                    };
                }
                // A parked item's temporary name carries its old id: it gets a real one first, as
                // in the executor.
                if let Some((parent, original)) = client.parked.remove(&node)
                    && let Some(state) = client.local.get(node).cloned()
                    && state.name == parked_name(node)
                {
                    if client.planned_local.get(node) != Some(&state) {
                        client.parked.insert(node, (parent, original));
                        return Skip;
                    }
                    let is_dir = state.kind == NodeKind::Folder;
                    let Some(name) = release_name(client, node, state.parent, &original, is_dir)
                    else {
                        client.parked.insert(node, (parent, original));
                        return Skip;
                    };
                    let state = NodeState { name, ..state };
                    client.local.insert(node, state.clone());
                    client.planned_local.insert(node, state);
                }
                rekey_client(client, node, new_node);
                // Not synced here any more; see the executor.
                client.drop_base(node);
                self.retrack(c, node, new_node);
                Done
            }
            Op::Forget { node, subtree } => {
                if !subtree.is_empty() {
                    return self.delete_here(c, node, &subtree); // the bases go with it
                }
                let client = &mut self.clients[c];
                // Still here, or its children's bases first, unless they are forgotten in this
                // run too (as in the executor).
                let forgetting = |n: NodeId| {
                    client
                        .plan
                        .iter()
                        .any(|(op, _)| matches!(op, Op::Forget { .. }) && op.node() == n)
                };
                if client.local.contains(node) || client.base.children(node).any(|n| !forgetting(n))
                {
                    return Skip;
                }
                client.drop_base(node);
                Done
            }
        }
    }

    /// Deletes `node` and everything below it, as the executor does (sync semantics §7): only
    /// if the visible part is `expected` and unchanged since planning, with the bases of all of
    /// it. In two steps: the item is moved aside ([`Outcome::Aside`]), then, at the next step,
    /// checked again there and unlinked ([`Sim::finish_delete`]); anything else found there puts
    /// it back. Junk goes along; ignored items stay, and so do the folders they sit in, released
    /// (§10): those go item by item, at once.
    fn delete_here(&mut self, c: usize, node: NodeId, expected: &[NodeId]) -> Outcome {
        use Outcome::Skip;
        if self.clients[c].aside.contains_key(&node) {
            return self.finish_delete(c, node, expected);
        }
        let unchanged = |client: &Client, node: NodeId| {
            client.local.get(node) == client.planned_local.get(node)
        };
        let client = &self.clients[c];
        let all: BTreeSet<NodeId> = client.local.subtree(node).into_iter().collect();
        let hidden = masked(&client.local, &client.run_filter);
        let mut shown: Vec<NodeId> = all
            .iter()
            .copied()
            .filter(|n| !hidden.contains(n))
            .collect();
        shown.sort();
        if all.is_empty() || shown.iter().any(|n| !unchanged(client, *n)) || shown != expected {
            return Skip;
        }
        // Junk files go along. Ignored items and junk folders stay, and so do the folders they
        // sit in, but released: the scanner finds them as new folders.
        let kept: HashSet<NodeId> = all
            .iter()
            .copied()
            .filter(|n| hidden.contains(n) && keeps_in(&client.local, &client.run_filter, *n))
            .collect();
        let mut released: BTreeSet<NodeId> = BTreeSet::new();
        for k in &kept {
            released.extend(
                client
                    .local
                    .ancestors(*k)
                    .into_iter()
                    .filter(|a| all.contains(a) && !kept.contains(a)),
            );
        }
        // Junk sitting directly in a released folder, or anywhere in a kept one, isn't touched.
        // The rest goes aside: with nothing kept, the whole item, one rename; else each item
        // that goes, the released folders staying.
        let gone: Vec<NodeId> = all
            .iter()
            .copied()
            .filter(|n| !kept.contains(n) && !released.contains(n))
            .filter(|n| {
                let parent = client.local.get(*n).map(|s| s.parent);
                !(hidden.contains(n) && parent.is_some_and(|p| released.contains(&p)))
                    && !client.local.ancestors(*n).iter().any(|a| kept.contains(a))
            })
            .collect();
        let client = &mut self.clients[c];
        let mut aside = Tree::new();
        for n in gone {
            if let Some(state) = client.local.remove(n) {
                aside.insert(n, state);
            }
        }
        client.aside.insert(node, aside);
        Outcome::Aside
    }

    /// The second step of deleting `node` (moved aside by [`Sim::delete_here`]): what is aside is
    /// checked against what the plan saw ([`Sim::aside_check`]) and unlinked, with the bases of
    /// `expected`, and the folders that stayed (holding ignored items) are released; anything
    /// else aside puts it all back, for the next plan.
    fn finish_delete(&mut self, c: usize, node: NodeId, expected: &[NodeId]) -> Outcome {
        let Some(hidden) = self.aside_check(c, node, expected) else {
            self.note(|_| format!("  c{c} {node:?} isn't as planned aside: returned"));
            self.return_from_aside(c, node);
            return Outcome::Skip;
        };
        self.unlink_aside(c, node, &hidden, usize::MAX);
        // What stayed of what the plan saw: the folders holding ignored items. Released: a
        // temporary name (it carries the old id) gives way to a real one, deepest first, and
        // each takes a new id, for the scanner to find as a new folder.
        let client = &self.clients[c];
        let mut released: Vec<NodeId> = expected
            .iter()
            .copied()
            .filter(|n| client.local.contains(*n))
            .collect();
        released.sort_by_cached_key(|r| std::cmp::Reverse(client.local.ancestors(*r).len()));
        for &r in &released {
            let client = &mut self.clients[c];
            let (Some(state), Some((_, original))) =
                (client.local.get(r).cloned(), client.parked.get(&r).cloned())
            else {
                continue;
            };
            if state.name != parked_name(r) {
                continue;
            }
            if let Some(name) = release_name(client, r, state.parent, &original, true) {
                client.local.insert(r, NodeState { name, ..state });
            }
        }
        // What went isn't synced here any more: its bases go with it, whatever the drive holds
        // by now (the executor's; one left behind would read as a local delete once the node
        // is back in view). Of what it had rows of: what isn't filtered (an ignored item kept
        // here keeps its base).
        let client = &mut self.clients[c];
        for n in expected {
            client.drop_base(*n);
        }
        for r in released {
            let new = self.ids.fresh();
            let client = &mut self.clients[c];
            client.parked.remove(&r);
            rekey_client(client, r, new);
            self.retrack(c, r, new);
        }
        Outcome::Done
    }

    /// Whether what is aside of `node` is exactly what the plan saw (`expected`, unchanged), but
    /// for junk, which goes along: nothing new, nothing changed, nothing ignored (the filter
    /// judging each item at its place). What of it the filter hides there, if so.
    pub(crate) fn aside_check(
        &self,
        c: usize,
        node: NodeId,
        expected: &[NodeId],
    ) -> Option<HashSet<NodeId>> {
        let client = &self.clients[c];
        let aside = client.aside.get(&node)?;
        let (placed, hidden) = at_place_filtered(client, aside);
        let mut shown = Vec::new();
        for n in aside.ids() {
            if !hidden.contains(&n) {
                shown.push(n);
            } else if keeps_in(&placed, &client.run_filter, n) {
                return None;
            }
        }
        shown.sort();
        // What the plan saw, but for the folders that stayed (holding ignored items).
        let went: Vec<NodeId> = expected
            .iter()
            .copied()
            .filter(|n| !client.local.contains(*n))
            .collect();
        let unchanged = shown
            .iter()
            .all(|n| aside.get(*n) == client.planned_local.get(*n));
        (shown == went && unchanged).then_some(hidden)
    }

    /// Unlinks up to `count` items of what is aside of `node`, deepest first, and returns those
    /// the client syncs: junk (of `hidden`, [`Sim::aside_check`]'s) is disposed of; anything else
    /// must be the version its base records ([`Ledger::deleted_unverified`]). The entry goes once
    /// nothing is left of it.
    ///
    /// [`Ledger::deleted_unverified`]: crate::oracle::Ledger::deleted_unverified
    pub(crate) fn unlink_aside(
        &mut self,
        c: usize,
        node: NodeId,
        hidden: &HashSet<NodeId>,
        count: usize,
    ) -> Vec<NodeId> {
        let Some(mut aside) = self.clients[c].aside.remove(&node) else {
            return Vec::new();
        };
        let mut order: Vec<NodeId> = aside.ids().collect();
        order.sort_by_cached_key(|n| (std::cmp::Reverse(aside.ancestors(*n).len()), *n));
        let mut synced = Vec::new();
        for n in order.into_iter().take(count) {
            let Some(state) = aside.remove(n) else {
                continue;
            };
            if hidden.contains(&n) {
                self.ledger.blob_superseded(state.content); // junk, disposed of by design
            } else {
                let base = self.clients[c].base.get(n);
                let verified = base.is_some_and(|b| {
                    b.kind == state.kind
                        && (state.kind == NodeKind::Folder || same_bytes(b.content, state.content))
                });
                let name = &self.clients[c].name;
                self.ledger.deleted_unverified(|| {
                    (!verified).then(|| format!("{name} unlinked {n:?} {state:?}, base {base:?}"))
                });
                synced.push(n);
            }
            self.clients[c].parked.remove(&n);
            // Tag changes made here went with the item, but for an add sent up.
            self.tag_changes_left(c, n);
        }
        if !aside.is_empty() {
            self.clients[c].aside.insert(node, aside);
        }
        synced
    }

    /// What a run left aside of `node` (a crash, or a plan that replaced its own), decided at the
    /// next plan by what it is, as the executor's recovery does: each synced item the version
    /// its base records (the drive's delete stands), nothing new, nothing ignored: unlinked, its
    /// bases with it, whatever became of its folder meanwhile; anything else goes back
    /// ([`Sim::return_from_aside`]).
    pub(crate) fn recover_aside(&mut self, c: usize, node: NodeId) {
        if let Some(name) = self.clients[c].replaced.remove(&node) {
            return self.recover_replaced(c, node, name);
        }
        let client = &self.clients[c];
        let Some(aside) = client.aside.get(&node) else {
            return;
        };
        let (placed, hidden) = at_place_filtered(client, aside);
        let unchanged = aside.iter().all(|(n, state)| {
            if hidden.contains(&n) {
                return !keeps_in(&placed, &client.run_filter, n);
            }
            client.base.get(n).is_some_and(|b| {
                b.kind == state.kind
                    && (state.kind == NodeKind::Folder || same_bytes(b.content, state.content))
            })
        });
        if !unchanged {
            self.note(|_| format!("  c{c} {node:?} aside isn't as synced: returned"));
            return self.return_from_aside(c, node);
        }
        self.note(|_| format!("  c{c} {node:?} aside as synced: unlinked"));
        for n in self.unlink_aside(c, node, &hidden, usize::MAX) {
            self.clients[c].drop_base(n);
        }
    }

    /// Moves the old version of `node` aside where a download puts the new one at another place
    /// (`parent`, `name`), with the bytes it held (the executor's `place_download`).
    pub(crate) fn replace_aside(&mut self, c: usize, node: NodeId, parent: NodeId, name: &str) {
        let client = &mut self.clients[c];
        let Some(old) = client
            .local
            .get(node)
            .filter(|l| (l.parent, l.name.as_str()) != (parent, name))
            .cloned()
        else {
            return;
        };
        client.local.remove(node);
        client.replaced.insert(node, old.content);
        // Parked, it is known by the name it had (the executor's `parked_place`; with its row
        // gone, recovery places it by its base): what comes back of it never takes the
        // temporary one.
        let mut aside = Tree::new();
        aside.insert(node, at_place(client, node, &old));
        client.aside.insert(node, aside);
    }

    /// A download is about to replace client `c`'s file of `node` with the drive's `content`:
    /// what is there must be the version its base records (the local hash it synced with,
    /// else its base's bytes: the oracle's `changed_here`, the executor's `not_as_synced`) or
    /// hold the drive's bytes already ([`Ledger::replaced_unverified`]). The executor leaves
    /// such a download (`prepare_download`, filesync #541), and no plan is to ask for one.
    pub(crate) fn replaced_checked(
        &mut self,
        c: usize,
        node: NodeId,
        content: Option<FileContent>,
    ) {
        let client = &self.clients[c];
        let Some(here) = client.local.get(node).map(|l| l.content) else {
            return;
        };
        let base = client.base.get(node).map(|b| b.content);
        let synced_as =
            (client.extra.get(&node).and_then(|e| e.local_hash)).or(base.flatten().map(|b| b.hash));
        let synced = base.is_some() && synced_as == here.map(|l| l.hash);
        if !synced && !same_bytes(here, content) {
            let name = &client.name;
            self.ledger.replaced_unverified(|| {
                Some(format!(
                    "{name} over {node:?}: here {here:?}, base {base:?} (synced as \
                     {synced_as:?}), the drive's {content:?}"
                ))
            });
        }
    }

    /// The download of `node` committed: its old version aside goes, if it still holds the
    /// bytes it went aside with; else it waits for the next sync's recovery.
    fn unlink_replaced(&mut self, c: usize, node: NodeId) {
        let client = &mut self.clients[c];
        let Some(name) = client.replaced.get(&node).copied() else {
            return;
        };
        let held = client.aside.get(&node).and_then(|t| t.get(node));
        if held.is_some_and(|s| same_bytes(s.content, name)) {
            client.aside.remove(&node);
            client.replaced.remove(&node);
        }
    }

    /// The old version of `node` a download replaced, left aside (a crash, or written to),
    /// decided at the next plan as the executor's recovery does. The download committed (the
    /// base holds the new bytes): the old version goes if it still holds the bytes it went
    /// aside with, else it comes back as a new item, never onto the new one. Not committed: it
    /// goes only as the synced version (those bytes, its base's too), its base with it; else
    /// it comes back, as its node where nothing of the new one is in place, else as a new item.
    fn recover_replaced(
        &mut self,
        c: usize,
        node: NodeId,
        name: Option<hbsync_types::FileContent>,
    ) {
        let client = &mut self.clients[c];
        let Some(old) = client.aside.get(&node).and_then(|t| t.get(node)).cloned() else {
            client.aside.remove(&node);
            return;
        };
        let base = client.base.get(node).map(|b| b.content);
        let committed = base.is_some_and(|b| !same_bytes(b, name));
        let unchanged = same_bytes(old.content, name);
        let synced = base.is_some_and(|b| same_bytes(b, name));
        self.note(|_| {
            format!("  c{c} recovers {node:?}'s old version: committed {committed}, unchanged {unchanged}, synced {synced}")
        });
        let client = &mut self.clients[c];
        if unchanged && (committed || synced) {
            client.aside.remove(&node);
            if !committed {
                client.drop_base(node);
            }
            return;
        }
        if !committed && !client.local.contains(node) {
            return self.return_from_aside(c, node);
        }
        client.aside.remove(&node);
        let new = self.ids.fresh();
        let client = &mut self.clients[c];
        // Beside its node, where that is now (the executor's row), numbered: the node holds
        // the name, its own when parked too (`parked_place`): never the temporary one.
        let (parent, wanted, parked) = match client.local.get(node) {
            Some(now) => {
                let at = at_place(client, node, now);
                (now.parent, at.name.clone(), at.name != now.name)
            }
            None => (old.parent, old.name.clone(), false),
        };
        let parent = match client.local.get(parent) {
            Some(p) if p.kind == NodeKind::Folder => parent,
            _ => NodeId::ROOT,
        };
        let name = if parked {
            numbered_name(client, Some(new), parent, &wanted, false)
        } else {
            release_name(client, new, parent, &wanted, false)
        }
        .unwrap_or(wanted);
        client.local.insert(
            new,
            NodeState {
                parent,
                name,
                ..old
            },
        );
    }

    /// Puts what is aside of `node` back into the folder, each item at the top of what is aside
    /// (the item, or what went of it) at its place, else under the first free numbered name
    /// there, else at the folder's top (its folder gone), as the executor does. Never a delete:
    /// what went back is planned again.
    pub(crate) fn return_from_aside(&mut self, c: usize, node: NodeId) {
        let client = &mut self.clients[c];
        let Some(aside) = client.aside.remove(&node) else {
            return;
        };
        let mut tops: Vec<NodeId> = aside
            .iter()
            .filter(|(_, s)| !aside.contains(s.parent))
            .map(|(n, _)| n)
            .collect();
        tops.sort();
        for (n, state) in aside.iter() {
            if !tops.contains(&n) {
                client.local.insert(n, state.clone());
            }
        }
        for top in tops {
            let Some(state) = aside.get(top).cloned() else {
                continue;
            };
            let is_dir = state.kind == NodeKind::Folder;
            // A parked item goes back under its own name, never the temporary one (it carries
            // the old id), and its record goes.
            let wanted = match client.parked.remove(&top) {
                Some((_, original)) if state.name == parked_name(top) => original,
                _ => state.name.clone(),
            };
            let parent = match client.local.get(state.parent) {
                Some(p) if p.kind == NodeKind::Folder => state.parent,
                _ => NodeId::ROOT,
            };
            // Of the names, a hundred numbered ones are tried: one is free.
            let name = release_name(client, top, parent, &wanted, is_dir).unwrap_or(wanted);
            client.local.insert(
                top,
                NodeState {
                    parent,
                    name,
                    ..state
                },
            );
        }
    }

    /// Client `c` sent file `node`'s `content` over a version with bit `was`: the ledger counts a
    /// bit it changed though no user there asked for it.
    fn x_sent(&mut self, c: usize, node: NodeId, was: Option<bool>, content: Option<FileContent>) {
        let client = &self.clients[c];
        let asked = client.user_x.contains(&node);
        self.ledger.x_sent(|| {
            let sent = content?.executable;
            (was.is_some_and(|x| x != sent) && !asked)
                .then(|| format!("{} sent {node:?} executable {sent}", client.name))
        });
    }

    /// The tags client `c`'s write of `node` sends over the drive's version with `drive`'s, as
    /// the executor's `merged_with_drive`: its own merged with that version's.
    fn merged_with_drive(&self, c: usize, node: NodeId, ours: &Tags, drive: &Tags) -> Tags {
        let client = &self.clients[c];
        let base = client.base.get(node).map(|b| b.tags.clone());
        Tags::merge_onto(&base.unwrap_or_default(), ours, drive, client.os)
    }

    /// Client `c` reads the drive's file of `node`, live or in Recently deleted, for the first
    /// time: where that is another file than its base was agreed with (the node deleted for
    /// good and made again), the tags the new file lacks are agreed no more, nor its executable
    /// bit (§1), as the engine's picture takes a file new to it (`AccountTx::made_again`, sync
    /// semantics §11). Once a file, base or none: a tag removed from it later is the drive's
    /// removal.
    fn made_again(&mut self, c: usize, node: NodeId) {
        let server = &self.server;
        let Some(drive) = server.live.get(&node).or(server.removed.get(&node)) else {
            return;
        };
        let (file, client) = (drive.remote.file_id, &mut self.clients[c]);
        if !client.gone.contains(&file) && client.read_files.insert(file) {
            self.agreed_with_drive(c, node);
        }
    }

    /// Client `c`'s base of `node` holds only the tags the drive's file of it has, live or in
    /// Recently deleted, and the executable bit only if that file has it, where it was agreed
    /// with another: as [`Sim::made_again`] leaves it,
    /// and as the engine writes a base while its picture holds another file (`put_base`: a
    /// write that settled against the version it acted on). Every id is the server's clock
    /// ([`time`]): a base agreed before the drive's file was made was agreed with another.
    fn agreed_with_drive(&mut self, c: usize, node: NodeId) {
        let server = &self.server;
        let Some(drive) = server.live.get(&node).or(server.removed.get(&node)) else {
            return;
        };
        let client = &mut self.clients[c];
        let agreed = client.extra.get(&node).and_then(|e| e.version);
        let made = drive.remote.file_id.0.as_u128() as i64;
        if agreed.is_none_or(|version| time(version) >= made) {
            return;
        }
        if let Some(b) = client.base.get(node).cloned() {
            let tags = b.tags.held_in(&drive.state.tags);
            // And its executable bit, where the drive's file has none (#450): one its item
            // holds of the old file is its own to send now (§1), as one its user set.
            let lost = b.content.is_some_and(|c| c.executable)
                && !drive.state.content.is_some_and(|c| c.executable);
            let content = b.content.map(|c| FileContent {
                executable: c.executable && !lost,
                ..c
            });
            let holds =
                (client.local.get(node)).is_some_and(|l| l.content.is_some_and(|c| c.executable));
            if lost && holds {
                client.user_x.insert(node);
            }
            client.base.insert(node, NodeState { tags, content, ..b });
        }
    }

    /// Moves parked nodes back where they came from, when that name is free again.
    fn unpark(&mut self, c: usize) {
        let client = &mut self.clients[c];
        let mut parked: Vec<(NodeId, (NodeId, String))> = client.parked.drain().collect();
        parked.sort();
        for (node, (parent, name)) in parked {
            let Some(state) = client.local.get(node).cloned() else {
                continue;
            };
            if state.name != parked_name(node) {
                continue; // the user moved it: the record is void
            }
            let is_dir = state.kind == NodeKind::Folder;
            let free = |client: &Client, name: &str| {
                client.local.child_named(parent, name, Some(node)).is_none()
            };
            // A filtered original name may be held by an item the scanner never tracks: the
            // first free numbered name instead (as the executor does).
            let original = name.clone();
            let mut name = name;
            if !syncs_at(client, parent, &name, is_dir)
                && let Some(n) = release_name(client, node, parent, &name, is_dir)
            {
                name = n;
            }
            // Its folder gone (it went elsewhere since): never reported at a place that is no
            // more, it takes a real name where it is, and the record goes.
            if !client.local.exists(parent) {
                let at = match client.local.exists(state.parent) {
                    true => state.parent,
                    false => NodeId::ROOT,
                };
                let name = release_name(client, node, at, &original, is_dir).unwrap_or(original);
                client.local.insert(
                    node,
                    NodeState {
                        parent: at,
                        name,
                        ..state
                    },
                );
                continue;
            }
            if free(client, &name) && !client.local.would_cycle(node, parent) {
                client.local.insert(
                    node,
                    NodeState {
                        parent,
                        name,
                        ..state
                    },
                );
            } else {
                // Still parked: the record keeps the name it came from (the executor's
                // `restore_parked` keeps the record as it was), not the numbered one.
                client.parked.insert(node, (parent, original));
            }
        }
    }

    /// The executor's settle rule ([`Agreement`]) on the simulated sides.
    fn settle(&mut self, c: usize, node: NodeId) -> Option<VersionTag> {
        self.settle_against(c, node, Against::Mirror, false, TagWrite::Agreed, None)
    }

    /// [`Sim::settle`] as the executor's `settle`: against the drive's version a local write
    /// acted on, whatever the server holds by then, or against the server; `same_bytes`: a
    /// transfer just made the bytes equal (the executor doesn't compare them again);
    /// `tags`: what the operation did to the item's tags, which the base records
    /// ([`TagWrite::settle`], as the executor's). A
    /// local write's tags settle one by one against the version it acted on, always; the rest
    /// (content, place, version) as the executor's compare and set has it: where the base is no
    /// longer at the version its plan saw, nor at `ours` (where the plan's own operations
    /// settled it: none for a placement, which settles as its recovery would), the rest is left
    /// alone (the next plan decides); where the plan's own remote write moved the node past the
    /// version it acted on, the rest settles against that write's version while the server
    /// holds it. Returns the version it put the base at, if it did.
    ///
    /// Which version it settles against and how the written tags read come from the engine
    /// ([`DriveVersion::settles_against`], [`tags_written`]); the rest stays a copy of the
    /// executor's `settle`: there it is woven through its store's reads (the local row and its
    /// spelling, an online-only base), which the sim's trees stand for.
    pub(crate) fn settle_against(
        &mut self,
        c: usize,
        node: NodeId,
        against: Against<'_>,
        same_bytes: bool,
        tags: TagWrite<'_>,
        ours: Option<VersionTag>,
    ) -> Option<VersionTag> {
        // It reads the drive as it is now: as a pull brought it.
        self.made_again(c, node);
        let mut wrote = false;
        let at = self.settle_as_read(c, node, against, same_bytes, tags, ours, &mut wrote);
        // A base it wrote, the same or not, agreed with another file than the drive's (§11).
        if wrote {
            self.agreed_with_drive(c, node);
        }
        at
    }

    /// [`Sim::settle_against`], on the drive as the client has read it; `wrote`: it wrote the
    /// client's base of `node`.
    #[allow(clippy::too_many_arguments)]
    fn settle_as_read(
        &mut self,
        c: usize,
        node: NodeId,
        against: Against<'_>,
        same_bytes: bool,
        tags: TagWrite<'_>,
        ours: Option<VersionTag>,
        wrote: &mut bool,
    ) -> Option<VersionTag> {
        let server = self.server_state(c, node);
        let remote_ref = self.server.live.get(&node).map(|n| n.remote);
        let live = remote_ref.map(|r| r.version);
        let client = &self.clients[c];
        let base_at = client
            .extra
            .get(&node)
            .and_then(|e| e.version)
            .filter(|_| client.base.contains(node));
        let ours = ours.filter(|o| base_at == Some(*o));
        let drive = against.drive();
        let state = client
            .extra
            .get(&node)
            .map(|e| e.content_state)
            .filter(|_| client.base.contains(node));
        // The executor's compare and set. The mirror it reads here is the drive as it is now
        // (another folder's engine may have pulled it), where the run's downloads and order
        // guards read the plan's snapshot with its own writes (no pull mid-run): both happen in
        // the engine, though not mixed in one run as here.
        let acted = drive.map(|d| {
            // The node's file id is the version's: ours is at another version of it.
            let ours = ours.map(|version| RemoteRef { version, ..d.at });
            let mirror = |o| server.clone().zip(remote_ref).filter(|(_, at)| *at == o);
            d.settles_against(d.base_now(base_at, state), ours, mirror)
                .map(|(r, at)| (r, at.version))
        });
        let base_moved = matches!(acted, Some(None));
        // What the local tags are read against: the drive's version a local write acted on.
        let reference = match drive {
            Some(d) => Some(d.state.clone()),
            None => server.clone(),
        };
        let remote = match acted {
            Some(acted) => acted,
            None => server.clone().zip(live),
        };
        let client = &mut self.clients[c];
        let keeps_absence = state.is_some_and(ContentState::keeps_absence);
        // A parked node is at its original place, as the executor's `local_node` reads it.
        let local = client
            .local
            .get(node)
            .filter(|_| verdict(client, node).is_sync())
            .map(|l| {
                let here = at_place(client, node, l);
                NodeState {
                    tags: held_tags(client, reference.as_ref(), node, &l.tags),
                    content: seen_content(client, reference.as_ref(), node, &here),
                    ..here
                }
            });
        // What the write left, as the item reads, and what was there, read alike but for a tag
        // the OS can't hold at all (the item never held that: the write leaves the drive's), as
        // the executor's.
        let filled = match tags {
            TagWrite::Wrote { before, written } => {
                let reference = reference.as_ref().map(|s| s.tags.clone());
                let reference = reference.unwrap_or_default();
                Some(tags_written(before, written, &reference, client.os))
            }
            _ => None,
        };
        let tags = match &filled {
            Some((before, written)) => TagWrite::Wrote { before, written },
            None => tags,
        };
        match (local, remote) {
            (None, _) if server.is_none() => {
                client.drop_base(node);
                None
            }
            // None here yet (wanted, §5): the base follows the drive, as the executor's.
            (None, _) if keeps_absence => {
                let (r, version) = server.zip(live)?;
                *wrote = true;
                client.base.insert(node, r);
                if let Some(e) = client.extra.get_mut(&node) {
                    e.version = Some(version);
                }
                Some(version)
            }
            // The base moved otherwise: only the tags settle.
            (Some(l), None) if base_moved => {
                if let (Some(b), Some(d)) = (client.base.get(node).cloned(), drive) {
                    let prior = prior_tags(state.unwrap_or_default(), &b.tags, &d.state.tags);
                    let tags = tags.settle(prior, &l.tags, &d.state.tags);
                    *wrote = true;
                    client.base.insert(node, NodeState { tags, ..b });
                }
                None
            }
            (Some(l), Some((r, version))) => {
                let agreed = Agreement::of(&l, &r, same_bytes);
                let base = client.base.get(node).cloned();
                let prior = base
                    .as_ref()
                    .map(|b| prior_tags(state.unwrap_or_default(), &b.tags, &r.tags).clone())
                    .unwrap_or_default();
                let settled = agreed.settle(base, &l, &r, against.placed_from());
                if let Some(mut b) = settled {
                    b.tags = tags.settle(&prior, &l.tags, &r.tags);
                    // The base is at this version now, whatever was agreed, with an item here.
                    let placed = state.unwrap_or_default().placed();
                    if agreed.content {
                        let e = extra(&l, Some(version));
                        client.extra.insert(
                            node,
                            BaseExtra {
                                content_state: placed,
                                ..e
                            },
                        );
                    } else if let Some(e) = client.extra.get_mut(&node) {
                        e.version = Some(version);
                        e.content_state = placed;
                    }
                    *wrote = true;
                    client.base.insert(node, b);
                    return Some(version);
                }
                None
            }
            _ => None,
        }
    }
}

/// Whether folder `folder` of `client`, and every folder above it, is on the disk where the
/// client's rows have it (its plan's, with what its run did since): the path the executor
/// places an item by leads to it. One without a row yet, or not on the disk, is left to the
/// operation's own look (it waits for its folder, as the executor's: a retry).
fn where_its_rows_have_it(client: &Client, folder: NodeId) -> bool {
    let place = |tree: &Tree, n: NodeId| tree.get(n).map(|s| (s.parent, s.name.clone()));
    let mut at = folder;
    // (A cycle among the items can't be: bounded all the same.)
    for _ in 0..=client.local.len() {
        match (place(&client.local, at), place(&client.planned_local, at)) {
            (Some(here), Some(row)) if here == row => at = here.0,
            (Some(_), Some(_)) => return false,
            _ => return true,
        }
    }
    true
}

/// Item `node` of `client` (`state`) at its place: a parked one under its original name, in the
/// folder it is in (parking never leaves it), while it still sits at its parked name (the
/// temporary name is the executor's business; a user's move since is the user's), as the
/// executor's `parked_place` reads it.
fn at_place(client: &Client, node: NodeId, state: &NodeState) -> NodeState {
    match client.parked.get(&node) {
        Some((_, name)) if state.name == parked_name(node) => NodeState {
            name: name.clone(),
            ..state.clone()
        },
        _ => state.clone(),
    }
}

/// What `client` has aside of an item (`aside`) back at its place in the tree its plan saw,
/// and which of it the filter of its run hides there (junk, ignored): ignore rules go by path.
fn at_place_filtered(client: &Client, aside: &Tree) -> (Tree, HashSet<NodeId>) {
    let mut placed = client.planned_local.clone();
    for (n, state) in aside.iter() {
        placed.insert(n, state.clone());
    }
    let hidden = masked(&placed, &client.run_filter);
    (placed, hidden)
}

/// Frees `name` in `parent` if a node that is about to move away or be deleted holds it, by
/// parking that node under a temporary name (what the executor does for swaps and for a
/// folder that must appear where a file is leaving). Returns `false` if the name stays taken.
fn park_occupant(client: &mut Client, parent: NodeId, name: &str, except: Option<NodeId>) -> bool {
    let Some(occupant) = client.local.child_named(parent, name, except) else {
        return true;
    };
    let leaving = client
        .plan
        .iter()
        .any(|(p, _)| p.vacates_local_name() == Some(occupant));
    let Some(state) = client.local.get(occupant).cloned() else {
        return false;
    };
    if !leaving || client.local.get(occupant) != client.planned_local.get(occupant) {
        return false;
    }
    // A record of an earlier parking is replaced, as the executor's (`put_parked`).
    client
        .parked
        .insert(occupant, (state.parent, state.name.clone()));
    let parked = NodeState {
        name: parked_name(occupant),
        ..state
    };
    client.local.insert(occupant, parked.clone());
    client.planned_local.insert(occupant, parked);
    true
}

/// A real name in `parent` for `node`, leaving its temporary one, as the executor picks it:
/// `name` if free, else the first free numbered one, one the client syncs if any is.
fn release_name(
    client: &Client,
    node: NodeId,
    parent: NodeId,
    name: &str,
    is_dir: bool,
) -> Option<String> {
    if client.local.child_named(parent, name, Some(node)).is_none() {
        return Some(name.to_owned());
    }
    numbered_name(client, Some(node), parent, name, is_dir)
}

/// The first numbered variant of `name` in `parent` that nothing but `except` holds, one the
/// client syncs if any is, as the executor picks it.
fn numbered_name(
    client: &Client,
    except: Option<NodeId>,
    parent: NodeId,
    name: &str,
    is_dir: bool,
) -> Option<String> {
    let free = |c: &String| client.local.child_named(parent, c, except).is_none();
    first_free_by(numbered_names(name), free, |c| {
        syncs_at(client, parent, c, is_dir)
    })
}

/// Whether the client syncs an item `name` in its folder `parent`.
fn syncs_at(client: &Client, parent: NodeId, name: &str, is_dir: bool) -> bool {
    client.local.path(parent).is_some_and(|mut path| {
        path.push(name);
        client.filter.names(path, is_dir).is_sync()
    })
}

/// The tags a client sees on its item `node` that holds `read` on disk: what its OS can't hold
/// comes from the drive (`remote`), else the base (the engine's view does the same).
fn held_tags(client: &Client, remote: Option<&NodeState>, node: NodeId, read: &Tags) -> Tags {
    let read = (client.os != Os::Windows).then_some(read);
    filled_tags(client, remote, node, read)
}

/// The tags of the client's item `node` from what was `read` of them (`None`: not known), the
/// drive's (else the agreed) standing for what it can't hold.
fn filled_tags(
    client: &Client,
    remote: Option<&NodeState>,
    node: NodeId,
    read: Option<&Tags>,
) -> Tags {
    let reference = remote
        .or(client.base.get(node))
        .map(|s| s.tags.clone())
        .unwrap_or_default();
    Tags::fill(read, &reference, client.os)
}

/// Whether two contents are the same bytes, as the executor compares an item with a version
/// (by hash: the bit isn't the bytes).
pub(crate) fn same_bytes(a: Option<FileContent>, b: Option<FileContent>) -> bool {
    a.map(|c| c.hash) == b.map(|c| c.hash)
}

/// The content the client sees of its file `node` (`state`, at its place): the executable bit
/// on disk where the client holds it by its name, else the drive's (`remote`), else the
/// base's (the engine's `view::executable`, §1).
fn seen_content(
    client: &Client,
    remote: Option<&NodeState>,
    node: NodeId,
    state: &NodeState,
) -> Option<FileContent> {
    let mut content = state.content?;
    let x = |s: Option<&NodeState>| s.and_then(|s| s.content).map(|c| c.executable);
    content.executable = synced_executable(
        client.os,
        &state.name,
        Some(content.executable),
        x(remote),
        x(client.base.get(node)),
    );
    Some(content)
}

/// Whether an upload of the client's file `node` (`sent`) over a version with `over` would lose
/// what the client never had (the executor's [`hbsync_engine::exec::never_had`]); nothing to
/// send is no upload (the executor's stale "not hashed yet").
fn never_had_over(
    client: &Client,
    node: NodeId,
    over: Option<FileContent>,
    sent: Option<FileContent>,
) -> bool {
    let pair = |c: FileContent| (c.hash, c.executable);
    let base = client.base.get(node).and_then(|b| b.content).map(pair);
    sent.is_some_and(|s| hbsync_engine::exec::never_had(over.map(pair), base, s.executable))
}

/// The content an upload of the client's file `node` sends: as the client sees it, at its
/// place, against the executor's mirror (the executor's `prepare_upload`).
fn sent_content(client: &Client, node: NodeId) -> Option<FileContent> {
    sent_content_over(client, node, None)
}

/// [`sent_content`], a restore against the version in Recently deleted (`over`) where the
/// mirror has none: the drive's, for a bit the client doesn't hold.
fn sent_content_over(
    client: &Client,
    node: NodeId,
    over: Option<&NodeState>,
) -> Option<FileContent> {
    let state = at_place(client, node, client.local.get(node)?);
    seen_content(
        client,
        client.planned_remote.get(node).or(over),
        node,
        &state,
    )
}

/// Gives each item of `view` (a client's local tree, at its places) the tags and a file's
/// executable bit the client sees on it.
fn see_held(client: &Client, view: &mut Tree, remote: &Tree) {
    let changed: Vec<(NodeId, NodeState)> = view
        .iter()
        .filter_map(|(n, state)| {
            let tags = held_tags(client, remote.get(n), n, &state.tags);
            let content = seen_content(client, remote.get(n), n, state);
            (tags != state.tags || content != state.content).then(|| {
                (
                    n,
                    NodeState {
                        tags,
                        content,
                        ..state.clone()
                    },
                )
            })
        })
        .collect();
    for (n, state) in changed {
        view.insert(n, state);
    }
}

/// Whether `op`'s order guards hold in the client's mirror (the snapshot it planned from, plus
/// its own writes since) and its run, by the executor's rule ([`Op::met`]).
fn ready(client: &Client, op: &Op) -> Met {
    let removing_one = |at| {
        client
            .plan
            .iter()
            .any(|(o, _)| matches!(o, Op::RemoteDelete { node, .. } if *node == at))
    };
    // Looked up once for a folder's delete here, which asks for each node of its subtree.
    let removing: Option<HashSet<NodeId>> = match op {
        Op::LocalDelete { subtree, .. } if subtree.len() > 1 => Some(
            client
                .plan
                .iter()
                .filter(|(o, _)| matches!(o, Op::RemoteDelete { .. }))
                .map(|(o, _)| o.node())
                .collect(),
        ),
        _ => None,
    };
    let Ok(met) = op.met::<Infallible>(
        |folder| Ok(client.planned_remote.contains(folder)),
        |at| {
            removing
                .as_ref()
                .map_or_else(|| removing_one(at), |r| r.contains(&at))
        },
        |at| client.unremoved.contains(&at),
    );
    met
}

/// What happened to one operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Outcome {
    Done,
    /// Blocked by the order of operations (target taken by a leaving node, parent not there
    /// yet, a move that would nest a folder in itself for now): try again later in the plan.
    Retry,
    /// The world changed since planning: drop it, the next plan decides again.
    Skip,
    /// A download fetched its bytes: the next step puts them in place.
    Fetched,
    /// An item being deleted was moved aside: the next step checks and unlinks it.
    Aside,
    /// A create found its node on the drive (another device brought it back): it wrote
    /// nothing, and settles against what is there.
    Landed,
}

/// The key of a refusal of `op` on `client` (`hbsync_engine::refused::key`): with the local
/// file it sends if it uploads.
pub(crate) fn refusal_key(client: &Client, op: &Op) -> String {
    hbsync_engine::refused::key(op, uploaded(client, op).as_ref())
}

/// The local file `op` sends from `client`'s item, if it uploads.
fn uploaded(client: &Client, op: &Op) -> Option<hbsync_types::FileContent> {
    op.uploads()
        .then(|| sent_content(client, op.node()))
        .flatten()
}

impl Sim {
    /// Whether the drive refuses `op` of client `c` as it is ([`Sim::with_refusals`]): a write
    /// or a download, by everything it sends or fetches (the operation as planned, the bytes it
    /// uploads). The simulator's own judgement: the client's record must follow it, not the
    /// other way round.
    pub(crate) fn drive_refuses(&mut self, c: usize, op: &Op) -> bool {
        let Some(what) = self.request(c, op) else {
            return false;
        };
        let seen = self.faults.judged.len();
        *self.faults.judged.entry(what).or_insert(seen % 4 == 3)
    }

    /// Whether the drive refused `op` of client `c` as it is now, when it was sent.
    pub(crate) fn drive_refused(&self, c: usize, op: &Op) -> bool {
        self.request(c, op)
            .is_some_and(|what| self.faults.judged.get(&what) == Some(&true))
    }

    /// What `op` of client `c` sends the drive or fetches from it, if it does
    /// ([`Sim::with_refusals`]): written out by the simulator itself, not with the client's key
    /// (`hbsync_engine::refused::key`), so a key that leaves out an input is caught.
    fn request(&self, c: usize, op: &Op) -> Option<String> {
        let sends = op.writes_remote() || matches!(op, Op::LocalDownload { .. });
        (self.faults.refusing && sends)
            .then(|| format!("{op:?} {:?}", uploaded(&self.clients[c], op)))
    }
}

/// The base's extra the executor records for `local` at `version`.
pub(crate) fn extra(local: &NodeState, version: Option<VersionTag>) -> BaseExtra {
    BaseExtra {
        local_hash: local.content.map(|c| c.hash),
        content_state: ContentState::Local,
        version,
    }
}

/// The next page of `client`'s sweep over `all` (its nodes) in pages of `size`, as the engine
/// pages its dirty set: what a page waits for first ([`hbsync_engine::pages::OwnPages`]), else
/// the next `size` nodes in id order. And whether it is a piece of a folder too big for a page
/// (`Options::piece`).
fn next_page(
    client: &Client,
    input: &Input,
    all: &BTreeSet<NodeId>,
    size: usize,
) -> (Vec<NodeId>, bool) {
    let mut pages = client.pages.borrow_mut();
    let mut store = SimPages { client, input, all };
    // What the sweep's pages wait for, each a page of its own, first; a new sweep once the
    // last one's last page was planned and they are too, as the engine's.
    for _ in 0..2 {
        if let Ok(Some((page, piece))) = pages.own.next(size, &mut store) {
            pages.planned_own.extend(page.iter().copied());
            return (page, piece);
        }
        if !std::mem::take(&mut pages.ended) {
            break;
        }
        pages.own.new_sweep();
        pages.planned_own.clear();
        pages.sweep_ended();
    }
    loop {
        let read: Vec<NodeId> = match pages.after {
            Some(after) => all
                .range((std::ops::Bound::Excluded(after), std::ops::Bound::Unbounded))
                .take(size)
                .copied()
                .collect(),
            None => all.iter().take(size).copied().collect(),
        };
        if read.len() < size {
            pages.after = None;
            pages.ended = true;
        } else {
            pages.after = read.last().copied();
        }
        // What a page of its own planned this sweep isn't planned again in it.
        let page: Vec<NodeId> = read
            .into_iter()
            .filter(|n| !pages.planned_own.contains(n))
            .collect();
        if !page.is_empty() || pages.ended {
            return (page, false);
        }
    }
}

/// A client's model as [`hbsync_engine::pages::dirty_elsewhere`] asks it: `all` its dirty
/// nodes, `trees` its whole view's sides.
struct SimPending<'a> {
    trees: [hbsync_engine::tree::Tree; 3],
    all: &'a BTreeSet<NodeId>,
}

impl hbsync_engine::pages::Pending for SimPending<'_> {
    type Error = Infallible;
    fn among(&mut self, nodes: &[NodeId]) -> Result<HashSet<NodeId>, Infallible> {
        Ok(nodes
            .iter()
            .copied()
            .filter(|n| self.all.contains(n))
            .collect())
    }
    fn below(&mut self, folder: NodeId, page: &BTreeSet<NodeId>) -> Result<bool, Infallible> {
        let [base, local, remote] = &self.trees;
        Ok(subtree_any_side([base, local, remote], folder)
            .into_iter()
            .any(|n| self.all.contains(&n) && !page.contains(&n)))
    }
}

/// A client's model as [`hbsync_engine::pages::OwnPages`] reads it: `all` its dirty nodes.
struct SimPages<'a> {
    client: &'a Client,
    input: &'a Input,
    all: &'a BTreeSet<NodeId>,
}

impl hbsync_engine::pages::PageStore for SimPages<'_> {
    type Mark = NodeId;
    type Error = Infallible;
    fn marks_of(&mut self, nodes: &[NodeId]) -> Result<Vec<NodeId>, Infallible> {
        Ok(nodes
            .iter()
            .copied()
            .filter(|n| self.all.contains(n))
            .collect())
    }
    fn marks_under(&mut self, folder: NodeId, limit: usize) -> Result<Vec<NodeId>, Infallible> {
        let i = self.input;
        let under = subtree_any_side([&i.base, &i.local, &i.remote], folder);
        Ok(under
            .into_iter()
            .filter(|n| self.all.contains(n))
            .take(limit)
            .collect())
    }
    fn folders_in(&mut self, folder: NodeId) -> Result<Vec<NodeId>, Infallible> {
        let base = &self.client.base;
        Ok(base
            .children(folder)
            .filter(|n| base.get(*n).is_some_and(|s| s.kind == NodeKind::Folder))
            .collect())
    }
}

/// `ops` as the oracle reads them ([`Planned`]): it may not import the engine's `Op`.
fn planned(ops: &[Op]) -> Vec<Planned<'_>> {
    ops.iter()
        .map(|op| {
            let what = match op {
                Op::RemoteDelete { .. } => What::RemoteDelete,
                Op::LocalDelete { subtree, .. } => What::LocalDelete {
                    subtree: subtree.clone(),
                },
                Op::Forget { subtree, .. } if !subtree.is_empty() => What::Forget {
                    subtree: subtree.clone(),
                },
                Op::LocalEvict { subtree, .. } => What::Evict {
                    subtree: subtree.clone(),
                },
                Op::LocalMove { parent, name, .. } => What::LocalMove {
                    parent: *parent,
                    name: name.clone(),
                },
                Op::RemoteUpdate { parent, name, .. } => What::RemoteUpdate {
                    parent: *parent,
                    name: name.clone(),
                },
                Op::LocalDetach { new_node, .. } => What::Detach {
                    new_node: *new_node,
                },
                Op::LocalDownload {
                    parent,
                    replace: true,
                    ..
                } => What::LocalReplace { parent: *parent },
                _ => What::Other,
            };
            Planned {
                node: op.node(),
                what,
                op,
            }
        })
        .collect()
}

/// Whether a pull between a local operation's check and its commit ([`Action::PullMidLocal`],
/// `on`) lands on `op`: any local operation the executor checks, does, then commits; or a tag
/// write, a download, a move, a delete.
///
/// [`Action::PullMidLocal`]: crate::Action::PullMidLocal
fn pulled_on(op: &Op, on: usize) -> bool {
    match on % 5 {
        1 => matches!(op, Op::LocalTags { .. }),
        2 => matches!(op, Op::LocalDownload { .. }),
        3 => matches!(op, Op::LocalMove { .. }),
        4 => matches!(op, Op::LocalDelete { .. }),
        _ => matches!(
            op,
            Op::LocalMkdir { .. }
                | Op::LocalMove { .. }
                | Op::LocalDownload { .. }
                | Op::LocalTags { .. }
                | Op::LocalDelete { .. }
                | Op::LocalFork { .. }
                | Op::LocalDetach { .. }
                | Op::LocalEvict { .. }
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{Action, Event, act};

    /// Desktops and a folder `q` in Recently deleted, each in the other, and another computer's
    /// Desktop (with its file) deleted with Desktops: Desktops comes back at the top, then what
    /// was deleted with it, as the engine's `Drive::ensure_folder` does; `q`, deleted before
    /// it, stays.
    #[test]
    fn a_fixed_folder_out_of_a_cycle_comes_back_with_what_was_deleted_with_it() {
        let mut sim = Sim::new(1);
        let (q, pc, file) = (sim.ids.fresh(), sim.ids.fresh(), sim.ids.fresh());
        sim.server
            .put(NodeId::DESKTOPS, NodeState::folder(q, DESKTOPS_NAME));
        sim.server.put(q, NodeState::folder(NodeId::DESKTOPS, "q"));
        sim.server
            .put(pc, NodeState::folder(NodeId::DESKTOPS, "Old PC"));
        let blob = sim.new_blob();
        sim.server.put(file, NodeState::file(pc, "f", blob));
        for node in [q, NodeId::DESKTOPS, pc, file] {
            let n = sim.server.live.remove(&node).expect("live");
            sim.remove_on_drive(node, n, true);
        }
        assert!(sim.ensure_folder(NodeId::DESKTOPS, NodeId::ROOT, |_| DESKTOPS_NAME.into()));
        let live = &sim.server.live;
        assert_eq!(live[&NodeId::DESKTOPS].state.parent, NodeId::ROOT);
        assert!(
            live.contains_key(&pc) && live.contains_key(&file),
            "deleted with it"
        );
        assert!(!live.contains_key(&q));
    }

    /// The scope check catches a write to a node the plan saw outside its folder's part, judged
    /// on where the plan saw it before what the plan's own writes recorded since: Documents'
    /// plan saw the file at the top of the drive.
    #[test]
    fn a_write_to_what_the_plan_saw_outside_is_a_breach() {
        let mut sim = Sim::new(3).with_new_role_devices();
        sim.run(&[
            act(0, Action::CreateFile { parent: 0, name: 0 }),
            Event::Plan { client: 0 },
            Event::Step { client: 0 },
            Event::Plan { client: 3 },
        ]);
        let file = sim.item(0, "a").expect("the file");
        // What a write of the plan's own would have recorded: inside Documents.
        let state = sim.clients[3].plan_saw.get(file).expect("seen").clone();
        sim.clients[3].planned_remote.insert(
            file,
            NodeState {
                parent: NodeId::ROOT,
                ..state
            },
        );
        let remote = sim.server.live[&file].remote;
        let op = Op::RemoteDelete {
            node: file,
            parent: NodeId::ROOT,
            file_id: remote.file_id,
            expected: remote.version,
        };
        assert!(sim.breaches(3, &op));
    }

    /// A file edited elsewhere and tagged here: the plan writes the tag to the drive, then
    /// downloads the edit, which acts on the version the tag write left. The run leaves nothing
    /// for the next plan (behind the run's own write, the download used to leave the base
    /// behind, and a later edit elsewhere made a conflict copy of the file).
    #[test]
    fn a_download_after_the_runs_own_tag_write_settles_in_the_run() {
        let mut sim = Sim::new(2);
        sim.run(&[act(0, Action::CreateFile { parent: 0, name: 0 })]);
        assert!(sim.quiesce(10));
        sim.run(&[
            act(1, Action::Edit { file: 0 }),
            Event::Plan { client: 1 },
            Event::Step { client: 1 },
            act(0, Action::Tag { node: 0, tag: 0 }),
        ]);
        sim.plan(0);
        let ops: Vec<&'static str> = sim.clients[0]
            .plan
            .iter()
            .map(|(op, _)| op.kind())
            .collect();
        assert_eq!(ops, ["RemoteTags", "LocalDownload"]);
        while sim.step(0) {}
        sim.plan(0);
        assert!(sim.clients[0].plan.is_empty(), "{:?}", sim.clients[0].plan);
        assert!(sim.quiesce(10));
        sim.check().unwrap_or_else(|e| panic!("{e}"));
    }

    /// A file tagged red here, edited elsewhere: the plan here sends red up and downloads the
    /// edit. Another device tags the file work first, so sending red up goes stale, and the
    /// download's tag write fails. The download isn't put in place (it would leave red
    /// nowhere): the file keeps red, and the next plan sends it up.
    #[test]
    fn a_tag_not_sent_up_outlives_a_failed_download_tag_write() {
        let mut sim = Sim::new(2);
        sim.run(&[act(0, Action::CreateFile { parent: 0, name: 0 })]);
        assert!(sim.quiesce(10));
        sim.run(&[
            act(1, Action::Edit { file: 0 }),
            Event::Plan { client: 1 },
            Event::Step { client: 1 },
            act(0, Action::Tag { node: 0, tag: 0 }),
            Event::Plan { client: 0 },
            act(1, Action::Tag { node: 0, tag: 1 }),
            Event::Plan { client: 1 },
            Event::Step { client: 1 },
        ]);
        let ops: Vec<&'static str> = sim.clients[0]
            .plan
            .iter()
            .map(|(op, _)| op.kind())
            .collect();
        assert_eq!(ops, ["RemoteTags", "LocalDownload"]);
        sim.fail_next_tag_write();
        while sim.step(0) {}
        assert!(sim.quiesce(10));
        sim.check().unwrap_or_else(|e| panic!("{e}"));
    }

    /// Folder a, tagged Red, synced on client 0 (macOS), 1 (Linux) and 2 (Windows). Client 0's
    /// user gives Red another colour, which goes up; client 2's user deletes the folder, which
    /// goes to Recently deleted in that colour. Client 1 then restores it with a write planned
    /// before the recolour, Red as its plan saw it, over that version, its base settled against
    /// it since (the case `Tags::merge_onto` names; the stale plan and base are set up here: no
    /// event sequence was found that reaches them). Linux holds Red without its colour, so the
    /// restore keeps the drive's colour, and the oracle owes client 0's recolour after it. (The
    /// plan's colour went up: the recolour was lost.)
    #[test]
    fn a_linux_restore_keeps_a_colour_given_on_a_mac() {
        let mut sim = Sim::new(3);
        sim.run(&[
            act(0, Action::CreateFolder { parent: 0, name: 0 }),
            act(0, Action::Tag { node: 0, tag: 0 }), // Red, 6
        ]);
        assert!(sim.quiesce(10));
        let folder = sim.item(0, "a").expect("the folder");
        let red = |colour| Tags::new([hbsync_types::Tag::new("Red", colour)]);
        sim.run(&[
            act(0, Action::Colour { node: 0, tag: 0 }), // Red, 7
            Event::Plan { client: 0 },
            Event::Step { client: 0 },
        ]);
        assert_eq!(sim.server.live[&folder].state.tags, red(7));
        sim.run(&[
            act(2, Action::Delete { node: 0 }),
            Event::Plan { client: 2 },
            Event::Step { client: 2 },
        ]);
        assert_eq!(sim.server.removed[&folder].state.tags, red(7));
        // Client 1's base settled against the version in Recently deleted; its plan's restore
        // carries Red as before.
        sim.plan(1);
        let client = &mut sim.clients[1];
        let mut base = client.base.get(folder).expect("synced").clone();
        base.tags = red(7);
        client.base.insert(folder, base);
        let op = Op::RemoteCreate {
            node: folder,
            parent: NodeId::ROOT,
            name: "a".into(),
            kind: NodeKind::Folder,
            tags: red(6),
        };
        assert_eq!(sim.execute(1, &op), Outcome::Done);
        assert_eq!(sim.server.live[&folder].state.tags, red(7));
        sim.clients[1].plan.clear();
        assert!(sim.quiesce(10));
        sim.check().unwrap_or_else(|e| panic!("{e}"));
    }
}

/// What the member's own server answers a write of the member's ([`Sim::member_sends`]).
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum MemberAnswer {
    /// On its way: held there, or waiting behind another write of the node held there.
    OnItsWay,
    /// This very write, sent before, landed since: answered as it was written.
    Landed,
}

impl Sim {
    /// Turns holding a writing member's writes on their way on or off. Held, each stays on
    /// the member's own server (the adapter's answer is that it is on its way,
    /// `RemoteError::OnItsWay`) till the sharer's server takes it ([`crate::Event::Deliver`],
    /// and every one before the clients settle: [`Sim::quiesce`]), as `hbsync_remote`'s fake
    /// holds them (`Faults::on_their_way`); what is held stays held when it is turned off.
    pub fn hold_member_writes(&mut self, on: bool) {
        self.faults.on_their_way = on;
    }

    /// For scripted tests: how many of the member's writes are held on their way.
    pub fn writes_on_their_way(&self) -> usize {
        self.outbox.held.len()
    }

    /// Why the engine's executor leaves member `c`'s write `op` unsent, for a later plan,
    /// before it is asked of the drive (its `run_ops`): its node's write was on its way, or
    /// held, in this sync; it is made in, or moved into, a folder whose own write was
    /// (`goes_into_one_on_its_way`); or three in a row were on their way in this sync
    /// (`OnTheirWay::holds_writes`).
    pub(crate) fn held_back(&self, c: usize, op: &Op) -> Option<&'static str> {
        let client = &self.clients[c];
        let waits = |folder: &NodeId| client.on_its_way.contains(folder);
        let goes_into = match op {
            Op::RemoteCreate { parent, .. } => waits(parent),
            Op::RemoteUpdate { node, parent, .. } => {
                let there = client.planned_remote.get(*node);
                waits(parent) && there.is_none_or(|row| row.parent != *parent)
            }
            _ => false,
        };
        if client.on_its_way.contains(&op.node()) {
            Some("on its way to the drive: asked again later")
        } else if goes_into {
            Some("its folder is on its way to the drive")
        } else if client.waits >= WAIT_HOLD {
            Some("held: the drive's server isn't taking changes for now")
        } else {
            None
        }
    }

    /// The write member `c`'s `op` sends, as the drive is now (as the member reads it): a new
    /// node as it is to be, or a change or removal of the node at the version the op acts on.
    /// `None` where the executor doesn't send one as such (another version taken along: a
    /// new item; nothing to send; the item changed since the plan; a node not on the drive):
    /// the op runs as ever ([`Sim::execute`]).
    fn would_write(&self, c: usize, op: &Op) -> Option<Write> {
        let client = &self.clients[c];
        let coords = client.coords;
        let node = op.node();
        let unchanged = client.local.get(node) == client.planned_local.get(node);
        let on_drive = self.server.live.get(&node);
        let at = |expected: VersionTag| {
            let on = on_drive?;
            Some(RemoteRef {
                file_id: on.remote.file_id,
                version: expected,
            })
        };
        match op {
            Op::RemoteCreate {
                parent,
                name,
                kind,
                tags,
                ..
            } => {
                // (One the drive has by now, live or in Recently deleted, is asked of the
                // member's server all the same: its send landed, or it is given up there.)
                if !client.local.contains(node) || !unchanged {
                    return None;
                }
                let content = match kind {
                    NodeKind::Folder => None,
                    NodeKind::File => Some(sent_content_over(client, node, None)?),
                };
                let state = NodeState {
                    parent: coords.to_drive(*parent),
                    name: name.clone(),
                    kind: *kind,
                    content,
                    tags: tags.clone(),
                };
                Some(Write::Create { state })
            }
            Op::RemoteUpdate {
                expected,
                parent,
                name,
                upload,
                tags,
                ..
            } => {
                let on = on_drive?;
                let local = sent_content(client, node);
                if *upload && never_had_over(client, node, on.state.content, local) {
                    return None;
                }
                let content = match upload {
                    true => Some(local?),
                    false => on.state.content,
                };
                let tags = self.merged_with_drive(c, node, tags, &on.state.tags);
                let state = NodeState {
                    parent: coords.to_drive(*parent),
                    name: name.clone(),
                    content,
                    tags,
                    ..on.state.clone()
                };
                Some(Write::Update {
                    at: at(*expected)?,
                    state,
                })
            }
            Op::RemoteTags { expected, tags, .. } => {
                let on = on_drive?;
                let tags = self.merged_with_drive(c, node, tags, &on.state.tags);
                let state = NodeState {
                    tags,
                    ..on.state.clone()
                };
                Some(Write::Update {
                    at: at(*expected)?,
                    state,
                })
            }
            Op::RemoteDelete { expected, .. } => {
                let now = self.on_drive(node)?;
                let version = on_drive?.remote.version;
                // Rightly so as `execute` judges a removal: the user's delete of it as it is
                // now, a lost commit's, or what a folder's removal had taken along.
                let rightly = self.ledger.deleted_by_user(node, &now)
                    || self.ledger.lost_commit_removes(c, node, &now)
                    || self.ledger.plan_saw_taken(c, node, version);
                Some(Write::Remove {
                    at: at(*expected)?,
                    rightly,
                })
            }
            _ => None,
        }
    }

    /// What member `c`'s own server answers its write `op`, where the fake's `before`/`add`
    /// and `send` would not just pass it on to the drive (`None`: it runs as ever, now):
    /// 1. this very write, sent before and remembered (`Client::sent`): landed since, it is
    ///    answered as written; still held, the drive's node unchanged, it is on its way; else
    ///    it is forgotten;
    /// 2. their node at another version by now: the op runs as ever (and is refused on its
    ///    version);
    /// 3. another write of the node held: on its way, unsent;
    /// 4. writes held on their way ([`Sim::hold_member_writes`]): sent and held, judged
    ///    as sent (a breach then is the member's), remembered.
    pub(crate) fn member_sends(&mut self, c: usize, op: &Op) -> Option<MemberAnswer> {
        if !matches!(ready(&self.clients[c], op), Met::Yes) {
            return None;
        }
        let write = self.would_write(c, op)?;
        let node = op.node();
        let drive = self.whole.as_ref().unwrap_or(&self.server);
        let version = drive.live.get(&node).map(|n| n.remote.version);
        // A new node that landed and is gone since: none of theirs, sent again.
        if matches!(write, Write::Create { .. }) && drive.node(node).is_none() {
            self.outbox.landed.remove(&node);
        }
        if let Some((sent, send)) = self.clients[c].sent.get(&node).cloned()
            && sent == write
        {
            if self
                .outbox
                .landed
                .get(&node)
                .is_some_and(|(l, _)| *l == send)
            {
                self.clients[c].sent.remove(&node);
                self.outbox.landed.remove(&node);
                return Some(MemberAnswer::Landed);
            }
            let unchanged = write.over().is_none_or(|at| version == Some(at.version));
            if unchanged && self.outbox.holds(node) {
                return Some(MemberAnswer::OnItsWay);
            }
            self.clients[c].sent.remove(&node);
        }
        if let Some(at) = write.over()
            && version != Some(at.version)
        {
            return None;
        }
        if self.outbox.holds(node) {
            return Some(MemberAnswer::OnItsWay);
        }
        if !self.faults.on_their_way {
            self.clients[c].sent.remove(&node);
            return None;
        }
        // Judged as sent, against the drive as the member reads it now (`Sim::as_member`'s
        // judgement of what it wrote): what it may not write is a breach whether or not it
        // lands. (A new node the drive has by now, its plan made before it landed, is given
        // up there: no write.)
        let exists = matches!(write, Write::Create { .. }) && self.server.node(node).is_some();
        if let Some(whole) = self.whole.as_ref().filter(|_| !exists) {
            let before = self.server.snapshot();
            let mut seen =
                (self.server).holding(self.server.live.clone(), self.server.removed.clone());
            apply_write(&mut seen, node, &write);
            let (breach, _) = whole
                .holding(whole.live.clone(), whole.removed.clone())
                .take_from_member(&before, &seen);
            let name = &self.clients[c].name;
            self.ledger
                .read_only_wrote(|| breach.map(|what| format!("{name}, a member: {what}")));
        }
        if let Write::Create { state } | Write::Update { state, .. } = &write {
            let was = (self.server.live.get(&node))
                .and_then(|n| n.state.content)
                .map(|c| c.executable);
            self.x_sent(c, node, was, state.content);
        }
        let send = self.outbox.sends;
        self.outbox.sends += 1;
        let tags = match op {
            Op::RemoteCreate { tags, .. }
            | Op::RemoteUpdate { tags, .. }
            | Op::RemoteTags { tags, .. } => tags.iter().map(|t| t.name.clone()).collect(),
            _ => Vec::new(),
        };
        self.clients[c].sent.insert(node, (write.clone(), send));
        self.outbox.held.push(Held {
            send,
            client: c,
            node,
            write,
            tags,
        });
        self.note(|_| format!("  held on its way: send {send} {op:?}"));
        Some(MemberAnswer::OnItsWay)
    }

    /// The sharer's server takes the oldest `count` of the member's writes held on their way,
    /// in the order they were sent (the fake's `deliver`): each only where it still may be (a
    /// change or a removal of the node at the version it was sent over, shared for editing; a
    /// new node in a folder shared for editing, where the drive has none of it); any other is
    /// given up, as Homebase's outbox gives it up (nothing of it lands, and that is no
    /// breach).
    pub(crate) fn deliver(&mut self, count: usize) {
        let count = count.min(self.outbox.held.len());
        let held: Vec<Held> = self.outbox.held.drain(..count).collect();
        for h in held {
            let taken = self.taken(&h);
            self.note(|_| format!("deliver send {}: {:?} taken {taken}", h.send, h.node));
        }
    }

    /// The sharer's server takes the held write `h`, where it may: whether it did.
    /// (No send lands twice: each is taken out of the outbox as it is looked at.)
    fn taken(&mut self, h: &Held) -> bool {
        let node = h.node;
        let server = &self.server;
        let editable = |n: NodeId| server.editable_node(n).is_some();
        let at_sent = |at: &RemoteRef| {
            server
                .live
                .get(&node)
                .is_some_and(|n| n.remote == *at && editable(node))
        };
        // As the fake's server takes one (`FakeRemote::taken`): a new node where the drive
        // has none of it (its folder isn't asked again: what it was sent to be shared as went
        // with it); a change or removal of the node still at the version it was sent over,
        // and still the member's to change.
        let may = match &h.write {
            Write::Create { .. } => server.node(node).is_none(),
            Write::Update { at, .. } | Write::Remove { at, .. } => at_sent(at),
        };
        if !may {
            return false;
        }
        match &h.write {
            Write::Remove { rightly, .. } => {
                let n = self.server.live.remove(&node).expect("live");
                if let Some(now) = self.on_drive_state(&n) {
                    self.ledger.removed_by_lost_commit(h.client, node, &now);
                }
                self.remove_on_drive(node, n, *rightly);
                self.deleted_now(node);
            }
            write => {
                let at = apply_write(&mut self.server, node, write);
                if matches!(write, Write::Create { .. }) {
                    self.server.shared.insert(at.file_id);
                    self.server.editable.insert(at.file_id);
                }
                let now = self.server.now();
                for tag in &h.tags {
                    self.ledger.tags.sent(h.client, node, tag, now);
                }
                self.outbox.landed.insert(node, (h.send, at));
            }
        }
        if let Some(at) = self.server.node(node).map(|(n, _)| n.remote) {
            self.outbox.landed.entry(node).or_insert((h.send, at));
        }
        true
    }

    /// `n` (a live node just taken out) as a user saw it ([`crate::oracle::Seen`]).
    fn on_drive_state(&self, n: &ServerNode) -> Option<crate::oracle::Seen> {
        Some((
            n.state.parent,
            n.state.name.clone(),
            n.state.content.map(|c| c.hash),
        ))
    }
}

/// Puts `write` of `node` on `server` as a write there, at a new version: where it is the
/// write's.
fn apply_write(server: &mut Server, node: NodeId, write: &Write) -> RemoteRef {
    match write {
        Write::Create { state } => server.put(node, state.clone()),
        Write::Update { state, .. } => {
            let version = VersionTag(server.uuid());
            let n = server.live.get_mut(&node).expect("live");
            n.state = state.clone();
            n.remote.version = version;
            n.remote
        }
        Write::Remove { at, .. } => {
            if let Some(n) = server.live.remove(&node) {
                server.remove(node, n);
            }
            *at
        }
    }
}

/// So many of a member's writes on their way in a row hold the sync's others: the engine's
/// `WAIT_HOLD` (`hbsync_engine`'s executor, not exported).
const WAIT_HOLD: u32 = 3;
