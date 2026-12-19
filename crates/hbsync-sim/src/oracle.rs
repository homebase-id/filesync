//! The oracle: the [`Ledger`], its checks of each plan ([`Ledger::plan_made`]), and
//! [`Sim::check`] (convergence, invariants, no loss). It reads the engine's [`Tree`] only.

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::fmt::Debug;

use hbsync_engine::tree::{Tree, Violation};
use hbsync_local::Filter;
use hbsync_platform::name::check_remote_name;
use hbsync_platform::{Os, executable_on_disk, holds_executable};
use hbsync_types::{
    ContentHash, FileContent, NodeId, NodeKind, NodeState, RECOVERED_NAME, Role, Tags, VersionTag,
};

use crate::Sim;
use crate::model::server::Server;
use crate::tagbook::TagBook;

/// The oracle's bookkeeping: every blob written and the ones no longer owed, the last listing
/// of Recently deleted, and the first breach of each rule the model saw happen (each kept
/// once: the check behind it runs only while none is, its message built only then). The model feeds it through methods
/// named for the fact they record; [`Sim::check`] reads it.
#[derive(Debug, Default)]
pub(crate) struct Ledger {
    /// Content hash → its blob. Every edit or create writes a fresh blob.
    blobs: HashMap<ContentHash, u64>,
    /// Blobs ever written.
    written: BTreeSet<u64>,
    /// Blobs no longer owed ([`Ledger::blob_superseded`]).
    superseded: BTreeSet<u64>,
    /// The last listing of Recently deleted ([`Action::ListDeleted`]): each node at its version.
    ///
    /// [`Action::ListDeleted`]: crate::Action::ListDeleted
    listed: Option<BTreeSet<(NodeId, VersionTag)>>,
    /// The first write that pointed a node at a folder the server never had.
    dangling: Option<String>,
    /// How many times files' bytes went up hashed on send (sync semantics §3).
    pub(crate) sent_on_send: usize,
    /// The first plan that deleted more than the guard allows without a confirmation.
    unguarded: Option<String>,
    /// The first delete here a plan made that expects other than what its folder holds less
    /// what the plan moves out of it first.
    expects_differ: Option<String>,
    /// The first operation a client ran outside its folder's part of the drive.
    scope_breach: Option<String>,
    /// The first operation that moved, renamed or deleted a folder a file not hashed yet is
    /// in (sync semantics §6.3).
    moved_waiting: Option<String>,
    /// The first plan that didn't name the files here not hashed yet as they are
    /// (`Plan::unhashed`: the engine reads those, and tells the ones it can't).
    unhashed_unnamed: Option<String>,
    /// The first folder a plan removed after something in it (node schema, Recently deleted:
    /// what a folder's delete takes along is removed no earlier than the folder).
    removed_after_contents: Option<String>,
    /// The first node emptying or the purge deleted for good that wasn't a removed row chosen
    /// at that version (a live node, say), or a folder holding anything not going after it.
    emptied_unlisted: Option<String>,
    /// The first item emptied on its own that stayed though nothing kept it.
    emptied_kept: Option<String>,
    /// The first client that took a file the drive holds as gone for good (a wrong "not
    /// there" believed: [`crate::Sim::with_wrong_not_theres`]).
    gone_while_there: Option<String>,
    /// For each folder in Recently deleted, what its last rightful removal took along as it
    /// happened: the live nodes in it then, through live folders, each at its version then.
    took: BTreeMap<NodeId, BTreeMap<NodeId, VersionTag>>,
    /// The rows of Recently deleted (each node at its version there) a user's delete or a true
    /// take-along put there: only their blobs may go for good.
    removed_rightly: BTreeSet<(NodeId, VersionTag)>,
    /// The items each client's user deleted there (or moved out of its folder, or a filter
    /// rule took out of it), not back there since, as the user saw them then.
    user_deleted: BTreeMap<(usize, NodeId), Seen>,
    /// For each client, what a delete took along when it made its pending plan, each node at
    /// its version then.
    plan_taken: BTreeMap<usize, BTreeSet<(NodeId, VersionTag)>>,
    /// The first node that went to Recently deleted though no one deleted it.
    wrongly_removed: Option<String>,
    /// The first upload that changed the drive's executable bit of a file whose bit or name no
    /// user changed on that device (sync semantics §1: a bit set elsewhere was lost).
    x_unasked: Option<String>,
    /// What users did to tags, and what became of it.
    pub(crate) tags: TagBook,
    /// The first answer of a client's write the store recorded wrongly: left out alone, or
    /// over a newer state of its node a pull recorded meanwhile ([`crate::Action::Meanwhile`]).
    answer_undid: Option<String>,
    /// The first write of a client's to a node that waits for a folder no client reads on the
    /// drive ([`crate::Action::IntoNewer`]): out of every plan, nothing writes it.
    wrote_waiting: Option<String>,
    /// The first write to the drive a read-only folder planned (sync semantics §13).
    read_only_wrote: Option<String>,
    /// The first plan the engine's own planning path made otherwise ([`Sim::with_narrow_check`]).
    narrow_differs: Option<String>,
    /// The first node a put back left held again though nothing of it waits in Recently
    /// deleted any more ([`Sim::with_failing_put_backs`]).
    held_after_put_back: Option<String>,
    /// The first item a client unlinked that wasn't the version its base records (sync
    /// semantics §7: a delete is checked, then final), junk aside.
    deleted_unverified: Option<String>,
    /// The first file a client's download replaced that wasn't the version its base records
    /// nor held the drive's bytes already (sync semantics §7, the fingerprint guard): the
    /// executor leaves such a download, and no plan is to ask for one.
    replaced_unverified: Option<String>,
    /// Items a client unlinked whose delete's commit a crash lost, each as its base had it: the
    /// known limit of a delete without a write-ahead record (sync semantics §8a). Its next plan
    /// reads the item as deleted there; where the drive has it so (a restore since, a folder's
    /// removal that took it along), it removes it, as a user's delete of it would.
    commit_lost: BTreeMap<(usize, NodeId), Seen>,
}

/// An item as a user saw it on the drive, but for its tags (a tag change loses to a delete):
/// its folder there, its name, and its bytes.
pub(crate) type Seen = (NodeId, String, Option<ContentHash>);

/// Keeps the first breach of a rule: `what` is asked only while none is kept.
fn first(kept: &mut Option<String>, what: impl FnOnce() -> Option<String>) {
    if kept.is_none() {
        *kept = what();
    }
}

impl Ledger {
    /// Blob `blob`, with `hash`, was written.
    pub(crate) fn blob_written(&mut self, blob: u64, hash: ContentHash) {
        self.blobs.insert(hash, blob);
        self.written.insert(blob);
    }

    /// The blob of `content`, if it is one, is no longer owed: a user replaced or deleted it
    /// after holding it, another device wrote over it, it was junk disposed of, or it went
    /// for good.
    pub(crate) fn blob_superseded(&mut self, content: Option<FileContent>) {
        if let Some(blob) = content.and_then(|c| self.blobs.get(&c.hash)) {
            self.superseded.insert(*blob);
        }
    }

    /// The blob each content hash holds, for traces.
    pub(crate) fn blobs(&self) -> &HashMap<ContentHash, u64> {
        &self.blobs
    }

    /// A client unlinked an item that may not be the version its base records: `what`, if so.
    pub(crate) fn deleted_unverified(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.deleted_unverified, what);
    }

    /// A client's download replaced a file that may be the only copy of what it held: `what`,
    /// if so.
    pub(crate) fn replaced_unverified(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.replaced_unverified, what);
    }

    /// Client `c` unlinked `node`, as its base had it (`seen`), and a crash lost the commit:
    /// [`Ledger::commit_lost`].
    pub(crate) fn delete_commit_lost(&mut self, c: usize, node: NodeId, seen: Seen) {
        self.commit_lost.insert((c, node), seen);
    }

    /// Whether client `c`'s removal of `node`, as the drive has it now, is the one a delete's
    /// lost commit makes ([`Ledger::commit_lost`]): once, as it removes it.
    pub(crate) fn removed_by_lost_commit(&mut self, c: usize, node: NodeId, now: &Seen) -> bool {
        let lost = self.commit_lost.get(&(c, node)) == Some(now);
        if lost {
            self.commit_lost.remove(&(c, node));
        }
        lost
    }

    /// Whether client `c`'s removal of `node`, as the drive has it now, is the one a delete's
    /// lost commit makes ([`Ledger::commit_lost`]), without taking it: a removal on its way
    /// asks when it is sent, and takes it when it lands.
    pub(crate) fn lost_commit_removes(&self, c: usize, node: NodeId, now: &Seen) -> bool {
        self.commit_lost.get(&(c, node)) == Some(now)
    }

    /// A user listed Recently deleted: `rows`, each node at its version.
    pub(crate) fn deleted_listed(&mut self, rows: BTreeSet<(NodeId, VersionTag)>) {
        self.listed = Some(rows);
    }

    /// The last listing of Recently deleted, if a user made one: what emptying it as listed
    /// acts on (the model reads it here), and what the emptying is judged against.
    pub(crate) fn listing(&self) -> Option<&BTreeSet<(NodeId, VersionTag)>> {
        self.listed.as_ref()
    }

    /// A client took a file the drive holds as gone for good, if `what` says which.
    pub(crate) fn took_as_gone(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.gone_while_there, what);
    }

    /// Whether a client took a file the drive holds as gone for good.
    pub(crate) fn took_a_live_file_as_gone(&self) -> bool {
        self.gone_while_there.is_some()
    }

    /// A write pointed a node at a folder the server never had, if `what` names one.
    pub(crate) fn dangling_write(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.dangling, what);
    }

    /// A read-only folder wrote to the drive (§13), if `what` names the write.
    pub(crate) fn read_only_wrote(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.read_only_wrote, what);
    }

    /// An operation wrote outside its folder's part of the drive, if `what` names one.
    pub(crate) fn wrote_outside_scope(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.scope_breach, what);
    }

    /// A plan removed a folder after something in it, if `what` names one.
    pub(crate) fn folder_removed_after_contents(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.removed_after_contents, what);
    }

    /// Emptying or the purge deleted for good what it mustn't, if `what` names one.
    pub(crate) fn emptied_unlisted(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.emptied_unlisted, what);
    }

    /// An item emptied on its own stayed though nothing kept it, if `what` names one.
    pub(crate) fn emptied_kept(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.emptied_kept, what);
    }

    /// Folder `folder` went to Recently deleted rightly, with the live nodes in it then
    /// (through live folders) each at its version: what its removal took along, as it happened.
    pub(crate) fn folder_removed(&mut self, folder: NodeId, below: BTreeMap<NodeId, VersionTag>) {
        self.took.insert(folder, below);
    }

    /// A client wrote a node that waited for a folder no client reads, if `what` names the
    /// write.
    pub(crate) fn wrote_waiting(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.wrote_waiting, what);
    }

    /// A client's write's answer was recorded wrongly, if `what` says how
    /// ([`crate::Action::Meanwhile`]).
    pub(crate) fn answer_undid(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.answer_undid, what);
    }

    /// Whether the engine's planning path was found planning otherwise than the sim.
    pub(crate) fn found_narrow_differs(&self) -> bool {
        self.narrow_differs.is_some()
    }

    /// A plan right after a put back held a node again that nothing waits for, if `what`
    /// says which.
    pub(crate) fn held_after_put_back(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.held_after_put_back, what);
    }

    /// The engine's planning path planned otherwise than the sim, if `what` says how.
    pub(crate) fn narrow_differs(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.narrow_differs, what);
    }

    /// Client `c` made a plan while a delete had taken `taken` along (each at its version).
    pub(crate) fn planned_with(&mut self, c: usize, taken: BTreeSet<(NodeId, VersionTag)>) {
        self.plan_taken.insert(c, taken);
    }

    /// Whether client `c`'s pending plan was made while a delete had taken `node` along at
    /// `version` (the plan may bring the folder back for an edit and mark what its removal took
    /// along, in one go). The mark may also come after a user restored the folder, which no
    /// device can rule out: a removal can't be made conditional on another node's state. Such a
    /// node is in Recently deleted, as its own item, for the user to restore.
    pub(crate) fn plan_saw_taken(&self, c: usize, node: NodeId, version: VersionTag) -> bool {
        self.plan_taken
            .get(&c)
            .is_some_and(|t| t.contains(&(node, version)))
    }

    /// The live nodes a folder's removal took along, by what happened ([`Ledger::folder_removed`]),
    /// not by the engine's rule: each node below a folder in Recently deleted (`removed`; the
    /// nearest one on its way up through live folders) that was in it when it went, at the same
    /// version since, and so was every folder between them; but a node not taken keeps the
    /// folders above it, up to the removed one (node schema, Recently deleted). `live` gives
    /// each live node's folder and version, `folder` whether a node is a folder: a file, live
    /// or removed, takes nothing along (what is in it is an orphan for Recovered files).
    pub(crate) fn taken_along(
        &self,
        live: &BTreeMap<NodeId, (NodeId, VersionTag)>,
        removed: impl Fn(NodeId) -> bool,
        folder: impl Fn(NodeId) -> bool,
    ) -> BTreeSet<NodeId> {
        let mut taken = BTreeSet::new();
        let mut kept = BTreeSet::new();
        for &node in live.keys() {
            // Up through live folders to a removed one (a cycle or a gap ends the walk).
            let mut path = vec![node];
            let folder = loop {
                let at = path[path.len() - 1];
                let Some(&(parent, _)) = live.get(&at) else {
                    break None;
                };
                if !folder(parent) {
                    break None;
                }
                if removed(parent) {
                    break Some(parent);
                }
                if !live.contains_key(&parent) || path.contains(&parent) {
                    break None;
                }
                path.push(parent);
            };
            let Some(folder) = folder else {
                continue;
            };
            let took = self.took.get(&folder);
            let unchanged =
                |n: &NodeId| took.and_then(|t| t.get(n)) == live.get(n).map(|(_, version)| version);
            if path.iter().all(unchanged) {
                taken.insert(node);
            } else {
                kept.extend(path);
            }
        }
        &taken - &kept
    }

    /// Row `row` (a node at its version) went to Recently deleted; `rightly`: a user deleted it
    /// (on a device, or another app), or a folder's delete took it along. One that went there
    /// wrongly is a breach, whatever becomes of it.
    pub(crate) fn row_removed(&mut self, row: (NodeId, VersionTag), rightly: bool) {
        if rightly {
            self.removed_rightly.insert(row);
        }
        first(&mut self.wrongly_removed, || {
            (!rightly).then(|| format!("{:?} at {:?}", row.0, row.1))
        });
    }

    /// An upload changed the drive's executable bit: `what`, if no user asked for it.
    pub(crate) fn x_sent(&mut self, what: impl FnOnce() -> Option<String>) {
        first(&mut self.x_unasked, what);
    }

    /// Whether row `row` of Recently deleted went there rightly ([`Ledger::row_removed`]): only
    /// then may its blob go for good.
    pub(crate) fn removed_rightly(&self, row: &(NodeId, VersionTag)) -> bool {
        self.removed_rightly.contains(row)
    }

    /// The user of client `c` deleted its item `node` there (or moved it out of the folder, or
    /// a filter rule took it out), having seen it as `seen`.
    pub(crate) fn user_deleted(&mut self, c: usize, node: NodeId, seen: Seen) {
        self.user_deleted.insert((c, node), seen);
    }

    /// Whether some client's user deleted `node` there, as the drive has it now (`now`: an
    /// edit or a move made elsewhere since wins over the delete), and it isn't back there
    /// since: whichever device then removes it from the drive does what that user asked.
    pub(crate) fn deleted_by_user(&self, node: NodeId, now: &Seen) -> bool {
        self.user_deleted
            .iter()
            .any(|((_, n), seen)| *n == node && seen == now)
    }

    /// `node` is back on client `c`: its user's delete there lost, or the node came back to the
    /// drive since and from there to `c` (a restore alone doesn't undo the delete: the client
    /// sends it up again over the version back).
    pub(crate) fn back(&mut self, c: usize, node: NodeId) {
        self.user_deleted.remove(&(c, node));
        self.commit_lost.remove(&(c, node));
    }
}

