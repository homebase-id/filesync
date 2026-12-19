//! A client dying between putting an item in place and its commit, and the recovery at the
//! start of its next sync.

use std::collections::HashSet;

use hbsync_engine::Against;
use hbsync_engine::plan::TagWrite;
use hbsync_engine::reconcile::{DriveVersion, Op};
use hbsync_engine::tree::Tree;
use hbsync_platform::Os;
use hbsync_platform::name::name_key;
use hbsync_types::{NodeId, NodeState, Tags};

use crate::Sim;
use crate::exec::Outcome;
use crate::model::client::verdict;
use crate::model::server::time;

impl Sim {
    /// Client `c` dies during its next step ([`Event::Crash`]): a download it fetched, or a
    /// folder synced before (the engine's write-ahead record), is put in place and its commit
    /// lost; a folder with no record is made too, for the next plan to say whose it is
    /// ([`Sim::recover_unrecorded`]); a delete is moved aside, or, aside already, unlinked
    /// part way and its commit lost; anything else isn't started.
    ///
    /// [`Event::Crash`]: crate::Event::Crash
    pub(crate) fn crash(&mut self, c: usize) {
        if self.as_member(c, |sim| sim.crash(c)).is_some() {
            return;
        }
        self.faults.crashes += 1;
        // A member's memory of its sends on their way is the process's: a new one asks again
        // without it (the memoryless crash).
        self.clients[c].sent.clear();
        // The user's Delete answers, and what they were shown, are kept in memory only: a new
        // process shows its holds again and asks again (§7).
        self.clients[c].confirmed.clear();
        self.clients[c].held.clear();
        let front = self.clients[c].plan.front().map(|(op, _)| op.clone());
        // A download into another folder moves the old version aside first: a crash comes
        // before the new one is in place, or (as below) with its commit lost, or once committed,
        // before the old one is unlinked (the executor's `place_download`).
        // (Unchanged since the plan: the executor checks that before it moves anything.)
        let moving = |sim: &Sim, node: NodeId, parent: NodeId, name: &str| {
            let client = &sim.clients[c];
            client.fetched.contains_key(&node)
                && !client.aside.contains_key(&node)
                && client.local.get(node).is_some_and(|l| {
                    (l.parent, l.name.as_str()) != (parent, name)
                        && client.planned_local.get(node) == Some(l)
                })
        };
        match front {
            Some(Op::LocalDownload {
                node,
                parent,
                ref name,
                ..
            }) if moving(self, node, parent, name) && self.faults.crashes.is_multiple_of(3) => {
                self.note(|_| {
                    format!("crash c{c}: {node:?}'s old version aside, the new one not in place")
                });
                // (As far as the executor got: past its check of what it replaces.)
                let drives = self.server.live.get(&node).and_then(|n| n.state.content);
                self.replaced_checked(c, node, drives);
                self.replace_aside(c, node, parent, name);
            }
            Some(Op::LocalDownload {
                node,
                parent,
                ref name,
                ..
            }) if moving(self, node, parent, name) && self.faults.crashes % 3 == 1 => {
                self.note(|_| {
                    format!("crash c{c}: {node:?} committed, its old version still aside")
                });
                self.faults.keep_replaced = true;
                self.step(c);
                self.faults.keep_replaced = false;
            }
            Some(op @ Op::LocalDownload { node, .. })
                if self.clients[c].fetched.contains_key(&node) =>
            {
                // What the file it replaces held (nothing where there is none).
                let client = &self.clients[c];
                let prior = (client.os != Os::Windows)
                    .then(|| client.local.get(node).map(|l| l.tags.clone()))
                    .map(Option::unwrap_or_default);
                let fresh = !client.local.contains(node);
                if self.execute(c, &op) == Outcome::Done
                    && let (Some(record), _) = self.take_read()
                {
                    self.lose_commit(c, &op, record, prior, fresh);
                }
            }
            // A folder is made in place, then the crash, before its tags are written. Only one
            // synced before has the engine's write-ahead record, on the version its read before
            // the write gives (`MkdirRead::record`). One without a record waits for the next
            // plan ([`Sim::recover_unrecorded`]).
            Some(op @ Op::LocalMkdir { node, .. }) => {
                let client = &self.clients[c];
                let synced_before = client.base.contains(node);
                let fresh = !client.local.contains(node);
                let outcome = self.execute(c, &op);
                let record = self.take_read().1.record().cloned();
                if outcome == Outcome::Done {
                    let client = &mut self.clients[c];
                    if let Some(mut state) = client.local.get(node).cloned() {
                        state.tags = Tags::default();
                        client.local.insert(node, state);
                    }
                    if synced_before && let Some(record) = record {
                        // Nothing was there.
                        self.lose_commit(c, &op, record, Some(Tags::default()), fresh);
                    } else {
                        self.placed_back(c, node);
                        self.clients[c].unrecorded.insert(node);
                    }
                }
            }
            // A delete: moved aside, then the crash; or, aside already, checked and unlinked
            // part way (deepest first, as many as the crashes counted say), the crash before its
            // commit. What is left aside goes back at the next plan. What went keeps its bases
            // (the commit lost): the next plan reads it as deleted here, which the drive's
            // removal settles, or, restored meanwhile, takes back to Recently deleted: the known
            // limit of a delete without a write-ahead record (sync semantics §8a).
            Some(
                ref op @ (Op::LocalDelete {
                    node, ref subtree, ..
                }
                | Op::Forget {
                    node, ref subtree, ..
                }),
            ) if op.deletes_here().is_some() => {
                match self.clients[c].aside.get(&node).map(Tree::len) {
                    None => drop(self.execute(c, op)),
                    Some(count) => {
                        if let Some(hidden) = self.aside_check(c, node, subtree) {
                            let k = self
                                .faults
                                .unlinks_before_crash
                                .take()
                                .unwrap_or((self.faults.crashes % (count as u64 + 1)) as usize);
                            for n in self.unlink_aside(c, node, &hidden, k) {
                                if let Some(seen) = self.seen_by_user(c, n) {
                                    self.ledger.delete_commit_lost(c, n, seen);
                                }
                            }
                        }
                    }
                }
            }
            // A new file hashed on send: the drive wrote it, and the crash lost the answer (every
            // other such crash: before the write). The next plan finds its node on the drive:
            // read first, it settles as equal, sent once.
            // (Not a write the executor's guard refuses, a member's where it may not add by
            // what the drive says now: that one is never sent.)
            Some(ref op @ Op::RemoteCreate { node, .. })
                if self.clients[c].send_hash.contains(&node)
                    && self.faults.crashes.is_multiple_of(2)
                    && (!self.clients[c].writes || self.may_change(op)) =>
            {
                let sent = self.execute(c, op) == Outcome::Done;
                self.note(|_| match sent {
                    true => format!("crash c{c}: {node:?} sent, the answer lost"),
                    false => format!("crash c{c}: {node:?} not sent"),
                });
            }
            _ => {}
        }
        let client = &mut self.clients[c];
        client.plan.clear();
        client.fetched.clear();
        client.run_settled.clear();
    }