impl Sim {
    /// Checks convergence, invariants and no data loss. Returns a description of the first
    /// failure.
    pub fn check(&self) -> Result<(), String> {
        let ledger = &self.ledger;
        if let Some(op) = &ledger.dangling {
            return Err(format!("created under a folder the server never had: {op}"));
        }
        // The marker of a file hashed on send is the planner's alone: never stored, nor sent.
        let marked = |s: &NodeState| s.content.is_some_and(|c| c.hash.is_on_send());
        for (c, client) in self.clients.iter().enumerate() {
            let trees = [&client.local, &client.base, &client.planned_remote];
            if let Some((n, _)) = trees.iter().flat_map(|t| t.iter()).find(|(_, s)| marked(s)) {
                return Err(format!("c{c}: {n:?} holds the hash-on-send marker"));
            }
            if let Some(e) = client
                .extra
                .iter()
                .find(|(_, e)| e.local_hash.is_some_and(|h| h.is_on_send()))
            {
                return Err(format!(
                    "c{c}: {:?}'s base holds the hash-on-send marker",
                    e.0
                ));
            }
        }
        if let Some((n, _)) = self.server.tree().iter().find(|(_, s)| marked(s)) {
            return Err(format!("the drive holds the hash-on-send marker in {n:?}"));
        }
        if let Some(what) = &ledger.narrow_differs {
            return Err(what.clone());
        }
        if let Some(what) = &ledger.read_only_wrote {
            return Err(format!(
                "a read-only folder planned a write to the drive: {what}"
            ));
        }
        if let Some(what) = &ledger.held_after_put_back {
            return Err(format!("after a put back: {what}"));
        }
        if let Some(what) = &ledger.wrote_waiting {
            return Err(format!(
                "wrote what waits for a folder no client reads: {what}"
            ));
        }
        if let Some(what) = &ledger.answer_undid {
            return Err(format!("a write's answer was recorded wrongly: {what}"));
        }
        if let Some(what) = &ledger.expects_differ {
            return Err(what.clone());
        }
        if let Some(plan) = &ledger.unguarded {
            return Err(format!("a mass delete went through unconfirmed: {plan}"));
        }
        if let Some(gone) = &ledger.gone_while_there {
            return Err(gone.clone());
        }
        if let Some(what) = &ledger.deleted_unverified {
            return Err(format!("deleted what wasn't checked: {what}"));
        }
        if let Some(what) = &ledger.replaced_unverified {
            return Err(format!("a download replaced what wasn't synced: {what}"));
        }
        // An item being deleted is aside for a step, or till the next sync's recovery: never
        // once the clients settled.
        for (c, client) in self.clients.iter().enumerate() {
            if let Some(node) = client.aside.keys().next() {
                return Err(format!("c{c}: {node:?} is left aside"));
            }
        }
        // A record recovery keeps holds its node off placements until settled: never for good.
        for (c, client) in self.clients.iter().enumerate() {
            if let Some(node) = client.placing.keys().next() {
                return Err(format!("c{c}: the record of {node:?} is never settled"));
            }
        }
        // Recently deleted holds only what a user deleted, or a folder's removal took along.
        if let Some(what) = &ledger.x_unasked {
            return Err(format!("{what}: a bit no user changed there"));
        }
        if let Some(what) = &ledger.wrongly_removed {
            return Err(format!(
                "{what} went to Recently deleted, though no one deleted it"
            ));
        }
        // What a folder's removal took along is removed, marked so or not yet.
        let taken = self.taken_along();
        let drive = self.server.tree();
        let mut server = drive.clone();
        for n in &taken {
            server.remove(*n);
        }
        // The folders in Recently deleted that something the plan reads on the drive is in,
        // through such folders: those a live child keeps (§6.3).
        let mut brought_back: BTreeSet<NodeId> = BTreeSet::new();
        for (_, live) in server.iter() {
            let mut at = live.parent;
            while let Some(gone) = self.server.removed.get(&at)
                && brought_back.insert(at)
            {
                at = gone.state.parent;
            }
        }
        let mut kept_here: BTreeSet<u64> = BTreeSet::new();
        // Items the drive refuses as they are (with the name it refuses), with what is in them.
        let mut refused_here: BTreeSet<NodeId> = BTreeSet::new();
        // Orphans some client leaves, its place there one it doesn't sync (§6.3, §10).
        let mut left_somewhere: BTreeSet<NodeId> = BTreeSet::new();
        // What some client may write to the drive syncs: a read-only one (§13) repairs nothing.
        let mut written_somewhere: BTreeSet<NodeId> = BTreeSet::new();
        // What waits for a folder no client reads, and the folders it keeps where it changed
        // (§6.3): no client writes it to the drive, a tag changed on it neither.
        let mut stays_waiting: BTreeSet<NodeId> = BTreeSet::new();
        // What waits on a client, or is left out there, by the end: that client's tag changes
        // of it aren't sent meanwhile (another's stand; an add that was sent and is lost
        // since isn't excused). Not checked: one made before it began to wait, that could
        // have been sent then and wasn't (the oracle doesn't know when a node began to wait).
        let mut waits_on: BTreeSet<(usize, NodeId)> = BTreeSet::new();
        // What waits for a folder no client reads on the drive, through folders in Recently
        // deleted too.
        let mut waits_on_drive: BTreeSet<NodeId> = BTreeSet::new();
        // The drive's orphans that wait on a client with the folder that client knows for
        // them (below), or that it doesn't sync, by how many clients: one that is so on every
        // client is no client's to recover.
        let mut orphan_waits: BTreeMap<NodeId, usize> = BTreeMap::new();
        for (c, client) in self.clients.iter().enumerate() {
            // A launcher whose bit the client doesn't hold is executable only as the user made
            // it here (§1): never as it came from the drive.
            let unasked = client.local.iter().find(|(n, s)| {
                s.content.is_some_and(|c| c.executable)
                    && !holds_executable(client.os, &s.name)
                    && !client.trusted.contains(n)
            });
            if let Some((n, s)) = unasked {
                return Err(format!(
                    "{}: {n:?} ({}) is executable, though the user never made it so",
                    client.name, s.name
                ));
            }
            let mut visible = client.local.clone();
            for n in filtered(&client.local, &client.filter) {
                if let Some(blob) = visible
                    .remove(n)
                    .and_then(|s| s.content)
                    .and_then(|c| ledger.blobs.get(&c.hash))
                {
                    kept_here.insert(*blob);
                }
            }
            // A member's, of the drive as it reads it: what is shared with it.
            // (Nothing, once it doesn't sync it any more: `Sim::end_share`.)
            let seen = client.member.then(|| match client.ended {
                true => self.server.as_unshared(),
                false => self.member_reads(),
            });
            let (mut synced, left, waiting) = match &seen {
                Some(seen) => {
                    let taken = self.taken_along_on(seen);
                    self.expected(c, seen, &seen.tree(), &taken)
                }
                None => self.expected(c, &self.server, &drive, &taken),
            };
            if !client.read_only {
                written_somewhere.extend(synced.ids());
            }
            // The drive's orphans this client doesn't sync (out of its scope, or left where
            // it holds nothing of them and doesn't sync their place in Recovered files
            // either: `Sim::left_orphans`): none of its to recover, as one that waits on it
            // isn't (`orphan_waits`). One it is to recover is in `synced`, and doesn't count.
            let unsynced: BTreeSet<NodeId> = (server.iter())
                .filter(|(n, s)| {
                    !s.parent.is_root() && !server.contains(s.parent) && !synced.contains(*n)
                })
                .map(|(n, _)| n)
                .collect();
            left_somewhere.extend(left);
            // What the client blocks for a refusal: each operation refused itself is one the
            // drive refuses as it is now (by its own judgement: a record that blocked one it
            // takes hid a later change); it stays on its client with what is in it, and
            // anything else converges.
            // Once nothing more happens, what the last plan still sent was tried and is blocked
            // behind one (an operation that waits for a refused one stays: a local cost, told
            // when it keeps coming back): it, too, stays as it is, unhidden.
            let mut base = client.base.clone();
            for (op, refused) in &client.blocked {
                if *refused && !self.drive_refused(c, op) {
                    return Err(format!(
                        "{}: the refusal record hid {op:?}, which the drive takes as it is",
                        client.name
                    ));
                }
            }
            // What waits for a folder no client reads (moved into it by a newer client,
            // `Action::IntoNewer`, after it synced here) is out of every plan: where the client
            // holds it, it stays as it is, its bytes kept here, and its base as it was. (One
            // put in place here for a plan that saw it wait is the ledger's: `wrote_waiting`.)
            waits_on_drive.extend(&waiting);
            for &n in &waiting {
                base.remove(n);
            }
            let mut aside: BTreeSet<NodeId> = (waiting.iter().copied())
                .filter(|n| visible.contains(*n))
                .collect();
            // What else here waits with it, as the engine's plan has it: what the merge places
            // in it (the drive's folder where the drive moved it, else the one here: a move
            // into it here, something made or changed here in it), up through folders gone
            // there. Changed here, on an identity's own drive (read-only, a change moves out),
            // it keeps the folders it is in here (§6.3; `kept`): those the client isn't to
            // have stay as they are, up to the first it is to have. Each on its own: what else
            // is in them and is gone there, unchanged here, still goes; what the drive moved
            // out of them converges; and what changed here beside it, in a folder kept so,
            // isn't left: its folder is made again there for it, its change sent (the engine
            // places it before it keeps folders), so it reaches only through such a folder.
            let changed = |k: NodeId| {
                let (Some(here), had) = (client.local.get(k), client.base.get(k)) else {
                    return false;
                };
                let local_hash = client.extra.get(&k).and_then(|e| e.local_hash);
                changed_here(here, had, local_hash, server.get(k))
            };
            // Whether `k`, changed here, was edited there too, to other bytes: a conflict whose
            // copy is made where the item is here (§5). Where that folder waits, or is gone there
            // and in one that waits, the copy isn't made, and the node waits with it (the
            // engine's `CopyWaits`): where the drive has it, it isn't followed meanwhile.
            // (Bytes alone: bytes changed here against a bit changed there fork in the engine
            // too, which no property of what waits makes; a bit changed here alone forks
            // nothing, §1.)
            let forks = |k: NodeId| {
                let file = client
                    .local
                    .get(k)
                    .is_some_and(|l| l.kind == NodeKind::File);
                let had = client.base.get(k).and_then(|b| b.content).map(|c| c.hash);
                let there = server.get(k).and_then(|d| d.content).map(|c| c.hash);
                file && changed(k) && there.is_some() && there != had
            };
            // Whether the merge places `n` where it is here: made here, or moved here where the
            // drive has it where its base does (or not at all).
            let placed_here = |n: NodeId| {
                let Some(here) = client.local.get(n) else {
                    return false;
                };
                client.base.get(n).is_none_or(|b| {
                    !b.same_place(here) && server.get(n).is_none_or(|d| d.same_place(b))
                })
            };
            // Whether `n`, set aside, is a folder the engine brings back where this client has
            // it: one in Recently deleted that waits there (`waiting`) and that a node the plan
            // reads on the drive is in (`brought_back`: live, and not taken along by a
            // removal, which reads as deleted and brings nothing back). `known_state` takes
            // the item here before the row in Recently deleted, so it comes back in the
            // folder it is in here, whatever folder the drive had it in last (a newer client
            // moved it before it was removed: filesync #626). And a folder gone there that
            // such a one keeps here (`held_back`, below): the engine brings each back in
            // turn, up to one that waits.
            // Not for a read-only client or a member (nothing is brought back there, §13;
            // none is in a property that moves nodes into a folder no client reads). Nor
            // followed: a folder this client knows by its base alone; and `brought_back`
            // goes by the drive alone, above the first folder by its last place there, a
            // client's filter and scope not asked, nor that what it is in is a folder.
            let mut held_back: BTreeSet<NodeId> = BTreeSet::new();
            let brings_back = !client.read_only && !client.member;
            let back_here = |held_back: &BTreeSet<NodeId>, n: NodeId| {
                let waits_there = waiting.contains(&n) && brought_back.contains(&n);
                brings_back && (waits_there || held_back.contains(&n))
            };
            let mut kept: BTreeSet<NodeId> = BTreeSet::new();
            let mut orphan_out: BTreeSet<NodeId> = BTreeSet::new();
            let reaches = |aside: &BTreeSet<NodeId>, kept: &BTreeSet<NodeId>, mut at: NodeId| {
                for _ in 0..=visible.len() {
                    if aside.contains(&at) && !kept.contains(&at) {
                        return true;
                    }
                    let Some(here) =
                        (visible.get(at)).filter(|_| !synced.contains(at) || kept.contains(&at))
                    else {
                        return false;
                    };
                    at = here.parent;
                }
                false
            };
            loop {
                let before = (aside.len(), kept.len());
                // An orphan on the drive (its folder nowhere there: a stale create landed
                // after the folder went for good) whose folder the client knows, by its item
                // here or else its base, in a chain of such folders up to one that waits: the
                // engine brings that folder back for it (§6.3, with the id it had), into the
                // one that waits, so both wait, as they are on this client: the folders it
                // has stay, and the orphan isn't fetched. (Not for a client whose filter or
                // scope leaves the place out, a read-only one, or a member: none of those is
                // in a property that moves nodes into a folder no client reads.)
                // Not checked from here on, knowingly: that the client doesn't fetch such an
                // orphan after all (held or not, it is set aside; the rule against placing
                // what waits looks for a folder no client reads above it on the drive, and
                // the orphan has none there). Nor followed: a folder of the chain known from
                // Recently deleted alone, or taken along, as the engine knows them.
                let orphans: Vec<(NodeId, NodeId)> = (drive.iter())
                    .filter(|(n, s)| {
                        !aside.contains(n)
                            && !orphan_out.contains(n)
                            && !s.parent.is_root()
                            && !drive.contains(s.parent)
                            && !self.server.removed.contains_key(&s.parent)
                    })
                    .map(|(n, s)| (n, s.parent))
                    .collect();
                for (n, mut at) in orphans {
                    let mut chain = Vec::new();
                    let waits = loop {
                        if aside.contains(&at) || waiting.contains(&at) {
                            break true;
                        }
                        if at.is_root() || synced.contains(at) || chain.len() > 64 {
                            break false;
                        }
                        let known = client.local.get(at).or(client.base.get(at));
                        let Some(known) = known.filter(|k| k.kind == NodeKind::Folder) else {
                            break false;
                        };
                        chain.push(at);
                        at = known.parent;
                    };
                    if waits {
                        // With what the drive has in the orphan: it waits with it.
                        for k in below(&drive, n).into_iter().chain(chain) {
                            orphan_out.insert(k);
                            if visible.contains(k) {
                                aside.insert(k);
                            }
                        }
                    }
                }
                let joins: Vec<NodeId> = (visible.iter())
                    .filter(|(k, _)| !aside.contains(k) || kept.contains(k))
                    .filter(|(k, here)| match synced.get(*k) {
                        Some(t) if client.base.get(*k).is_some_and(|b| !b.same_place(t)) => {
                            (aside.contains(&t.parent) && !kept.contains(&t.parent))
                                || (forks(*k) && reaches(&aside, &kept, here.parent))
                        }
                        Some(_) => reaches(&aside, &kept, here.parent),
                        // Gone there (or never there): kept where it changed or moved here
                        // (an edit or a move wins over a delete, §4), or holds what waits that
                        // stays in it (a live child keeps its folder, §6.3): what the merge
                        // places in it, or a folder brought back in it (`back_here`).
                        None => {
                            let moved = (client.base.get(*k)).is_some_and(|b| !b.same_place(here));
                            let holds = (client.local.children(*k)).any(|c| {
                                aside.contains(&c) && (placed_here(c) || back_here(&held_back, c))
                            });
                            (changed(*k) || moved || holds) && reaches(&aside, &kept, here.parent)
                        }
                    })
                    .map(|(k, _)| k)
                    .collect();
                // Of those, the folders gone there that a folder brought back keeps here: each
                // keeps the one it is in here in turn.
                let back: Vec<NodeId> = (joins.iter().copied())
                    .filter(|k| !synced.contains(*k))
                    .filter(|k| {
                        (client.local.children(*k))
                            .any(|c| aside.contains(&c) && back_here(&held_back, c))
                    })
                    .collect();
                held_back.extend(back);
                for k in joins {
                    aside.insert(k);
                    kept.remove(&k);
                }
                if !client.read_only {
                    let keep: Vec<NodeId> = (aside.iter().copied())
                        .filter(|n| changed(*n))
                        .flat_map(|n| {
                            (client.local.ancestors_iter(n))
                                .take_while(|a| !synced.contains(*a) || aside.contains(a))
                        })
                        .collect();
                    for folder in keep {
                        if aside.insert(folder) {
                            kept.insert(folder);
                        }
                    }
                }
                if (aside.len(), kept.len()) == before {
                    break;
                }
            }
            // The drive's orphans that wait here, by whichever rule: with their folder here,
            // or for one that waits (`orphan_waits`).
            for (n, s) in server.iter() {
                let orphan = !s.parent.is_root() && !server.contains(s.parent);
                let not_its =
                    unsynced.contains(&n) || aside.contains(&n) || orphan_out.contains(&n);
                if orphan && not_its {
                    *orphan_waits.entry(n).or_default() += 1;
                }
            }
            // What the engine's plan leaves out, its base kept where it is: what waits, on
            // the drive or here, the orphans that wait, and (below) what lost its name where
            // none is renamed on the drive for it, with what is in it (`leave_out`; here all
            // that is set aside with it, also what the drive has elsewhere, which the engine
            // plans: more than it leaves out).
            let mut out_of_plan: BTreeSet<NodeId> = (waiting.iter().copied())
                .chain(orphan_out.iter().copied())
                .chain(aside.iter().copied())
                .collect();
            for &n in &orphan_out {
                synced.remove(n);
                base.remove(n);
            }
            for &n in &aside {
                base.remove(n);
                synced.remove(n);
                let here = visible.remove(n);
                if let Some(blob) = here
                    .and_then(|s| s.content)
                    .and_then(|c| ledger.blobs.get(&c.hash))
                {
                    kept_here.insert(*blob);
                }
            }
            // What waits holds its name here, and so does a folder kept for it, till the wait
            // ends (sync semantics §8a): what the drive has under one of those names in that
            // folder (made there since, or renamed to it) is left out here meanwhile, with
            // what is in it. Not brought here (one here before, renamed there, stays as it is).
            let key = |s: &NodeState| (s.parent, hbsync_platform::name::name_key(&s.name));
            let held: BTreeSet<_> = (aside.iter())
                .filter_map(|n| client.local.get(*n).map(key))
                .collect();
            let newcomers: Vec<NodeId> = (synced.iter())
                .filter(|(_, s)| held.contains(&key(s)))
                .map(|(n, _)| n)
                .collect();
            for n in newcomers {
                if visible.contains(n) && !client.base.contains(n) {
                    return Err(format!(
                        "{}: {n:?} was put in place, though what waits holds its name",
                        client.name
                    ));
                }
                let blobs = (&ledger.blobs, &mut kept_here);
                let left_out = set_aside(n, &mut visible, &mut synced, &mut base, blobs);
                out_of_plan.extend(&left_out);
                // Left out here: this client's tag changes of it aren't sent meanwhile.
                waits_on.extend(left_out.into_iter().map(|n| (c, n)));
            }
            // No client writes a tag change on what waits, nor on a folder it keeps here (gone
            // there); one synced that waits with it here is live on the drive, where another
            // client's tag change of it stands.
            stays_waiting.extend(&waiting);
            waits_on.extend(aside.iter().map(|n| (c, *n)));
            stays_waiting.extend(
                aside
                    .into_iter()
                    .filter(|n| !self.server.live.contains_key(n)),
            );
            // Names that clash in what a member reads of the drive stay so (at its top, of
            // items whose folders aren't shared: no device of the drive's has them together,
            // and the member repairs nothing): the one here under the name keeps it (the one
            // on disk before one synced there and parked since, its delete planned when the
            // other came: put back on the drive, it waits as it is), and the others wait as
            // they are here, with what is in them, for as long (§13).
            let clashes = client.member.then(|| synced.violations());
            for v in clashes.into_iter().flatten() {
                let Violation::DuplicateName { nodes, .. } = v else {
                    continue;
                };
                let place = |t: &Tree, n: NodeId| {
                    t.get(n)
                        .map(|s| (s.parent, hbsync_platform::name::name_key(&s.name)))
                };
                let at = |t: &Tree, n: &NodeId| place(t, *n) == place(&synced, *n);
                let on_disk = nodes.iter().any(|n| at(&client.local, n));
                let (here, waiting): (Vec<NodeId>, Vec<NodeId>) =
                    (nodes.iter()).partition(|n| match on_disk {
                        true => at(&client.local, n),
                        false => at(&client.base, n),
                    });
                if here.len() != 1 {
                    return Err(format!(
                        "{}: of {nodes:?}, one name in what is shared, {here:?} are synced",
                        client.name
                    ));
                }
                // What waits holds its name here, where it is: what is to take that name
                // waits as well, and so on (a file renamed there to a name taken here keeps
                // its old one, which a new file of that name then waits for).
                let mut held = waiting;
                while let Some(n) = held.pop() {
                    let blobs = (&ledger.blobs, &mut kept_here);
                    for aside in set_aside(n, &mut visible, &mut synced, &mut base, blobs) {
                        out_of_plan.insert(aside);
                        let Some((folder, name)) = place(&client.local, aside) else {
                            continue;
                        };
                        let takes = |t: &NodeId| place(&synced, *t).is_some_and(|p| p.1 == name);
                        held.extend(synced.children(folder).filter(takes));
                    }
                }
            }
            // A parked item waits for its name, which a folder held back may keep.
            let left = client.blocked.iter().map(|(op, _)| op.node());
            let parked = client
                .parked
                .keys()
                .copied()
                .filter(|_| self.faults.refusing);
            let nodes: Vec<NodeId> = left
                .chain(client.last_plan.iter().map(|op| op.node()))
                .chain(parked)
                .collect();
            for n in nodes {
                let blobs = (&ledger.blobs, &mut kept_here);
                refused_here.extend(set_aside(n, &mut visible, &mut synced, &mut base, blobs));
            }
            // The tags as the client holds them, on both sides.
            // Read-only (§13), an executable bit its user changed here stays as it is.
            // Only where the drive's bit is the one synced: its change of it comes down.
            let changed_here: HashSet<NodeId> = (client.user_x.iter().copied())
                .filter(|n| {
                    let x = |t: &Tree| t.get(*n).and_then(|s| s.content).map(|c| c.executable);
                    x(&client.base) == x(&synced)
                })
                .collect();
            let x_kept = |tree: Tree| match client.read_only {
                true => without_x(tree, &changed_here),
                false => tree,
            };
            let server_view = view(&x_kept(held_by(&synced, client.os)));
            let local_view = view(&x_kept(held_by(&visible, client.os)));
            if local_view != server_view {
                return Err(format!(
                    "{} diverged:\n  local:  {local_view:?}\n  server: {server_view:?}",
                    client.name
                ));
            }
            if !client.local.violations().is_empty() {
                return Err(format!("{}: {:?}", client.name, client.local.violations()));
            }
            // The base of a folder this client no longer syncs and holds nothing of (let go:
            // a name it ignores, §10; read-only, one the drive holds that isn't shared with
            // it, §13) stays while the base of what its plan leaves out is below it (what
            // waits, here or not, and what lost its name: its base is kept where it is, and
            // a base is a tree). Forgotten once that one is planned again. (Not for one
            // below it that the drive refused: the engine plans those, and the folder with
            // them.) Allowed, not asked for, and of any folder not synced and not here:
            // the engine keeps the base of one it masks (in Recently deleted too, or out of
            // the scope) or, read-only, one the drive has, and settles away that of one
            // gone from the drive; which is which takes the engine's masks.
            for n in out_of_plan {
                if !client.base.contains(n) {
                    continue;
                }
                for above in client.base.ancestors(n) {
                    if !synced.contains(above) && !client.local.contains(above) {
                        base.remove(above);
                    }
                }
            }
            if view(&base) != view(&synced) {
                return Err(format!("{}: base not settled", client.name));
            }
            if !synced.violations().is_empty() {
                return Err(format!(
                    "server as {} syncs it: {:?}",
                    client.name,
                    synced.violations()
                ));
            }
        }
        // Names are judged per client (above): a clash among nodes every client filters stays,
        // as no client syncs them, and any client that does would rename one.
        // An orphan whose adoption the drive refused stays one (the record holds it back).
        let broken: Vec<_> = server
            .violations()
            .into_iter()
            .filter(|v| !matches!(v, Violation::DuplicateName { .. }))
            .filter(|v| !matches!(v, Violation::Orphan { node, .. } if refused_here.contains(node)))
            // One left by a client whose place there it doesn't sync, and synced by no client
            // that writes, stays (§6.3, §10): a member may have it at its top, where it is
            // shared with it, and repairs nothing (§13).
            .filter(|v| {
                !matches!(v, Violation::Orphan { node, .. }
                    if left_somewhere.contains(node) && !written_somewhere.contains(node))
            })
            // What is in a folder no client reads waits for it, in Recently deleted too, and so
            // does what is in a folder in Recently deleted that is in one: no client brings
            // that folder back while it waits (`Action::IntoNewer`).
            .filter(|v| {
                !matches!(v, Violation::Orphan { node, parent }
                    if self.server.unreadable_on_drive().any(|(n, _)| n == parent)
                        || waits_on_drive.contains(node)
                        || orphan_waits.get(node) == Some(&self.clients.len()))
            })
            // One in a file stays there while no client that writes syncs it (a member has it
            // at the top where the file isn't shared with it, and repairs nothing: §13).
            .filter(|v| {
                !matches!(v, Violation::ParentNotFolder { node, .. }
                    if !written_somewhere.contains(node))
            })
            // A cycle whose repair (a move out of it) the drive refused stays one, and so does
            // one no client that writes syncs any of (each filters it, or only follows the
            // drive: §10, §13).
            .filter(|v| {
                let Violation::Cycle { node } = v else {
                    return true;
                };
                let up = up_from(&server, *node);
                !(up.iter().any(|n| refused_here.contains(n))
                    || !up.iter().any(|n| written_somewhere.contains(n)))
            })
            .collect();
        if !broken.is_empty() {
            return Err(format!("server: {broken:?}"));
        }
        if let Some(what) = &ledger.removed_after_contents {
            return Err(format!("a folder was removed after what is in it: {what}"));
        }
        if let Some(what) = &ledger.emptied_unlisted {
            return Err(format!("deleting for good took what it mustn't: {what}"));
        }
        if let Some(what) = &ledger.emptied_kept {
            return Err(format!(
                "an item emptied stayed, though nothing kept it: {what}"
            ));
        }
        // Nothing moved what waits for a hash.
        if let Some(what) = &ledger.moved_waiting {
            return Err(what.clone());
        }
        // Every plan named the files not hashed yet.
        if let Some(what) = &ledger.unhashed_unnamed {
            return Err(what.clone());
        }
        // No folder wrote outside its part of the drive.
        if let Some(op) = &ledger.scope_breach {
            return Err(format!(
                "a folder wrote outside its part of the drive: {op}"
            ));
        }
        // A computer holds a node in one of its folders at most.
        for &(a, b) in &self.computers {
            let (a, b) = (&self.clients[a].local, &self.clients[b].local);
            if let Some(both) = a.ids().filter(|n| b.contains(*n)).min() {
                return Err(format!("{both:?} is in both folders of one computer"));
            }
        }
        // What is in a folder no client reads stays in it while it is there; what a newer
        // client moved in, while it stays on the drive as the file it was: no client writes
        // what waits ([`Ledger::wrote_waiting`]), but once it left the drive it is a deleted
        // node to every client (an edit here wins, restoring it where it is here, §4), or a
        // node made again (one a device held unsynced, sent up once it went for good).
        for (folder, kids) in &self.server.unreadable {
            if !self.server.live.contains_key(folder) {
                continue;
            }
            if let Some(kid) = kids.iter().find(|k| {
                self.server.live.get(k).is_some_and(|n| {
                    n.state.parent != *folder
                        && !self.server.left_since_moved_in(**k, n.remote.file_id)
                })
            }) {
                return Err(format!("{kid:?} left the folder no client reads"));
            }
        }
        // Deleted it may be (the phone), moved never; a device syncing it brings it back.
        let docs = server.get(Role::Documents.node());
        if docs.is_some_and(|s| s.parent != NodeId::ROOT) {
            return Err("the role folder left the top".into());
        }
        if let Some(c) = self.clients.iter().find(|c| {
            let top = c.coords.top;
            !top.is_root() && !self.server.live.contains_key(&top)
        }) {
            return Err(format!("{}'s folder is gone though it syncs it", c.name));
        }
        if self.clients.iter().any(|c| c.is_desktop())
            && !self.server.live.contains_key(&NodeId::DESKTOPS)
        {
            return Err("Desktops is gone though a Desktop syncs".into());
        }
        if let Some((_, bad)) = server
            .iter()
            .filter(|(_, s)| check_remote_name(&s.name).is_err() || s.name.starts_with(".hbsync-"))
            .min_by_key(|(n, _)| *n)
        {
            return Err(format!("server: invalid name {:?}", bad.name));
        }
        let mut present: BTreeSet<u64> = server
            .iter()
            .filter_map(|(_, s)| s.content.and_then(|c| ledger.blobs.get(&c.hash).copied()))
            .collect();
        // Recently deleted keeps what was deleted, until the purge.
        let taken = taken.iter().filter_map(|n| self.server.live.get(n));
        present.extend(self.server.removed.values().chain(taken).filter_map(|n| {
            n.state
                .content
                .and_then(|c| ledger.blobs.get(&c.hash).copied())
        }));
        // Filtered items are kept on their client only.
        present.extend(kept_here);
        // What moved out of a read-only folder is kept where it went (§13).
        present.extend(
            self.clients
                .iter()
                .flat_map(|c| c.moved_out.iter().flat_map(|t| t.iter()))
                .filter_map(|(_, s)| s.content.and_then(|c| ledger.blobs.get(&c.hash).copied())),
        );
        let lost: Vec<u64> = ledger
            .written
            .difference(&ledger.superseded)
            .filter(|b| !present.contains(b))
            .copied()
            .collect();
        if !lost.is_empty() {
            return Err(format!("lost blobs {lost:?}; present {present:?}"));
        }
        let held_at_removal = |node: NodeId, name: &str| {
            let tags = self.server.tags_at_removal.get(&node)?;
            tags.get(name).map(|t| t.colour)
        };
        let left_as_is = &refused_here | &stays_waiting;
        self.ledger
            .tags
            .check(&server, &left_as_is, &waits_on, held_at_removal)?;
        Ok(())
    }
}

impl Sim {
    /// The live nodes a folder's removal took along, as it happened ([`Ledger::taken_along`]),
    /// not as the engine's rule has it.
    pub(crate) fn taken_along(&self) -> BTreeSet<NodeId> {
        self.taken_along_on(&self.server)
    }

    /// The drive as a member of what its owner shares reads it, by the oracle's own walk (the
    /// model's is `Server::as_shared`, which its member plans from): the files shared with it,
    /// live and in Recently deleted, and a live one at the top unless its folder is among
    /// them in a version a client reads (§13).
    fn member_reads(&self) -> Server {
        let drive = &self.server;
        let (mut live, mut removed) = (drive.live.clone(), drive.removed.clone());
        live.retain(|_, n| drive.shared.contains(&n.remote.file_id));
        removed.retain(|_, n| drive.shared.contains(&n.remote.file_id));
        let folders: BTreeSet<NodeId> = (live.keys().chain(removed.keys()))
            .filter(|n| !drive.unreadable.contains_key(n))
            .copied()
            .collect();
        for n in live.values_mut() {
            if !folders.contains(&n.state.parent) {
                n.state.parent = NodeId::ROOT;
            }
        }
        drive.holding(live, removed)
    }

    /// [`Sim::taken_along`] on the drive as `server` has it (a member's reading of it:
    /// [`Sim::member_reads`]).
    fn taken_along_on(&self, server: &Server) -> BTreeSet<NodeId> {
        let live = (server.live.iter())
            .map(|(n, l)| (*n, (l.state.parent, l.remote.version)))
            .collect();
        let folder = |n: NodeId| {
            server
                .node(n)
                .is_some_and(|(s, _)| s.state.kind == NodeKind::Folder)
        };
        self.ledger
            .taken_along(&live, |f| server.removed.contains_key(&f), folder)
    }