    /// `op` of client `c` put its item in place from `record`, and its commit is lost: the
    /// write-ahead record stays, claiming tags as the engine's does: a download those it wrote
    /// as the OS holds them, the empty set too (not known where the OS keeps none); a folder,
    /// made without tags and lost before they are written, holds none only if it is to hold
    /// none (not known otherwise, nor where the OS keeps none). `prior`: what the item there held
    /// before; `fresh`: the node had no item here before (the scan finds the one put in place
    /// as new).
    fn lose_commit(
        &mut self,
        c: usize,
        op: &Op,
        record: DriveVersion,
        prior: Option<Tags>,
        fresh: bool,
    ) {
        let (Op::LocalDownload {
            node,
            parent,
            name,
            tags,
            ..
        }
        | Op::LocalMkdir {
            node,
            parent,
            name,
            tags,
            ..
        }) = op
        else {
            return;
        };
        self.placed_back(c, *node);
        let client = &mut self.clients[c];
        // The parking record goes with the commit, void now anyway.
        client.parked.remove(node);
        let held = tags.held_by(client.os);
        let kept = client.os != Os::Windows;
        let tags = match op {
            Op::LocalDownload { .. } => kept.then_some(held),
            _ => (kept && held.is_empty()).then_some(held),
        };
        // Every other crash (the first too) leaves its file unhashed for a sync.
        let unhashed = matches!(op, Op::LocalDownload { .. }) && self.faults.crashes % 2 == 1;
        let placement = Placement {
            record,
            parent: *parent,
            name: name.clone(),
            tags,
            prior,
            fresh,
            unhashed,
            waited: false,
        };
        client.placing.insert(*node, placement);
        self.note(|_| format!("crash c{c}: {node:?} put in place, commit lost"));
    }