    /// What client `c` syncs of the drive, in its folder's coordinates, by the oracle's own
    /// walks: the live nodes in its folder's part (the main folder's: all but the role folders
    /// and what is in them; a role folder's: what is in it), but for what a delete took along
    /// (`taken`) and what its filter leaves out; with the orphans its engine leaves to other
    /// clients ([`Sim::left_orphans`]), out of it. And what waits for a folder no client reads
    /// (in it, at any depth), wherever it is: in no client's part.
    fn expected(
        &self,
        c: usize,
        server: &Server,
        drive: &Tree,
        taken: &BTreeSet<NodeId>,
    ) -> (Tree, BTreeSet<NodeId>, BTreeSet<NodeId>) {
        let (coords, outside) = (self.clients[c].coords, self.clients[c].scope().outside);
        // A folder no client reads, while it is on the drive, and what is in it: what is in
        // it waits for it (`Action::NewerFolder`, `Action::IntoNewer`).
        let unread: BTreeSet<NodeId> = server.unreadable_on_drive().map(|(n, _)| *n).collect();
        let mut waiting = BTreeSet::new();
        // A node's place goes through the folders in Recently deleted above it too (sync
        // semantics §12): what is in one whose chain reaches a role folder is that folder's,
        // never the main folder's, even where no device brings it back (the role folder's
        // client then leaves it, `left_orphans`).
        let removed = |n: &NodeId| server.removed.get(n).map(|r| r.state.parent);
        let mut tree = Tree::new();
        for (node, n) in &server.live {
            let mut up = up_from(drive, *node);
            while let Some(&last) = up.last()
                && let Some(parent) = removed(&last)
                && !up.contains(&parent)
            {
                up.push(parent);
                up.extend(up_from(drive, parent).into_iter().skip(1));
            }
            let ours = match coords.top {
                top if top.is_root() => !outside.iter().any(|out| up.contains(out)),
                top => *node != top && up.contains(&top),
            };
            let waits = up.iter().any(|a| unread.contains(a));
            if waits && !unread.contains(node) {
                // With the folders in Recently deleted it is in there: it keeps them, waiting.
                waiting.insert(*node);
                let gone = up.iter().take_while(|a| !unread.contains(*a));
                waiting.extend(gone.filter(|a| server.removed.contains_key(*a)));
            }
            if ours && !waits && !taken.contains(node) {
                let parent = coords.from_drive(n.state.parent);
                tree.insert(
                    *node,
                    NodeState {
                        parent,
                        ..n.state.clone()
                    },
                );
            }
        }
        for n in filtered(&tree, &self.clients[c].filter) {
            tree.remove(n);
        }
        let left = self.left_orphans(c, server, &tree, drive);
        for n in &left {
            tree.remove(*n);
        }
        (tree, left, waiting)
    }

    /// What of `tree` (what client `c` syncs of the drive) its engine leaves to other clients
    /// (sync semantics §6.3, §10): an orphan (its folder nowhere, or a file) it holds nothing
    /// of, whose place it doesn't sync, in Recovered files or at its top, with what is below
    /// it; in a read-only folder, every orphan (§13). (What is below a recovered one at an
    /// ignored name is connected once it is, and filtered as anything.)
    fn left_orphans(
        &self,
        c: usize,
        server: &Server,
        tree: &Tree,
        drive: &Tree,
    ) -> BTreeSet<NodeId> {
        let client = &self.clients[c];
        // What the client's scan reports: not what it ignores, kept on its device only.
        let ignored: BTreeSet<NodeId> = filtered(&client.local, &client.filter)
            .into_iter()
            .collect();
        // What the client holds: an item here, in view; never a base alone (§6.3, "What a
        // device holds of a node").
        let held = |n: &NodeId| client.local.contains(*n) && !ignored.contains(n);
        let names = |path: &[&str], is_dir| client.filter.names(path.iter().copied(), is_dir);
        // Where an orphan goes, as the engine's `recovered_path` finds it: Recovered files
        // where the tree has it; masked on the drive, the top; live but out of the tree
        // otherwise (taken along, waiting, in a role folder), or in Recently deleted with its
        // folder out of the tree, nowhere known: every orphan left; made here if the client
        // syncs its name, else the top; at a role folder's top, the top.
        let removed = server.removed.get(&NodeId::RECOVERED);
        let recovered: Option<Vec<&str>> = match tree.path(NodeId::RECOVERED) {
            _ if !client.coords.top.is_root() => Some(Vec::new()),
            Some(path) => Some(path),
            None if drive.contains(NodeId::RECOVERED) => drive
                .path(NodeId::RECOVERED)
                .filter(|path| !names(path, true).is_sync())
                .map(|_| Vec::new()),
            None => match removed {
                Some(r) => tree.path(r.state.parent).map(|mut path| {
                    path.push(&r.state.name);
                    path
                }),
                None if names(&[RECOVERED_NAME], true).is_sync() => Some(vec![RECOVERED_NAME]),
                None => Some(Vec::new()),
            },
        };
        let mut left = BTreeSet::new();
        for (node, state) in tree.iter() {
            let orphan = !state.parent.is_root()
                && tree
                    .get(state.parent)
                    .is_none_or(|p| p.kind == NodeKind::File);
            if !orphan {
                continue;
            }
            let subtree = below(tree, node);
            // A read-only folder writes nothing to the drive, Recovered files neither: every
            // orphan waits, out of it (§13).
            if client.read_only {
                left.extend(subtree);
                continue;
            }
            if subtree.iter().any(held) {
                continue;
            }
            // In a folder in Recently deleted at a place the client filters (masked): another
            // device's to bring back with it, no orphan (§6.3, §10).
            if let Some(parent) = server.removed.get(&state.parent)
                && let Some(path) = self.through_removed(c, state.parent)
                && !names(&path, parent.state.kind == NodeKind::Folder).is_sync()
            {
                left.extend(subtree);
                continue;
            }
            let synced = recovered.as_ref().is_some_and(|place| {
                let mut path = place.clone();
                path.push(&state.name);
                names(&path, state.kind == NodeKind::Folder).is_sync()
            });
            if !synced {
                left.extend(subtree);
            }
        }
        left
    }

    /// The names from client `c`'s top down to `folder`, through live folders and folders in
    /// Recently deleted: `None` where the chain doesn't reach the top.
    fn through_removed(&self, c: usize, folder: NodeId) -> Option<Vec<&str>> {
        let top = self.clients[c].coords.top;
        let mut names = Vec::new();
        let mut at = folder;
        while at != top {
            let state = match self.server.removed.get(&at) {
                Some(r) => &r.state,
                None => &self.server.live.get(&at)?.state,
            };
            names.push(state.name.as_str());
            at = state.parent;
            if names.len() > self.server.live.len() + self.server.removed.len() {
                return None; // a cycle
            }
        }
        names.reverse();
        Some(names)
    }
}

/// A planned operation as the oracle reads it: it may not import the engine's `Op`. `op` is
/// the operation, for the oracle's messages.
pub(crate) struct Planned<'a> {
    pub(crate) node: NodeId,
    pub(crate) what: What,
    pub(crate) op: &'a dyn Debug,
}

/// What a [`Planned`] operation does, as far as the oracle's checks of a plan go.
pub(crate) enum What {
    RemoteDelete,
    LocalDelete {
        subtree: Vec<NodeId>,
    },
    /// A forget with something here (§10): deletes it as a [`What::LocalDelete`] would.
    Forget {
        subtree: Vec<NodeId>,
    },
    /// Out of a read-only folder (§13), with what is below it.
    Evict {
        subtree: Vec<NodeId>,
    },
    LocalMove {
        parent: NodeId,
        name: String,
    },
    RemoteUpdate {
        parent: NodeId,
        name: String,
    },
    /// A new id for the item here (§10).
    Detach {
        new_node: NodeId,
    },
    /// The drive's version put in place of the item here, in folder `parent` (a move, where
    /// that is another one).
    LocalReplace {
        parent: NodeId,
    },
    Other,
}

/// What a delete here of `node` expects to take, sorted, worked out on its own: `node` and what
/// is below it here, but what the plan moves out of it first (`moving`, below `node`) with
/// what is below that. Round a cycle (another writer's moves), each node once, `node` always.
fn delete_expects(local: &Tree, node: NodeId, moving: &HashSet<NodeId>) -> Vec<NodeId> {
    let mut kept = vec![node];
    let mut seen = HashSet::from([node]);
    let mut next = vec![node];
    while let Some(n) = next.pop() {
        for child in local.children(n) {
            if !moving.contains(&child) && seen.insert(child) {
                kept.push(child);
                next.push(child);
            }
        }
    }
    kept.sort();
    kept
}

/// `local` with the items detached (§10, `detached`: old id → new) under their new ids, with
/// what is below them.
fn at_new_ids(local: &Tree, detached: &HashMap<NodeId, NodeId>) -> Tree {
    let mut tree = local.clone();
    for (&old, &new) in detached {
        let kids: Vec<NodeId> = tree.children(old).collect();
        if let Some(state) = tree.remove(old) {
            tree.insert(new, state);
        }
        for kid in kids {
            if let Some(mut state) = tree.get(kid).cloned() {
                state.parent = new;
                tree.insert(kid, state);
            }
        }
    }
    tree
}

/// A plan and what it was made from, for [`Ledger::plan_made`].
pub(crate) struct PlanSeen<'a> {
    pub(crate) client: &'a str,
    pub(crate) local: &'a Tree,
    pub(crate) base: &'a Tree,
    /// The drive as the client sees it.
    pub(crate) remote: &'a Tree,
    pub(crate) filter: &'a Filter,
    /// The files here not hashed yet.
    pub(crate) unhashed: &'a HashSet<NodeId>,
    /// Those the plan names (`Plan::unhashed`), and of them those it says something else
    /// waits for (`Plan::waiting`).
    pub(crate) named: (&'a [NodeId], &'a [NodeId]),
    pub(crate) ops: &'a [Planned<'a>],
    pub(crate) held: &'a [Planned<'a>],
    pub(crate) all_ops: &'a dyn Debug,
    pub(crate) all_held: &'a dyn Debug,
    pub(crate) synced_files: usize,
    pub(crate) confirmed: &'a HashSet<NodeId>,
    pub(crate) wiped: &'a HashSet<NodeId>,
    /// The synced files gone here and gone there, unconfirmed, in the whole dirty set, and of
    /// them those in the rest of it (another page's, in pages): the guard weighs the whole
    /// delete (§7), a file gone on both sides too.
    pub(crate) pending: (usize, usize),
    pub(crate) outside: (usize, usize),
}