    /// `op` of client `c` put its item in place from `record`, and its commit failed (the run
    /// goes on, the operation ends): the write-ahead record stays, for the next plan's recovery,
    /// with the tags its write left (`None`: not known) and what was there before.
    pub(crate) fn keep_record(
        &mut self,
        c: usize,
        op: &Op,
        record: DriveVersion,
        tags: Option<Tags>,
        prior: Option<Tags>,
        fresh: bool,
    ) {
        let (Op::LocalDownload {
            node, parent, name, ..
        }
        | Op::LocalMkdir {
            node, parent, name, ..
        }) = op
        else {
            return;
        };
        self.placed_back(c, *node);
        let client = &mut self.clients[c];
        client.parked.remove(node);
        let placement = Placement {
            record,
            parent: *parent,
            name: name.clone(),
            tags,
            prior,
            fresh,
            unhashed: false,
            waited: false,
        };
        client.placing.insert(*node, placement);
        self.note(|_| format!("  commit failed c{c}: {node:?} put in place, record kept"));
    }

    /// What the engine's recovery does at the start of a sync for the downloads and folders put
    /// in place whose commit was lost: the item still at its place with the fetched bytes is the
    /// node,
    /// settled as the commit would have (the same rule, against the same version, the item
    /// read with the tags it was put in place with).
    pub(crate) fn recover(&mut self, c: usize) {
        // What a crash left aside is decided by what it is (the executor's recovery); a file of
        // a node with a placement record where that record settles, as the commit would have
        // (the engine's `recover_placements`): its record dropped or kept, at the next sync.
        let client = &self.clients[c];
        let (waiting, aside): (Vec<NodeId>, Vec<NodeId>) =
            client.aside.keys().copied().partition(|node| {
                let file = client.aside[node]
                    .get(*node)
                    .is_some_and(|i| i.content.is_some());
                file && client.placing.contains_key(node)
            });
        for node in aside {
            self.recover_aside(c, node);
        }
        let settled = self.recover_placings(c);
        for node in waiting {
            if settled.contains(&node) {
                self.recover_aside(c, node);
            }
        }
    }

    /// [`Sim::recover`]'s placement records, each judged by what is at its target. The nodes
    /// whose record settled.
    fn recover_placings(&mut self, c: usize) -> HashSet<NodeId> {
        let mut settled = HashSet::new();
        self.clients[c].unhashed.clear();
        for (node, p) in std::mem::take(&mut self.clients[c].placing) {
            let there = self.record_there(c, node, &p);
            if there && p.unhashed {
                // The item can't be read as the node yet: the record stays, for the next sync.
                let client = &mut self.clients[c];
                client.unhashed.insert(node);
                let p = Placement {
                    unhashed: false,
                    ..p
                };
                client.placing.insert(node, p);
                continue;
            }
            self.note(|sim| {
                let local = sim.clients[c].local.get(node);
                format!("recover c{c} {node:?} there={there} {local:?}")
            });
            if there {
                if self.settle_record(c, node, &p, self.gone_for(c, node)) {
                    settled.insert(node);
                } else {
                    // Its node gone, its item not one the drive takes: it waits once (as a file
                    // not hashed yet), then is dropped.
                    if !p.waited {
                        let p = Placement { waited: true, ..p };
                        self.clients[c].placing.insert(node, p);
                    }
                }
            } else if !p.fresh {
                self.unproven_tags(c, node, &p);
            } else if self.clients[c].local.contains(node) {
                // An item new to this client (a first download, a folder made again after a
                // local delete) moved or changed since it was put in place: the scan found it
                // as a new item, and recovery doesn't take it for the node.
                // What the user did to the item (a move, a change) made it another.
                self.make_new(c, node);
            }
        }
        settled
    }