impl Ledger {
    /// Checks a plan `seen` made: it moves nothing that waits for a hash (sync semantics
    /// §6.3), and, with the guard at `guard`, deletes no more than the guard lets through
    /// unconfirmed (§7).
    pub(crate) fn plan_made(&mut self, seen: &PlanSeen<'_>, guard: Option<usize>) {
        let PlanSeen {
            local,
            base,
            remote,
            unhashed,
            ..
        } = *seen;
        // The new ids of those the plan detaches (§10).
        let detached: HashMap<NodeId, NodeId> = seen
            .ops
            .iter()
            .filter_map(|p| match p.what {
                What::Detach { new_node } => Some((p.node, new_node)),
                _ => None,
            })
            .collect();
        // What moves out of a read-only folder (§13), and the tree here with the detached items
        // under their new ids (its plan's view), for those.
        let evicts: Vec<&Planned<'_>> = (seen.ops.iter())
            .filter(|p| matches!(p.what, What::Evict { .. }))
            .collect();
        let detached_here = (!evicts.is_empty()).then(|| at_new_ids(local, &detached));
        // What waits for a hash, worked out on its own (sync semantics §6.3): every folder a
        // file here not hashed yet is in, on any side, and every folder those are in, on the
        // drive as this device sees it (what its filter leaves out is out of view); a detached
        // item is a new one here, waiting where it is here only, under its new id.
        let out_of_view: HashSet<NodeId> = filtered(remote, seen.filter).into_iter().collect();
        let mut waiting: HashSet<NodeId> = HashSet::new();
        let mut queue: Vec<(NodeId, bool)> = unhashed
            .iter()
            .map(|n| (*n, !detached.contains_key(n)))
            .collect();
        while let Some((n, synced)) = queue.pop() {
            let sides: &[(&Tree, bool)] = match synced {
                true => &[(local, false), (remote, true), (base, false)],
                false => &[(local, false)],
            };
            for (i, (tree, on_drive)) in sides.iter().enumerate() {
                if *on_drive && out_of_view.contains(&n) {
                    continue;
                }
                if let Some(s) = tree.get(n)
                    && !s.parent.is_root()
                    && !(*on_drive && out_of_view.contains(&s.parent))
                    && waiting.insert(s.parent)
                {
                    // Reached here, a detached folder is its new item, here only; reached
                    // through the drive or the base, its old node, on every side.
                    let here = i == 0;
                    queue.push((s.parent, !(here && detached.contains_key(&s.parent))));
                }
            }
        }
        // A detached folder waits under both its ids.
        let waiting: HashSet<NodeId> = waiting
            .iter()
            .filter_map(|n| detached.get(n).copied())
            .chain(waiting.iter().copied())
            .collect();
        let old_of: HashMap<NodeId, NodeId> =
            detached.iter().map(|(old, new)| (*new, *old)).collect();
        // Each plan names every file here not hashed yet, by the id the store knows it by (a
        // detached one's old id), each once, and what something else waits for among them:
        // the engine reads those it names, and tells the ones it can't (sync semantics §6.3).
        first(&mut self.unhashed_unnamed, || {
            let (named, waited) = seen.named;
            let set: HashSet<NodeId> = named.iter().copied().collect();
            let wrong = set != *unhashed
                || set.len() != named.len()
                || !waited.iter().all(|n| set.contains(n));
            wrong.then(|| {
                format!(
                    "{}: the plan names {named:?} as not hashed yet ({waited:?} waited for), \
                     of {unhashed:?}",
                    seen.client
                )
            })
        });
        // No plan touches a file here not hashed yet, or moves, renames or deletes what holds
        // it, on any side.
        first(&mut self.moved_waiting, || {
            let touched: HashSet<NodeId> = unhashed
                .iter()
                .map(|n| detached.get(n).copied().unwrap_or(*n))
                .collect();
            seen.ops
                .iter()
                .find(|p| {
                    let node = p.node;
                    // A detached item's place here is its old node's.
                    let at = old_of.get(&node).copied().unwrap_or(node);
                    let moved = |t: &Tree, parent: &NodeId, name: &str| {
                        t.get(at)
                            .is_some_and(|s| s.parent != *parent || s.name != name)
                    };
                    // A detach only gives the item here another id (§10): it stays as it is.
                    let detach = matches!(p.what, What::Detach { .. });
                    ((touched.contains(&node) || unhashed.contains(&node)) && !detach)
                        || (waiting.contains(&node)
                            && match &p.what {
                                What::RemoteDelete
                                | What::LocalDelete { .. }
                                | What::Forget { .. } => true,
                                // Local only: what it takes is what is below it here.
                                What::Evict { .. } => {
                                    let here = detached_here.as_ref().unwrap_or(local);
                                    let old = |n: &NodeId| {
                                        (detached.iter().find(|(_, new)| *new == n))
                                            .map_or(*n, |(old, _)| *old)
                                    };
                                    below(here, node).iter().any(|n| unhashed.contains(&old(n)))
                                }
                                What::LocalMove { parent, name } => moved(local, parent, name),
                                What::RemoteUpdate { parent, name } => moved(remote, parent, name),
                                _ => false,
                            })
                })
                .map(|p| format!("{}: {:?} moves what waits for a hash", seen.client, p.op))
        });
        // What a delete here expects to take, worked out on its own: its folder here less what
        // the plan moves out of it first (a move, a download to another folder: they run before
        // the deletes), each with what is below it. It takes that or nothing (anything else
        // there makes it stale).
        let moving: HashSet<NodeId> = seen
            .ops
            .iter()
            .filter_map(|p| match &p.what {
                What::LocalMove { parent, .. } | What::LocalReplace { parent } => local
                    .get(p.node)
                    .is_some_and(|l| l.parent != *parent)
                    .then_some(p.node),
                _ => None,
            })
            .collect();
        // What moves out of a read-only folder (§13) expects the same, and runs before the
        // deletes too: a detached item (§10) under its new id, with what is below it.
        let mut differ = None;
        for p in &evicts {
            let (What::Evict { subtree }, Some(here)) = (&p.what, &detached_here) else {
                continue;
            };
            let want = delete_expects(here, p.node, &moving);
            if differ.is_none() && *subtree != want {
                differ = Some(format!(
                    "{}: {:?} expects {subtree:?}, not what its folder holds less what the \
                     plan moves out of it ({want:?})",
                    seen.client, p.op
                ));
            }
        }
        // (A detached one under the id the folder holds it by here: the delete runs after the
        // detach, and finds it moved out.)
        let old_id: HashMap<NodeId, NodeId> = detached.iter().map(|(&o, &n)| (n, o)).collect();
        let mut moving = moving;
        moving.extend(
            evicts
                .iter()
                .map(|p| old_id.get(&p.node).copied().unwrap_or(p.node)),
        );
        let expects = |node: NodeId| delete_expects(local, node, &moving);
        // Each delete's, once, compared with what it expects (sorted, as the plan keeps it).
        let mut expected: HashMap<NodeId, Vec<NodeId>> = HashMap::new();
        for p in seen.ops.iter().chain(seen.held) {
            let (What::LocalDelete { subtree } | What::Forget { subtree }) = &p.what else {
                continue;
            };
            let want = expects(p.node);
            if differ.is_none() && (!subtree.is_sorted() || *subtree != want) {
                differ = Some(format!(
                    "{}: {:?} expects {subtree:?}, not what its folder holds less what the \
                     plan moves out of it ({want:?})",
                    seen.client, p.op
                ));
            }
            expected.insert(p.node, want);
        }
        first(&mut self.expects_differ, || differ);
        // The guard's rule, checked independently: no plan deletes more files on a side than
        // the limit (or every file) without the user's confirmation.
        let Some(min) = guard else {
            return;
        };
        let (synced_files, confirmed, wiped) = (seen.synced_files, seen.confirmed, seen.wiped);
        // Counted only until the first breach is kept.
        first(&mut self.unguarded, || {
            let trips = |n: usize| n > min || (synced_files > 0 && n >= synced_files && n > 1);
            // The files a delete here takes, as the guard counts them (here, synced or not):
            // what it expects to find, worked out above.
            let files_in = |node: NodeId| {
                expected[&node]
                    .iter()
                    .filter(|n| local.get(**n).is_some_and(|s| s.kind == NodeKind::File))
                    .count()
            };
            // Remote deletes of files, and of them those synced here (a synced file gone here: the
            // guard's pending counts those over the whole dirty set; one not synced here, as what
            // a folder removed elsewhere left on the drive, it weighs in its plan only).
            let (mut deleted, mut deleted_synced, mut deleted_here) = (0, 0, 0);
            // What was in a confirmed folder whose delete waits for a hash is confirmed: one
            // synced, gone on a side (or taken along by a folder gone on the drive), holding a
            // file here not hashed yet on any side.
            let waits: HashSet<NodeId> = confirmed
                .iter()
                .copied()
                .filter(|f| {
                    let gone =
                        !local.contains(*f) || remote.path(*f).is_none() || out_of_view.contains(f);
                    base.contains(*f) && gone && waiting.contains(f)
                })
                .collect();
            // A removal of what a folder's removal took along is answered by that folder's
            // answer (§7).
            let mut along: HashMap<NodeId, NodeId> = HashMap::new();
            if !confirmed.is_empty() {
                let removals: HashSet<NodeId> = seen
                    .ops
                    .iter()
                    .filter(|p| matches!(p.what, What::RemoteDelete))
                    .map(|p| p.node)
                    .collect();
                for p in seen.ops {
                    if let What::LocalDelete { subtree } = &p.what {
                        along.extend(
                            subtree
                                .iter()
                                .filter(|n| **n != p.node && removals.contains(n))
                                .map(|n| (*n, p.node)),
                        );
                    }
                }
            }
            let confirmed_node = |n: NodeId| {
                confirmed.contains(&n) || base.ancestors(n).iter().any(|a| waits.contains(a))
            };
            let unconfirmed = |p: &&Planned<'_>| {
                !confirmed_node(p.node) && !along.get(&p.node).is_some_and(|f| confirmed_node(*f))
            };
            let held_removals: HashSet<NodeId> = seen
                .held
                .iter()
                .filter(|p| matches!(p.what, What::RemoteDelete))
                .map(|p| p.node)
                .collect();
            if !seen.held.is_empty() {
                // A folder isn't deleted here while the removal from the drive of what its
                // removal took along is held (#359): one removal, held as one.
                if let Some(p) = seen.ops.iter().find(|p| {
                    matches!(&p.what, What::LocalDelete { subtree }
                        if subtree.iter().any(|n| held_removals.contains(n)))
                }) {
                    return Some(format!(
                        "{} deletes {:?} here while the removal of what it took along is held: {:?}",
                        seen.client, p.op, seen.all_held
                    ));
                }
                // Nor is what a held delete here takes removed from the drive meanwhile.
                let held_here: HashSet<NodeId> = seen
                    .held
                    .iter()
                    .filter_map(|p| match &p.what {
                        What::LocalDelete { subtree } => Some(subtree.iter().copied()),
                        _ => None,
                    })
                    .flatten()
                    .collect();
                if let Some(p) = seen
                    .ops
                    .iter()
                    .find(|p| matches!(p.what, What::RemoteDelete) && held_here.contains(&p.node))
                {
                    return Some(format!(
                        "{} removes {:?} from the drive while the delete here that takes it is held: \
                         {:?}",
                        seen.client, p.op, seen.all_held
                    ));
                }
            }
            for p in seen.ops.iter().filter(unconfirmed) {
                match p.what {
                    What::RemoteDelete
                        if remote.get(p.node).is_some_and(|s| s.kind == NodeKind::File) =>
                    {
                        deleted += 1;
                        deleted_synced += usize::from(base.contains(p.node));
                    }
                    What::LocalDelete { .. } => deleted_here += files_in(p.node),
                    _ => {}
                }
            }
            // Removals from elsewhere are followed, but every synced file over the limit.
            let every = |n: usize| synced_files > 0 && n >= synced_files && n > min;
            // Held before (sticky till answered) isn't judged again.
            let was_wiped = |n: NodeId| {
                wiped.contains(&n) || base.ancestors(n).iter().any(|a| wiped.contains(a))
            };
            // A folder's delete here held with the removals of what in it its removal took
            // along is held with them (§7).
            let held_deleted_here: usize = seen
                .held
                .iter()
                .map(|p| match &p.what {
                    // Nor a delete taking along what was held so (held with it, §7).
                    What::LocalDelete { subtree }
                        if !was_wiped(p.node)
                            && !subtree
                                .iter()
                                .any(|n| wiped.contains(n) || held_removals.contains(n)) =>
                    {
                        files_in(p.node)
                    }
                    _ => 0,
                })
                .sum();
            // And what was held so stays held till answered.
            if let Some(p) = seen.ops.iter().filter(unconfirmed).find(|p| {
                matches!(&p.what, What::LocalDelete { subtree }
                        if was_wiped(p.node) || subtree.iter().any(|n| wiped.contains(n)))
            }) {
                return Some(format!(
                    "{} deletes what was held as every synced file, unanswered: {:?}",
                    seen.client, p.op
                ));
            }
            // Judged with what is held so already: the engine weighs all its removals elsewhere
            // together (a new one held with a held wipe as every synced file).
            let held_all: usize = seen
                .held
                .iter()
                .map(|p| match p.what {
                    What::LocalDelete { .. } => files_in(p.node),
                    _ => 0,
                })
                .sum();
            // In pages, with what other pages have to delete; all of it, as the dirty set has
            // it (what the drive no longer has: removed every synced file).
            let (here_elsewhere, there_elsewhere) = seen.outside;
            let there_all = seen
                .pending
                .1
                .max(held_all + deleted_here + there_elsewhere);
            let held_elsewhere = held_deleted_here > 0 && !every(there_all);
            // And what isn't held is judged with what is: one let through that makes every
            // synced file with a held wipe should have been held with it.
            if deleted_here > 0 && held_all > held_deleted_here && every(there_all) {
                return Some(format!(
                    "{} let {deleted_here} removals from elsewhere through that, with the {held_all} \
                     held, are every synced file ({synced_files})",
                    seen.client
                ));
            }
            if held_elsewhere {
                return Some(format!(
                    "{} held {held_deleted_here} removals from elsewhere ({held_all} with what was \
                     held before), short of every synced file ({synced_files}): {:?}",
                    seen.client, seen.all_held
                ));
            }
            // Gone here over the whole dirty set: the guard's pending count, or the page's synced
            // deletes with the other pages' (one a folder's removal took along isn't marked
            // dirty); and the page's own deletes, synced or not.
            let here_all = (seen.pending.0)
                .max(deleted_synced + here_elsewhere)
                .max(deleted);
            let tripped = deleted > 0 && trips(here_all);
            (tripped || (deleted_here > 0 && every(there_all))).then(|| {
                format!(
                    "{} deletes {deleted} remote and deletes {deleted_here} local files \
                     unconfirmed (limit {min}, {synced_files} synced): {:?}",
                    seen.client, seen.all_ops
                )
            })
        });
    }
}