    /// What client `c`'s next sync does with the folders it made whose commit a crash lost
    /// with no record ([`Sim::crash`]: never synced here, or with no version to record on):
    /// its scan finds each as a folder it doesn't know, and only adoption makes that the
    /// drive's node again (the engine's `adopt`): where the drive as the client reads it now
    /// (`remote`) has the node at the folder's place, and the client no base of it. Anywhere
    /// else (the node renamed, moved, removed or no longer shared with it meanwhile, or the
    /// folder moved here) the folder is a new item.
    ///
    /// Not modelled: the engine's adoption pairs the folder with any folder of that name the
    /// drive has at its place, not only the node it was made for (the node renamed, say, and
    /// another folder made under its old name): the simulator keeps both there, the new item
    /// under a conflict name, as it does a user's own new folder beside the drive's.
    pub(crate) fn recover_unrecorded(&mut self, c: usize, remote: &Tree) {
        let place = |s: &NodeState| (s.parent, name_key(&s.name));
        for node in std::mem::take(&mut self.clients[c].unrecorded) {
            let client = &self.clients[c];
            let Some(here) = client.local.get(node) else {
                continue; // deleted here since
            };
            let adopted = !client.base.contains(node)
                && (remote.get(node)).is_some_and(|there| place(there) == place(here));
            if !adopted {
                self.make_new(c, node);
            }
        }
    }

    /// The record `p` of the node's own item on client `c` dropped (the item changed since): the
    /// tags its download wrote, changing what the item held before, that the item still holds
    /// are unproven ([`TagBook::unproven`]).
    ///
    /// [`TagBook::unproven`]: crate::tagbook::TagBook::unproven
    fn unproven_tags(&mut self, c: usize, node: NodeId, p: &Placement) {
        let (Some(written), Some(before)) = (&p.tags, &p.prior) else {
            return;
        };
        let Some(item) = self.clients[c].local.get(node) else {
            return;
        };
        for tag in written.iter() {
            if before.get(&tag.name) != Some(tag) && item.tags.get(&tag.name) == Some(tag) {
                self.ledger.tags.unproven(c, node, &tag.name);
            }
        }
    }

    /// Whether the item record `p` places is at its place with the record's bytes.
    pub(crate) fn record_there(&self, c: usize, node: NodeId, p: &Placement) -> bool {
        self.clients[c].local.get(node).is_some_and(|l| {
            l.parent == p.parent
                && l.name == p.name
                && crate::exec::same_bytes(l.content, p.record.state.content)
        })
    }

    /// Settles record `p`, its item there, as the commit would (the engine's
    /// `settle_placement`, recovery's and a retry's alike): where this client's mirror no
    /// longer has its node (`gone`, as the caller read it: [`Sim::gone_for`]), at the record's
    /// version whatever the plan saw, so the removal reaches the item. Returns whether it did:
    /// not where the node is gone and the item isn't one the drive takes (the record stays).
    pub(crate) fn settle_record(
        &mut self,
        c: usize,
        node: NodeId,
        p: &Placement,
        gone: bool,
    ) -> bool {
        let mut record = p.record.clone();
        if gone {
            let client = &self.clients[c];
            if !client.local.contains(node) || !verdict(client, node).is_sync() {
                return false;
            }
            record.base_at = client
                .extra
                .get(&node)
                .and_then(|e| e.version)
                .filter(|_| client.base.contains(node));
        }
        let how = Against::Placed(&record);
        let tags = match (&p.prior, &p.tags) {
            (Some(before), Some(written)) => TagWrite::Wrote { before, written },
            _ => TagWrite::Unknown,
        };
        self.settle_against(c, node, how, true, tags, None);
        if p.fresh {
            self.new_item_settled(c, node, Some(&p.record.state));
        }
        true
    }

    /// Whether client `c`'s mirror no longer has `node` as its plan would read it (the engine's
    /// `gone_on_drive`): not there, or taken along by the folder in Recently deleted its folders
    /// reach first, by the one rule (`along::taken_along`, over the live folders between and
    /// what is in `node`; a version of its own writing has no time yet). A removed file takes
    /// nothing along.
    pub(crate) fn gone_for(&self, c: usize, node: NodeId) -> bool {
        let client = &self.clients[c];
        let Some(state) = client.planned_remote.get(node) else {
            return true;
        };
        let changed = |n: NodeId| {
            let version = client.planned_refs.get(&n).map(|r| time(r.version));
            client
                .planned_changed
                .get(&n)
                .copied()
                .filter(|t| Some(*t) == version)
        };
        // Up through the mirror to the first node it lacks, as the engine's walk.
        let mut live = vec![(node, state.parent, state.kind)];
        let mut seen = HashSet::from([node]);
        let mut at = state.parent;
        loop {
            if at.is_root() || !seen.insert(at) {
                return false;
            }
            let Some(up) = client.planned_remote.get(at) else {
                break;
            };
            live.push((at, up.parent, up.kind));
            at = up.parent;
        }
        let Some(r) = client.planned_removed.get(&at) else {
            return false;
        };
        let (kind, removal) = (r.kind, r.at());
        // And what is in `node`, through folders (a later write in it keeps it).
        let folder = |kind| kind == hbsync_types::NodeKind::Folder;
        let mut below = if folder(state.kind) {
            vec![node]
        } else {
            Vec::new()
        };
        while let Some(f) = below.pop() {
            for child in client.planned_remote.children(f) {
                let Some(s) = client.planned_remote.get(child) else {
                    continue;
                };
                if seen.insert(child) {
                    live.push((child, f, s.kind));
                    if folder(s.kind) {
                        below.push(child);
                    }
                }
            }
        }
        hbsync_engine::along::taken_along(live, |f| (f == at).then_some((kind, removal)), changed)
            .contains(&node)
    }
}

/// A download or folder put in place whose commit a crash lost: its record, where it went, and
/// the tags its write left on the item there (`None`: not known), and `prior`. `unhashed`: the next sync's
/// scan doesn't hash the file yet (the engine's scan may leave that for later): recovery keeps
/// the record for the sync after, and the plan defers the node meanwhile.
#[derive(Debug, Clone)]
pub(crate) struct Placement {
    record: DriveVersion,
    parent: NodeId,
    name: String,
    tags: Option<Tags>,
    /// What the item there held before (`None`: not known; none where there was none).
    prior: Option<Tags>,
    /// The node had no item on this client before it was put in place: with the commit lost,
    /// the scan finds the item as a new one, the node's only where recovery takes it over (at
    /// its place with the record's bytes).
    fresh: bool,
    unhashed: bool,
    /// Waited once already (its node gone, its item not the drive's to take): it goes next.
    waited: bool,
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{Action, Event, act};
    use crate::model::server::ServerNode;
    use hbsync_types::{NodeKind, NodeState, RemoteRef, VersionTag};

    /// A folder never synced, made again where a user's delete of it lost (the drive has it),
    /// and the client dies before its commit: it is back all the same (no longer deleted), as a
    /// step that commits.
    #[test]
    fn a_folder_made_back_without_a_record_is_no_longer_deleted() {
        let mut sim = Sim::new(1);
        let node = sim.ids.fresh();
        sim.server.put(node, NodeState::folder(NodeId::ROOT, "d"));
        sim.ledger.tags.deleted(node);
        sim.clients[0].plan.push_back((
            Op::LocalMkdir {
                node,
                parent: NodeId::ROOT,
                name: "d".into(),
                tags: Tags::default(),
                drive: None,
            },
            0,
        ));
        sim.crash(0);
        assert!(sim.clients[0].local.contains(node));
        assert!(!sim.ledger.tags.is_deleted(node));
    }