/// The items of `tree` `filter` leaves out, by their paths (each folder on the way judged, so
/// what is in a folder left out is too); one not connected to the root isn't judged.
fn filtered(tree: &Tree, filter: &Filter) -> Vec<NodeId> {
    tree.iter()
        .filter(|(n, s)| {
            tree.path(*n)
                .is_some_and(|path| !filter.names(path, s.kind == NodeKind::Folder).is_sync())
        })
        .map(|(n, _)| n)
        .collect()
}

/// `tree` with each item's tags, and each file's executable bit, as `os` holds them: what the
/// other side has of what it can't hold doesn't count.
fn held_by(tree: &Tree, os: Os) -> Tree {
    let mut held = tree.clone();
    for (n, s) in tree.iter() {
        let tags = s.tags.held_by(os);
        let content = s.content.map(|c| FileContent {
            executable: executable_on_disk(os, &s.name, c.executable),
            ..c
        });
        held.insert(
            n,
            NodeState {
                tags,
                content,
                ..s.clone()
            },
        );
    }
    held
}

/// Tags as `name:colour`.
pub(crate) fn tag_names(tags: &Tags) -> Vec<String> {
    tags.iter()
        .map(|t| format!("{}:{}", t.name, t.colour))
        .collect()
}

/// `tree` with the executable bit cleared on `nodes`.
fn without_x(mut tree: Tree, nodes: &HashSet<NodeId>) -> Tree {
    for &n in nodes {
        if let Some(mut s) = tree.get(n).cloned()
            && let Some(c) = s.content.as_mut()
        {
            c.executable = false;
            tree.insert(n, s);
        }
    }
    tree
}

/// A tree as a sorted list of `path kind content id`: node ids are part of identity across
/// clients, so two trees only match if the same nodes sit at the same paths.
fn view(tree: &Tree) -> Vec<String> {
    view_with(tree, &HashMap::new())
}

pub(crate) fn view_with(tree: &Tree, blobs: &HashMap<ContentHash, u64>) -> Vec<String> {
    let mut out: Vec<String> = tree
        .iter()
        .map(|(id, s)| {
            let path = tree
                .path(id)
                .map(|p| p.join("/"))
                .unwrap_or_else(|| "<detached>".into());
            let content = s
                .content
                .map(|c| match blobs.get(&c.hash) {
                    Some(b) => format!("blob{b}"),
                    None => c.hash.to_hex()[..8].to_owned(),
                })
                .unwrap_or_default();
            let tags = tag_names(&s.tags);
            let x = if s.content.is_some_and(|c| c.executable) {
                " +x"
            } else {
                ""
            };
            format!(
                "{path} {:?} {content}{x} {} {tags:?}",
                s.kind,
                &id.0.simple().to_string()[24..]
            )
        })
        .collect();
    out.sort();
    out
}

/// `node` and the folders above it in `tree`, going up until a gap (the first missing one
/// included) or a cycle (each once).
fn up_from(tree: &Tree, node: NodeId) -> Vec<NodeId> {
    let mut seen = Vec::new();
    let mut at = node;
    while !seen.contains(&at) {
        seen.push(at);
        match tree.get(at) {
            Some(s) => at = s.parent,
            None => break,
        }
    }
    seen
}

/// `node` and everything below it in `tree`, each once: a tree a refusal left half moved may
/// hold a cycle (which the checks report), and a walk must still end.
/// `node` with all in it stays on its client as it is there: out of what the client shows
/// (`visible`), is to have (`synced`) and had (`base`), each file's bytes kept (`blobs`: the
/// ledger's, and those kept). The nodes set aside.
fn set_aside(
    node: NodeId,
    visible: &mut Tree,
    synced: &mut Tree,
    base: &mut Tree,
    (blobs, kept): (&HashMap<ContentHash, u64>, &mut BTreeSet<u64>),
) -> Vec<NodeId> {
    let mut inside = below(visible, node);
    inside.extend(below(synced, node));
    inside.extend(below(base, node));
    for &n in &inside {
        synced.remove(n);
        base.remove(n);
        let content = visible.remove(n).and_then(|s| s.content);
        if let Some(blob) = content.and_then(|c| blobs.get(&c.hash)) {
            kept.insert(*blob);
        }
    }
    inside
}

/// Whether item `here` changed on its client to other than the drive holds (`there`), against
/// its base (`base`, with the hash its bytes had here then: `local_hash`), as the engine judges
/// what going back to the drive would lose (`loses_here`): made here and not the drive's (a
/// kind, or bytes), another kind than synced, or a file whose bytes changed here to other than
/// the drive's. A move or tags here aren't. `here` is the item's real content: the oracle
/// judges once the clients settled, when every file has been hashed (a lock let go, a write
/// done: [`Sim::quiesce`]), so the engine reads the same (one not hashed yet it takes as
/// unchanged).
fn changed_here(
    here: &NodeState,
    base: Option<&NodeState>,
    local_hash: Option<ContentHash>,
    there: Option<&NodeState>,
) -> bool {
    let drives = there.is_some_and(|r| {
        r.kind == here.kind && (here.content.zip(r.content)).is_none_or(|(l, r)| l.hash == r.hash)
    });
    match base {
        None => true,
        Some(b) if b.kind != here.kind => true,
        Some(b) => match (b.content, here.content) {
            (Some(bc), Some(lc)) => local_hash.unwrap_or(bc.hash) != lc.hash && !drives,
            _ => false,
        },
    }
}