    /// A folder synced before, made again: the engine records it for the version it acts on,
    /// the plan's, else its mirror's, and none where it has neither. A crash then leaves no
    /// record of a version the client never saw.
    #[test]
    fn a_folder_crash_records_only_what_the_engine_would() {
        let mut sim = Sim::new(1);
        let node = sim.ids.fresh();
        let folder = NodeState::folder(NodeId::ROOT, "d");
        sim.clients[0].base.insert(node, folder.clone());
        // On the drive, but not in the client's mirror.
        sim.server.put(node, folder);
        sim.clients[0].plan.push_back((
            Op::LocalMkdir {
                node,
                parent: NodeId::ROOT,
                name: "d".into(),
                tags: Tags::default(),
                drive: None,
            },
            0,
        ));
        sim.crash(0);
        assert!(sim.clients[0].placing.is_empty());
        assert!(
            sim.clients[0].local.contains(node),
            "made in place all the same"
        );
        // The next sync's scan finds a folder it doesn't know, and adoption never pairs one
        // with a node this client has a base of: a new item, though the drive has the node
        // at its place.
        sim.plan(0);
        assert!(!sim.clients[0].local.contains(node));
        assert_eq!(sim.local_paths(0), ["d"]);
        // Never synced: made in place, without a record.
        let mut sim = Sim::new(1);
        let node = sim.ids.fresh();
        sim.clients[0].plan.push_back((
            Op::LocalMkdir {
                node,
                parent: NodeId::ROOT,
                name: "e".into(),
                tags: Tags::default(),
                drive: None,
            },
            0,
        ));
        sim.crash(0);
        assert!(sim.clients[0].local.contains(node));
        assert!(sim.clients[0].placing.is_empty());
    }

    /// A folder never synced here, made in place, and the client dies before its commit: no
    /// record says whose it is. The next sync takes it for the drive's node only where the
    /// drive, as the client reads it then, has that node at the folder's place. Renamed there
    /// meanwhile, or removed, the folder is a new item: it goes up as one, and the renamed
    /// node comes down beside it.
    #[test]
    fn a_folder_made_without_a_record_is_the_node_only_where_the_drive_has_it_there() {
        // What the drive does meanwhile, whether the folder is still the node, and the end.
        let made_then = |meanwhile: &dyn Fn(&mut Sim, NodeId), same: bool, end: &[&str]| {
            let mut sim = Sim::new(1);
            let d = sim.ids.fresh();
            sim.server.put(d, NodeState::folder(NodeId::ROOT, "d"));
            sim.plan(0);
            assert!(matches!(
                sim.clients[0].plan.front(),
                Some((Op::LocalMkdir { node, .. }, _)) if *node == d
            ));
            sim.crash(0);
            assert_eq!(sim.local_paths(0), ["d"]);
            meanwhile(&mut sim, d);
            sim.plan(0);
            assert_eq!(sim.clients[0].local.contains(d), same);
            assert!(sim.clients[0].unrecorded.is_empty(), "decided once");
            assert!(sim.quiesce(10));
            sim.check().unwrap_or_else(|e| panic!("{e}"));
            assert_eq!(sim.local_paths(0), end);
            assert_eq!(sim.server_paths(), end);
        };
        made_then(&|_, _| {}, true, &["d"]);
        let renamed = |sim: &mut Sim, d| {
            let file = sim.server.live[&d].remote.file_id;
            let folder = NodeState::folder(NodeId::ROOT, "e");
            sim.server.put_as(d, folder, Some(file));
        };
        made_then(&renamed, false, &["d", "e"]);
        made_then(&|sim, d| sim.remove_live([d], true), false, &["d"]);
    }

    /// The version client 0's base of `node` is at.
    fn base_version(sim: &Sim, node: NodeId) -> Option<VersionTag> {
        sim.clients[0].extra.get(&node).and_then(|e| e.version)
    }

    /// Folder `d` is in Recently deleted, and another device writes a file into it there:
    /// client 0's plan makes `d` first, from there, its run pulling or not; then another device
    /// restores `d`. Returns `d`'s versions in Recently deleted and restored.
    fn written_into_and_restored(
        sim: &mut Sim,
        d: NodeId,
        pulls: bool,
    ) -> (ServerNode, ServerNode) {
        let removed = sim.server.removed[&d].clone();
        assert_eq!(crate::oracle::tag_names(&removed.state.tags), ["Red:6"]);
        let blob = sim.new_blob();
        let file = sim.ids.fresh();
        sim.server.put(file, NodeState::file(d, "f", blob));
        sim.plan(0);
        sim.clients[0].pulls = pulls;
        assert!(
            matches!(
                sim.clients[0].plan.front(),
                Some((Op::LocalMkdir { node, drive: None, .. }, _)) if *node == d
            ),
            "made from Recently deleted first: {:?}",
            sim.clients[0].plan
        );
        sim.restore_with(d);
        let live = sim.server.live[&d].clone();
        assert_ne!(live.remote, removed.remote, "restored as a new version");
        (removed, live)
    }

    /// Folder `d`, synced on client 0 tagged Red, deleted there and on the drive, then
    /// [`written_into_and_restored`].
    fn made_back_and_restored(sim: &mut Sim, pulls: bool) -> (NodeId, ServerNode, ServerNode) {
        sim.run(&[act(0, Action::CreateFolder { parent: 0, name: 5 })]); // d
        let d = sim.item(0, "d").expect("made");
        let it = sim.pick(0, d, false).expect("there");
        sim.run(&[act(0, Action::Tag { node: it, tag: 0 })]); // Red
        assert!(sim.quiesce(10));
        let it = sim.pick(0, d, false).expect("there");
        sim.run(&[act(0, Action::Delete { node: it })]);
        sim.remove_live([d], true);
        let (removed, live) = written_into_and_restored(sim, d, pulls);
        (d, removed, live)
    }

    /// [`made_back_and_restored`], then a crash once the folder is made: the record is on what
    /// the mirror reads, the version in Recently deleted the plan saw, or, pulls landing, the
    /// restored one.
    #[test]
    fn a_folder_made_back_and_restored_since_its_plan_records_what_its_mirror_reads() {
        for pulls in [false, true] {
            let mut sim = Sim::new(1);
            let (d, removed, live) = made_back_and_restored(&mut sim, pulls);
            sim.crash(0);
            let record = &sim.clients[0].placing.get(&d).expect("a record").record;
            let read = if pulls { &live } else { &removed };
            assert_eq!((record.at, &record.state), (read.remote, &read.state));
            assert!(base_version(&sim, d).is_some(), "the base's version known");
            assert_eq!(record.base_at, base_version(&sim, d));
        }
    }

    /// [`made_back_and_restored`], the folder made in a step. A run that pulls finds it live, a
    /// placement with a record, and settles its base at the restored version with what it
    /// wrote, its commit failing or not. One that doesn't finds no live version to settle
    /// against, and the base stays; where its tag write fails, it keeps no tag the folder lacks
    /// and the version in Recently deleted its mirror reads holds.
    #[test]
    fn a_folder_made_back_settles_against_what_its_mirror_reads() {
        // (pulls, its commit fails, its tag write fails, the base's tags then)
        let rows: [(bool, bool, bool, &[&str]); 4] = [
            (false, false, false, &["Red:6"]),
            (false, false, true, &[]),
            (true, false, false, &["Red:6"]),
            (true, true, false, &["Red:6"]),
        ];
        for (pulls, fail_commit, fail_tags, tags) in rows {
            let mut sim = Sim::new(1);
            let (d, _, live) = made_back_and_restored(&mut sim, pulls);
            let before = base_version(&sim, d);
            sim.faults.fail_commit_next = fail_commit;
            sim.faults.fail_tags_next = fail_tags;
            assert!(sim.step(0));
            assert!(sim.clients[0].local.contains(d), "made");
            assert!(sim.clients[0].placing.is_empty(), "settled");
            assert!(!sim.faults.fail_commit_next || !pulls, "its commit failed");
            let at = if pulls {
                Some(live.remote.version)
            } else {
                before
            };
            assert_eq!(base_version(&sim, d), at);
            let base = sim.clients[0].base.get(d).expect("its base");
            assert_eq!(crate::oracle::tag_names(&base.tags), tags);
        }
    }