fn below(tree: &Tree, node: NodeId) -> Vec<NodeId> {
    let mut seen = BTreeSet::new();
    let mut stack = vec![node];
    while let Some(n) = stack.pop() {
        if seen.insert(n) {
            stack.extend(tree.children(n));
        }
    }
    seen.into_iter().collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::action::{Action, Event, act};
    use hbsync_types::Tag;

    /// The removal of live `node` from `parent` as a plan sends it, at its version now.
    fn remote_delete(sim: &Sim, node: NodeId, parent: NodeId) -> hbsync_engine::reconcile::Op {
        let remote = sim.server.live[&node].remote;
        hbsync_engine::reconcile::Op::RemoteDelete {
            node,
            parent,
            file_id: remote.file_id,
            expected: remote.version,
        }
    }

    /// A delete here of D, in a cycle with M here (another writer's moves) that the plan moves
    /// out: it expects D alone, never less.
    #[test]
    fn a_delete_in_a_cycle_with_what_moves_out_expects_itself() {
        let (d, m, x) = (NodeId::new(), NodeId::new(), NodeId::new());
        let mut local = Tree::new();
        local.insert(d, NodeState::folder(m, "d"));
        local.insert(m, NodeState::folder(d, "m"));
        local.insert(x, NodeState::folder(m, "x"));
        assert_eq!(delete_expects(&local, d, &HashSet::from([m])), [d]);
        let mut all = vec![d, m, x];
        all.sort();
        assert_eq!(delete_expects(&local, d, &HashSet::new()), all);
        // With K in D too: D and K, M's way round the cycle back to D takes nothing of D's.
        let k = NodeId::new();
        local.insert(k, NodeState::folder(d, "k"));
        let mut both = vec![d, k];
        both.sort();
        assert_eq!(delete_expects(&local, d, &HashSet::from([m])), both);
    }

    /// A restore ends a delete: a tag removed after it counts, and coming back is reported. A
    /// node once deleted stayed exempt from the check for good.
    #[test]
    fn a_tag_removed_after_a_restore_counts() {
        let mut sim = Sim::new(2);
        sim.run(&[
            act(0, Action::CreateFile { parent: 0, name: 0 }),
            act(0, Action::Tag { node: 0, tag: 1 }),
        ]);
        assert!(sim.quiesce(10));
        let file = sim.item(0, "a").expect("the file");
        sim.run(&[act(0, Action::Delete { node: 0 })]);
        assert!(sim.quiesce(10));
        assert!(sim.is_removed(file), "the file is in Recently deleted");
        sim.run(&[act(0, Action::Restore { node: 0 })]);
        assert!(sim.quiesce(10));
        sim.run(&[act(0, Action::Tag { node: 0, tag: 1 })]);
        assert!(sim.quiesce(10));
        sim.check().unwrap_or_else(|e| panic!("{e}"));
        // Back everywhere, as an engine that resurrected it would leave it.
        let work = Tags::new(vec![Tag::new("Work", 0)]);
        sim.server.live.get_mut(&file).expect("live").state.tags = work.clone();
        for client in &mut sim.clients {
            for tree in [&mut client.local, &mut client.base] {
                if let Some(mut s) = tree.get(file).cloned() {
                    s.tags = work.clone();
                    tree.insert(file, s);
                }
            }
        }
        let back = sim
            .check()
            .expect_err("a tag removed after the restore coming back is reported");
        assert!(back.contains("came back"), "{back}");
    }

    /// The tag check catches a synced tag a client removed coming back.
    #[test]
    fn a_removed_tag_that_comes_back_is_reported() {
        let mut sim = Sim::new(2);
        sim.run(&[
            act(0, Action::CreateFile { parent: 0, name: 0 }),
            act(0, Action::Tag { node: 0, tag: 1 }),
        ]);
        assert!(sim.quiesce(10));
        sim.run(&[act(0, Action::Tag { node: 0, tag: 1 })]);
        assert!(sim.quiesce(10));
        sim.check().unwrap_or_else(|e| panic!("{e}"));
        let file = sim.item(0, "a").expect("the file");
        let work = Tags::new(vec![Tag::new("Work", 0)]);
        // Back everywhere, as an engine that resurrected it would leave it: converged, but wrong.
        sim.server.live.get_mut(&file).expect("live").state.tags = work.clone();
        for client in &mut sim.clients {
            for tree in [&mut client.local, &mut client.base] {
                if let Some(mut s) = tree.get(file).cloned() {
                    s.tags = work.clone();
                    tree.insert(file, s);
                }
            }
        }
        let back = sim
            .check()
            .expect_err("a removed tag coming back is reported");
        assert!(back.contains("came back"), "{back}");
    }

    /// The tag check still catches a tag dropped from a node nobody deleted.
    #[test]
    fn a_tag_dropped_from_a_live_node_is_lost() {
        let mut sim = Sim::new(2);
        sim.run(&[
            act(0, Action::CreateFile { parent: 0, name: 0 }),
            act(0, Action::Tag { node: 0, tag: 0 }),
        ]);
        assert!(sim.quiesce(10));
        sim.check().unwrap_or_else(|e| panic!("{e}"));
        let file = sim.item(0, "a").expect("the file");
        // Dropped on the drive and every computer, as an engine that lost it would leave it:
        // converged, but lost.
        sim.server.live.get_mut(&file).expect("live").state.tags = Tags::default();
        for client in &mut sim.clients {
            for tree in [&mut client.local, &mut client.base] {
                if let Some(mut s) = tree.get(file).cloned() {
                    s.tags = Tags::default();
                    tree.insert(file, s);
                }
            }
        }
        let lost = sim.check().expect_err("a dropped tag is reported");
        assert!(lost.contains("lost tag"), "{lost}");
    }

    /// What a stopped delete took along is what happened: the folder's contents as they were
    /// then. A file the phone edited since wasn't taken (it keeps its folders), its untouched
    /// sibling was.
    #[test]
    fn taken_along_is_what_happened() {
        let mut sim = Sim::new(1);
        sim.run(&[act(0, Action::CreateFolder { parent: 0, name: 1 })]);
        let parent = sim.pick(0, sim.item(0, "b").expect("b"), true).expect("b");
        sim.run(&[
            act(0, Action::CreateFile { parent, name: 0 }),
            act(0, Action::CreateFile { parent, name: 3 }),
        ]);
        assert!(sim.quiesce(10));
        let [b, a, c] = ["b", "b/a", "b/c.txt"].map(|p| sim.item(0, p).expect(p));
        let pick = sim.stopped_pick(b).expect("b");
        sim.run(&[act(0, Action::DeleteStopped { pick, done: 0 })]);
        assert_eq!(sim.taken_along(), BTreeSet::from([a, c]));
        // EditTaken picks among the files taken along, in id order: a.
        sim.run(&[act(
            0,
            Action::EditTaken {
                pick: usize::from(a > c),
            },
        )]);
        assert_eq!(sim.taken_along(), BTreeSet::from([c]));
    }

    /// A client's write to a node that waits for a folder no client reads (in a folder a newer
    /// client moved into it, where the client has both as synced) is reported: its move back
    /// to the top, an upload in place, a tag write, another node's move into that folder; one
    /// planned before the move lands unreported, as it would have just before.
    #[test]
    fn a_write_to_what_waits_is_reported() {
        use hbsync_engine::reconcile::Op;
        let ops = |sim: &Sim, file: NodeId, other: NodeId| {
            let n = &sim.server.live[&file];
            let (file_id, expected) = (n.remote.file_id, n.remote.version);
            let update = |parent: NodeId, upload: bool| Op::RemoteUpdate {
                node: file,
                file_id,
                expected,
                parent,
                name: "c.txt".into(),
                upload,
                tags: Tags::default(),
            };
            let o = sim.server.live[&other].remote;
            [
                update(NodeId::ROOT, false),
                update(n.state.parent, true),
                Op::RemoteTags {
                    node: file,
                    file_id,
                    expected,
                    tags: Tags::new(vec![Tag::new("Red", 6)]),
                },
                Op::RemoteUpdate {
                    node: other,
                    file_id: o.file_id,
                    expected: o.version,
                    parent: n.state.parent,
                    name: "b".into(),
                    upload: false,
                    tags: Tags::default(),
                },
            ]
        };
        for (i, planned_after) in [(0, true), (1, true), (2, true), (3, true), (1, false)] {
            let mut sim = Sim::new(2);
            // Folder "LLL…txt" with "c.txt" in it, and "b" at the top; the newer folder "a"
            // holds "a".
            sim.run(&[act(0, Action::CreateFolder { parent: 0, name: 6 })]);
            let folder = sim.local_paths(0).pop().expect("the folder");
            let folder = sim.item(0, &folder).expect("the folder");
            let parent = sim.pick(0, folder, true).expect("the folder");
            let top = sim.pick(0, NodeId::ROOT, true).expect("the top");
            sim.run(&[
                act(0, Action::CreateFile { parent, name: 3 }),
                act(
                    0,
                    Action::CreateFile {
                        parent: top,
                        name: 1,
                    },
                ),
            ]);
            assert!(sim.quiesce(10));
            let file = sim.item_named(1, "c.txt").expect("c.txt");
            let other = sim
                .item(1, "b")
                .unwrap_or_else(|| panic!("{:?}", sim.local_paths(1)));
            sim.run(&[
                act(0, Action::NewerFolder { name: 0 }),
                act(1, Action::Edit { file: 0 }),
            ]);
            let (pick, into) = sim.newer_move_picks(folder, "a").expect("on the drive");
            if !planned_after {
                sim.plan(1);
            }
            sim.run(&[act(0, Action::IntoNewer { pick, folder: into })]);
            if planned_after {
                sim.plan(1);
            }
            let op = ops(&sim, file, other)[i].clone();
            sim.clients[1].plan = [(op, 0)].into();
            assert!(sim.step(1));
            let wrong = sim.check().err().unwrap_or_default();
            assert_eq!(
                wrong.contains("wrote what waits for a folder no client reads"),
                planned_after,
                "{i}: {wrong}"
            );
        }
    }

    /// A download of what waits for a folder no client reads, for a plan that saw it wait, is
    /// reported; one planned before the move lands unreported, and the file waits there.
    #[test]
    fn a_download_of_what_waits_is_reported() {
        for planned_after in [true, false] {
            let mut sim = Sim::new(2);
            sim.run(&[act(0, Action::CreateFile { parent: 0, name: 3 })]);
            sim.run(&[Event::Plan { client: 0 }]);
            while sim.step(0) {}
            let file = sim.item(0, "c.txt").expect("c.txt");
            sim.plan(1);
            let download = sim.clients[1].plan.clone();
            assert_eq!(download.len(), 1, "{download:?}");
            sim.run(&[act(0, Action::NewerFolder { name: 1 })]);
            let (pick, folder) = sim.newer_move_picks(file, "b").expect("on the drive");
            sim.run(&[act(0, Action::IntoNewer { pick, folder })]);
            if planned_after {
                // A plan that saw it wait, wrong: the download of the drive's version now.
                sim.plan(1);
                let now = &sim.server.live[&file];
                let mut download = download;
                if let Some((
                    hbsync_engine::reconcile::Op::LocalDownload { drive: Some(d), .. },
                    _,
                )) = download.front_mut()
                {
                    (d.state, d.at) = (now.state.clone(), now.remote);
                }
                sim.clients[1].plan = download;
            }
            while sim.step(1) {}
            assert!(
                sim.clients[1].local.contains(file),
                "{planned_after}: placed"
            );
            let wrong = sim.check().err().unwrap_or_default();
            assert_eq!(
                wrong.contains("wrote what waits for a folder no client reads"),
                planned_after,
                "{planned_after}: {wrong}"
            );
        }
    }

    /// A node a client removes from the drive though no one deleted it (nor took it along) is
    /// reported, the engine's word on it notwithstanding.
    #[test]
    fn a_removal_no_one_asked_for_is_reported() {
        let mut sim = Sim::new(2);
        sim.run(&[act(0, Action::CreateFile { parent: 0, name: 0 })]);
        assert!(sim.quiesce(10));
        let file = sim.item(1, "a").expect("a");
        let op = remote_delete(&sim, file, NodeId::ROOT);
        sim.execute(1, &op);
        assert!(sim.quiesce(10));
        let wrong = sim.check().expect_err("a removal no one asked for");
        assert!(wrong.contains("no one deleted it"), "{wrong}");
    }

    /// A plan that removes a file from its folder and then the folder is reported: restored,
    /// the folder comes back without it. By the folder the file was in when the plan removed
    /// it, whatever the drive did with it since.
    #[test]
    fn a_folder_removed_after_what_is_in_it_is_reported() {
        let mut sim = Sim::new(1);
        sim.run(&[act(0, Action::CreateFolder { parent: 0, name: 1 })]);
        let folder = sim.item(0, "b").expect("b");
        let parent = sim.pick(0, folder, true).expect("b");
        sim.run(&[act(0, Action::CreateFile { parent, name: 0 })]);
        assert!(sim.quiesce(10));
        let file = sim.item(0, "b/a").expect("b/a");
        // The user deletes b; the plan's removals go wrong way round.
        let node = sim.pick(0, folder, false).expect("b");
        sim.run(&[act(0, Action::Delete { node })]);
        let op = remote_delete(&sim, file, folder);
        sim.execute(0, &op);
        let op = remote_delete(&sim, folder, NodeId::ROOT);
        sim.execute(0, &op);
        assert!(sim.quiesce(10));
        let wrong = sim.check().expect_err("the folder after what was in it");
        assert!(
            wrong.contains("a folder was removed after what is in it"),
            "{wrong}"
        );
    }

    /// A user's delete covers the item as they saw it: an edit made elsewhere since wins, and a
    /// removal of the edited version is reported.
    #[test]
    fn a_users_delete_doesnt_cover_a_later_edit() {
        let mut sim = Sim::new(2);
        sim.run(&[act(0, Action::CreateFile { parent: 0, name: 0 })]);
        assert!(sim.quiesce(10));
        let file = sim.item(0, "a").expect("a");
        sim.run(&[
            act(0, Action::Delete { node: 0 }),
            act(1, Action::Edit { file: 0 }),
            Event::Plan { client: 1 },
            Event::Step { client: 1 },
        ]);
        let op = remote_delete(&sim, file, NodeId::ROOT);
        sim.execute(0, &op);
        let wrong = sim.check().expect_err("the edit was removed");
        assert!(wrong.contains("no one deleted it"), "{wrong}");
    }

    /// The oracle trusts the engine no more than it does now: no path into the engine, nor into
    /// the rest of the crate (the model and `exec` mirror the engine), but these `use` lines.
    #[test]
    fn the_oracle_reaches_no_further_into_the_engine() {
        // Of the engine, `Tree` and its `Violation`s only: what a delete took along, a folder's
        // part of the drive and what a filter leaves out are the oracle's own walks. (What it
        // reads of the model, through `Sim`, is the model's state, and the drive's own judgement:
        // whether it refuses requests and what it judged each (`Faults::refusing`, `judged`, by
        // `drive_refused`); it calls no engine rule through them. `Server` is the type of that
        // state: the oracle names it to hold a member's reading of the drive, which is its own
        // walk, `member_reads`, not the model's `Server::as_shared`.)
        let paths = |source: &str| -> Vec<String> {
            // Up to a test module (`lines` reads a Windows checkout's line ends too).
            source
                .lines()
                .take_while(|l| *l != "mod tests {")
                .map(str::trim)
                .filter(|l| !l.starts_with("//"))
                .filter(|l| {
                    ["hbsync_engine", "crate::", "super::"]
                        .iter()
                        .any(|p| l.contains(p))
                })
                .map(str::to_owned)
                .collect()
        };
        assert_eq!(
            paths(include_str!("tagbook.rs")),
            ["use hbsync_engine::tree::Tree;"],
            "the tag bookkeeping's paths into the engine and the crate"
        );
        assert_eq!(
            paths(include_str!("oracle.rs")),
            [
                "use hbsync_engine::tree::{Tree, Violation};",
                "use crate::Sim;",
                "use crate::model::server::Server;",
                "use crate::tagbook::TagBook;",
            ],
            "the oracle's paths into the engine and the crate"
        );
        let code = include_str!("oracle.rs");
        let code = code.split("mod tests {").next().expect("the oracle");
        assert!(
            !(code.lines()).any(|l| !l.trim().starts_with("//") && l.contains("as_shared")),
            "a member's reading of the drive is the oracle's own"
        );
    }
}