    /// A folder never synced here, tagged Red, then [`written_into_and_restored`]. A run that
    /// doesn't pull makes it and settles it against the version in Recently deleted its mirror
    /// still holds; one that does finds it gone from there, and it waits for the next plan.
    #[test]
    fn a_folder_made_from_recently_deleted_reads_its_mirror() {
        for pulls in [false, true] {
            let mut sim = Sim::new(1);
            let d = sim.ids.fresh();
            let red = Tags::new(vec![hbsync_types::Tag::new("Red", 6)]);
            let folder = NodeState {
                tags: red,
                ..NodeState::folder(NodeId::ROOT, "d")
            };
            sim.server.put(d, folder);
            sim.remove_live([d], true);
            let (removed, _) = written_into_and_restored(&mut sim, d, pulls);
            assert!(sim.step(0));
            match pulls {
                false => assert_eq!(base_version(&sim, d), Some(removed.remote.version)),
                true => assert!(!sim.clients[0].local.contains(d), "it waits"),
            }
        }
    }

    /// Recovery reads a node as gone from what this client's mirror holds, as the engine does:
    /// not from the server, which another device changed since; and a node in a folder in
    /// Recently deleted, written before the removal, as gone (taken along).
    #[test]
    fn recovery_reads_gone_from_the_clients_mirror() {
        // A folder with a file in it, synced on every client.
        let synced = |clients| {
            let mut sim = Sim::new(clients);
            sim.run(&[act(0, Action::CreateFolder { parent: 0, name: 0 })]);
            let folders = sim.folders_of(0);
            let parent = folders
                .iter()
                .position(|f| !f.is_root())
                .expect("the folder");
            sim.run(&[act(0, Action::CreateFile { parent, name: 1 })]);
            assert!(sim.quiesce(10));
            let of = |kind| {
                sim.clients[0]
                    .local
                    .iter()
                    .find(|(_, s)| s.kind == kind)
                    .map(|(id, _)| id)
                    .expect("synced")
            };
            let (folder, file) = (of(NodeKind::Folder), of(NodeKind::File));
            (sim, folder, file)
        };
        let (mut sim, _, file) = synced(2);
        let picked = sim.items_of(1).iter().position(|n| *n == file);
        sim.run(&[
            act(
                1,
                Action::Delete {
                    node: picked.expect("there"),
                },
            ),
            Event::Plan { client: 1 },
            Event::Step { client: 1 },
        ]);
        assert!(!sim.server.live.contains_key(&file));
        assert!(!sim.gone_for(0, file), "the server's, not the mirror's");
        sim.plan(0);
        assert!(sim.gone_for(0, file));
        // Taken along: its folder in Recently deleted after it was written (out of the
        // mirror: one the mirror has is live).
        let (mut sim, folder, file) = synced(1);
        assert!(!sim.gone_for(0, file));
        sim.clients[0].planned_remote.remove(folder);
        // Removed late: after anything was written.
        let late = VersionTag(hbsync_types::Uuid::from_u128(i64::MAX as u128));
        let version = RemoteRef {
            version: late,
            ..sim.clients[0].planned_refs[&folder]
        };
        let removed = |kind| crate::model::client::SeenRemoved { kind, version };
        let (as_folder, as_file) = (removed(NodeKind::Folder), removed(NodeKind::File));
        sim.clients[0].planned_removed.insert(folder, as_folder);
        assert!(sim.gone_for(0, file));
        // A removed file takes nothing along.
        sim.clients[0].planned_removed.insert(folder, as_file);
        assert!(!sim.gone_for(0, file));
    }
}
