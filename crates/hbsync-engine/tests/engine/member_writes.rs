//! A member that writes to what another identity shares with it for editing (sync semantics
//! §13, "What may be changed is told per item"): the engine and the executor end to end,
//! against the fake sharer.

use hbsync_remote::contract::Shares;
use hbsync_remote::fake::{FakeRemote, FakeServer};

use super::*;

type Server = Arc<Mutex<FakeServer>>;

/// The owner `a` shares what is named `name` on its drive with the member, for editing.
fn share_to_edit(a: &Client, server: &Server, name: &str) -> R {
    a.remote
        .share_to_edit(common::header_named(server, name).file_id)?;
    server.lock().map_err(|_| "poisoned")?.tick();
    Ok(())
}

/// A member of what `server`'s owner shares, whose folder writes to what is shared with it
/// for editing; with the folder that what it may not send moves out to.
fn writing_member(
    server: &Server,
    name: &str,
) -> Result<(Client, tempfile::TempDir), Box<dyn std::error::Error>> {
    writing_member_with(server, name, |_| ())
}

/// [`writing_member`], its configuration changed by `set`.
fn writing_member_with(
    server: &Server,
    name: &str,
    set: impl Fn(&mut hbsync_engine::EngineConfig) + 'static,
) -> Result<(Client, tempfile::TempDir), Box<dyn std::error::Error>> {
    let out = tempfile::tempdir()?;
    let to = out.path().to_path_buf();
    let remote = FakeRemote::member(server.clone()).writing();
    let client = Client::on(remote, name, move |cfg| {
        cfg.folder.read_only = Some(to.clone());
        cfg.folder.writes = true;
        set(cfg);
    })?;
    Ok((client, out))
}

/// Nothing moved out of the member's folder.
fn nothing_moved_out(out: &tempfile::TempDir) -> R {
    let moved = hbsync_engine::testkit::tree_text_of(out.path());
    assert!(moved.is_empty(), "moved out: {moved:?}");
    Ok(())
}

/// Whether `report` has an operation skipped as stale, for a reason with `words` in it.
fn skipped_stale(report: &hbsync_engine::SyncReport, words: &str) -> bool {
    use hbsync_engine::exec::Skip;
    let stale = |(_, why): &(_, Skip)| matches!(why, Skip::Stale(why) if why.contains(words));
    report.skipped.iter().any(stale)
}

/// An edit and a rename of a file shared for editing reach the sharer's drive and its
/// devices; the file shared for reading beside it stays as it is, the member's edit of it
/// moved out.
#[test]
fn a_members_edit_and_rename_reach_the_sharer() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("to-edit.txt", "one")?;
    a.write("to-read.txt", "two")?;
    a.sync()?;
    share_to_edit(&a, &server, "to-edit.txt")?;
    a.remote
        .share(common::header_named(&server, "to-read.txt").file_id)?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), ["to-edit.txt = one", "to-read.txt = two"]);

    b.write("to-edit.txt", "one, edited by the member")?;
    b.sync()?;
    nothing_moved_out(&out)?;
    a.sync()?;
    assert_eq!(
        a.tree_text(""),
        [
            "to-edit.txt = one, edited by the member",
            "to-read.txt = two"
        ]
    );

    fs::rename(b.root.join("to-edit.txt"), b.root.join("renamed.txt"))?;
    b.sync()?;
    a.sync()?;
    assert_eq!(
        a.tree_text(""),
        [
            "renamed.txt = one, edited by the member",
            "to-read.txt = two"
        ]
    );
    nothing_moved_out(&out)?;

    b.write("to-read.txt", "two, edited by the member")?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.read("to-read.txt")?, b"two");
    assert_eq!(b.read("to-read.txt")?, b"two");
    assert_eq!(
        hbsync_engine::testkit::tree_text_of(out.path()),
        ["to-read.txt = two, edited by the member"]
    );
    Ok(())
}

/// A file shared without its folder is at the member's top: edited and renamed there, it
/// stays in its folder on the sharer's drive. The write sends the folder the drive has it
/// in, never the member's top.
#[test]
fn a_file_at_the_members_top_stays_in_its_folder_on_the_sharers_drive() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/in.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "in.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), ["in.txt = one"]);

    b.write("in.txt", "edited")?;
    let report = b.sync()?;
    // The mirror keeps the drive's folder (the row is shown at the top all the same), and
    // the base is settled where the file is here: nothing is planned again for it.
    assert_eq!(report.ops_done, 1, "{report:?}");
    let node = common::header_named(&server, "in.txt")
        .node()
        .ok_or("node")?;
    let base = b.engine.db().read(|s| s.get_base(node))?.ok_or("base")?;
    assert_eq!(base.state.parent, NodeId::ROOT);
    let row = b.engine.db().read(|s| s.get_mirror(node))?.ok_or("row")?;
    assert_eq!(row.parent, NodeId::ROOT, "shown at the top");
    assert!(!b.engine.db().read(|s| s.is_dirty(node))?);
    a.sync()?;
    assert_eq!(a.tree_text(""), ["d/", "d/in.txt = edited"]);
    assert_eq!(b.tree_text(""), ["in.txt = edited"]);

    // (As the daemon syncs a local change: the picture current, no feed read first.)
    b.announced();
    fs::rename(b.root.join("in.txt"), b.root.join("renamed.txt"))?;
    let report = b.sync_unasked()?;
    // One operation: the base takes the new name with the write's answer (settled against
    // the row as it is shown here, at the top), not by a plan of its own after it.
    assert_eq!(report.ops_done, 1, "{report:?}");
    a.sync()?;
    assert_eq!(a.tree_text(""), ["d/", "d/renamed.txt = edited"]);
    assert_eq!(b.tree_text(""), ["renamed.txt = edited"]);
    nothing_moved_out(&out)?;
    // Settled: another sync finds nothing to do, and the base has the new name, so the
    // sharer's next rename of it comes down (it isn't taken for one to undo).
    let report = b.sync()?;
    assert_eq!(report.ops_done, 0, "{report:?}");
    let base = b.engine.db().read(|s| s.get_base(node))?.ok_or("base")?;
    assert_eq!(
        (base.state.parent, base.state.name.as_str()),
        (NodeId::ROOT, "renamed.txt")
    );
    fs::rename(a.root.join("d/renamed.txt"), a.root.join("d/theirs.txt"))?;
    a.sync()?;
    b.sync()?;
    assert_eq!(b.tree_text(""), ["theirs.txt = edited"]);
    a.sync()?;
    assert_eq!(a.tree_text(""), ["d/", "d/theirs.txt = edited"]);
    nothing_moved_out(&out)?;
    Ok(())
}

/// The sharer turned the share back to reading, and the member hasn't read that yet: its
/// store still says the file may be changed, so its edit is sent, and their server refuses
/// it. The file counts as read-only from there on: the store says so, the sharer's file is
/// as it was, and the edit moves out at the next sync, kept.
#[test]
fn a_write_the_sharer_refuses_makes_the_item_read_only_here() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("to-edit.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "to-edit.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    let file = common::header_named(&server, "to-edit.txt").file_id;
    let may_change = |b: &mut Client| -> Result<bool, Box<dyn std::error::Error>> {
        let row = b.engine.db().read(|s| s.mirror_by_file(file))?;
        Ok(row.ok_or("no row")?.writable)
    };
    assert!(may_change(&mut b)?);

    // Back to reading; the member isn't told: its picture of the drive counts as current
    // (the notifications run), so its next sync reads no feed first.
    b.announced();
    a.remote.share(file)?;
    b.write("to-edit.txt", "the member's edit")?;
    let report = b.sync_unasked()?;
    assert!(
        skipped_stale(&report, "read-only"),
        "no write was refused: {report:?}"
    );
    assert!(
        !may_change(&mut b)?,
        "the store still says it may be changed"
    );
    // Planned again at the next sync, as any write the drive refused for its state: the
    // edit moves out, and the sharer's version comes back.
    b.sync_unasked()?;
    assert_eq!(
        hbsync_engine::testkit::tree_text_of(out.path()),
        ["to-edit.txt = the member's edit"]
    );
    b.sync()?;
    assert_eq!(b.tree_text(""), ["to-edit.txt = one"]);
    a.sync()?;
    assert_eq!(a.tree_text(""), ["to-edit.txt = one"]);
    Ok(())
}

/// The sharer deleted a file for good, and the member hasn't read that yet: its edit is
/// planned, and the write's answer is "deleted" (as the adapter says where the file's header
/// says so, before a send or after their server's word of one, #639; that word's own path
/// is the adapter's to test). The file is known gone for good at once, with no refusal that
/// holds the edit back: the sharer's delete stands (nothing is made again there), and the
/// member's version moves out at the next sync, kept.
#[test]
fn a_members_edit_of_a_file_the_sharer_deleted_for_good_moves_out() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/x.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "x.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), ["d/", "d/x.txt = one"]);

    // Deleted for good; the member isn't told (as in
    // `a_write_the_sharer_refuses_makes_the_item_read_only_here`).
    b.announced();
    let gone = common::deleted_for_good(&server, "x.txt")?;
    b.write("d/x.txt", "the member's edit")?;
    let report = b.sync_unasked()?;
    assert!(
        skipped_stale(&report, "deleted for good") && report.refused.is_empty(),
        "{report:?}"
    );
    assert!(b.engine.db().read(|s| s.file_gone(gone))?);
    assert_eq!(b.read("d/x.txt")?, b"the member's edit", "kept meanwhile");

    b.sync_unasked()?;
    assert_eq!(b.tree_text(""), ["d/"]);
    assert_eq!(
        hbsync_engine::testkit::tree_text_of(out.path()),
        ["x.txt = the member's edit"]
    );
    a.sync()?;
    assert_eq!(a.tree_text(""), ["d/"], "the delete stands");
    Ok(())
}

/// The share still says "edit", and the sharer's server refuses the write all the same (its
/// circle lost the right to write: the share's rows don't tell). No feed row says otherwise,
/// so it is the refusal alone that makes the file read-only here: the store says so, and
/// the edit moves out at the next sync, not sent again.
#[test]
fn a_refusal_the_share_doesnt_tell_of_makes_the_item_read_only_here() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("to-edit.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "to-edit.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    let file = common::header_named(&server, "to-edit.txt").file_id;
    let may_change = |b: &mut Client| -> Result<bool, Box<dyn std::error::Error>> {
        let row = b.engine.db().read(|s| s.mirror_by_file(file))?;
        Ok(row.ok_or("no row")?.writable)
    };
    assert!(may_change(&mut b)?);

    b.remote.faults().their_server_refuses = true;
    b.write("to-edit.txt", "the member's edit")?;
    b.sync()?;
    assert!(
        !may_change(&mut b)?,
        "the store still says it may be changed"
    );
    b.sync()?;
    assert_eq!(
        hbsync_engine::testkit::tree_text_of(out.path()),
        ["to-edit.txt = the member's edit"]
    );
    assert_eq!(b.tree_text(""), ["to-edit.txt = one"]);
    assert!(!may_change(&mut b)?);
    // Not sent again, also once their server would take it: the edit is out of the folder.
    b.remote.faults().their_server_refuses = false;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.tree_text(""), ["to-edit.txt = one"]);
    Ok(())
}

/// What the member makes in a folder shared with it for editing is added to the sharer's
/// drive, a new folder with what is in it, and the member may change it from then on (it is
/// shared as the folder is). What it makes at the top of its folder moves out: the top is
/// no folder of the sharer's drive.
#[test]
fn what_a_member_makes_in_a_folder_shared_for_editing_reaches_the_sharer() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/theirs.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "theirs.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), ["d/", "d/theirs.txt = one"]);

    b.write("d/mine.txt", "made by the member")?;
    b.write("d/New/below.txt", "below")?;
    b.write("at-the-top.txt", "not theirs")?;
    let report = b.sync()?;
    // A file in a folder made in the same run goes up in it: none is refused for want of
    // the folder's row.
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    a.sync()?;
    let both = [
        "d/",
        "d/New/",
        "d/New/below.txt = below",
        "d/mine.txt = made by the member",
        "d/theirs.txt = one",
    ];
    assert_eq!(a.tree_text(""), both);
    assert_eq!(b.tree_text(""), both);
    assert_eq!(
        hbsync_engine::testkit::tree_text_of(out.path()),
        ["at-the-top.txt = not theirs"]
    );

    // Its own now, to change: an edit of what it made goes up.
    b.write("d/mine.txt", "edited")?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.read("d/mine.txt")?, b"edited");
    // And the sharer's change of it comes down.
    a.write("d/New/below.txt", "theirs now")?;
    a.sync()?;
    b.sync()?;
    assert_eq!(b.read("d/New/below.txt")?, b"theirs now");
    Ok(())
}

/// The sharer's `L`, shared for editing, with `L/a` in it shared for reading, and a member
/// whose sync died making `L/a` for the first time: on its disk, the commit lost (never
/// synced here, so no record of it is kept). The sharer, the member, where the member's
/// items move out to, and the sharer's `a` as it is on the drive.
fn a_folder_made_before_a_crash(server: &Server) -> Result<Crashed, Box<dyn std::error::Error>> {
    let mut a = Client::new(server, "a")?;
    fs::create_dir_all(a.root.join("L/a"))?;
    a.sync()?;
    share_to_edit(&a, server, "L")?;
    let (mut b, out) = writing_member(server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), ["L/"]);
    let theirs = common::header_named(server, "a");
    share_to_read(&a, server, "a")?;
    let remote = Box::new(b.remote.clone());
    b.restart_with(remote, |c| {
        c.exec.hooks.crash_at = Some(CrashPoint::AfterPlaced)
    })?;
    assert!(b.sync().is_err(), "it dies once the folder is made");
    assert!(b.root.join("L/a").is_dir());
    b.restart()?;
    Ok((a, b, out, theirs))
}

type Crashed = (Client, Client, tempfile::TempDir, RemoteHeader);

/// The member's folder went up as its own new one, into the folder it may add to: nothing
/// refused or moved out. The sharer's folder was never written: the two stand side by side.
fn the_folder_is_the_members_own(
    server: &Server,
    crashed: Crashed,
    report: hbsync_engine::SyncReport,
) -> R {
    let (mut a, mut b, out, theirs) = crashed;
    assert_eq!(report.ops_done, 1, "one create");
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    nothing_moved_out(&out)?;
    {
        let s = server.lock().map_err(|_| "poisoned")?;
        assert_eq!(s.live_names(), ["L", "a", "a"]);
        assert!(s.live().any(|h| *h == theirs), "the sharer's is as it was");
    }
    a.sync()?;
    assert_eq!(a.tree_text(""), ["L/", "L/a (conflict 1)/", "L/a/"]);
    b.sync()?;
    assert_eq!(b.tree_text(""), ["L/", "L/a (conflict 1)/"]);
    nothing_moved_out(&out)
}

/// The member's sync dies while it makes a folder of the sharer's for the first time, and the
/// sharer withdraws that folder's share before the member syncs again. The folder left on the
/// member's disk is then one it doesn't know, and no node it reads is at its place: it goes
/// up as the member's own new folder (#550).
#[test]
fn a_folder_made_before_a_crash_and_withdrawn_since_goes_up_as_the_members_own() -> R {
    let server = server();
    let mut crashed = a_folder_made_before_a_crash(&server)?;
    crashed.0.remote.withdraw(crashed.3.file_id)?;
    server.lock().map_err(|_| "poisoned")?.tick();
    let report = crashed.1.sync()?;
    the_folder_is_the_members_own(&server, crashed, report)
}

/// As above, but the member's next sync gets as far as adoption before it dies too: the
/// folder on its disk is the sharer's node again, by its place, with no base of it recorded
/// yet (adoption hands the id over in a transaction of its own). The sharer withdraws the
/// folder's share then. The member's next plan sends a new folder under the sharer's node's
/// id, which their server refuses: the folder gets an id of its own for that, and goes up
/// at the next sync (#550: it waited for good).
#[test]
fn a_folder_adopted_and_withdrawn_before_its_base_goes_up_as_the_members_own() -> R {
    let server = server();
    let mut crashed = a_folder_made_before_a_crash(&server)?;
    // The next sync, as far as adoption, and no further.
    let b = &mut crashed.1;
    b.engine.scan_local()?;
    let folder = b.engine.config().folder.clone();
    assert_eq!(hbsync_engine::adopt::adopt(b.engine.db(), &folder)?, 1);
    b.restart()?;
    crashed.0.remote.withdraw(crashed.3.file_id)?;
    server.lock().map_err(|_| "poisoned")?.tick();

    // Refused under the sharer's node's id, once; then up under its own.
    let report = crashed.1.sync()?;
    let left = format!("{:?}", report.skipped);
    assert_eq!(left.matches("Stale(").count(), 1, "{left}");
    assert!(report.refused.is_empty() && report.failed.is_empty());
    let report = crashed.1.sync()?;
    the_folder_is_the_members_own(&server, crashed, report)
}

/// A file edited by both in a folder shared for editing: the sharer's version keeps the
/// file, and the member's becomes a conflict copy beside it, on both sides. A move between
/// two folders shared for editing reaches the sharer.
#[test]
fn a_members_conflict_copy_and_move_reach_the_sharer() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/both.txt", "base")?;
    a.write("d/moved.txt", "m")?;
    a.write("e/keep.txt", "k")?;
    a.sync()?;
    for name in ["d", "e", "both.txt", "moved.txt", "keep.txt"] {
        share_to_edit(&a, &server, name)?;
    }
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    a.write("d/both.txt", "theirs")?;
    a.sync()?;
    b.write("d/both.txt", "mine")?;
    fs::rename(b.root.join("d/moved.txt"), b.root.join("e/moved.txt"))?;
    b.sync()?;
    a.sync()?;
    nothing_moved_out(&out)?;
    let theirs = a.tree_text("");
    assert_eq!(theirs, b.tree_text(""));
    assert!(
        theirs.contains(&"d/both.txt = theirs".to_owned()),
        "{theirs:?}"
    );
    assert!(theirs.contains(&"e/moved.txt = m".to_owned()), "{theirs:?}");
    assert!(
        !theirs.iter().any(|l| l.starts_with("d/moved.txt")),
        "{theirs:?}"
    );
    let copies: Vec<&String> = (theirs.iter())
        .filter(|l| l.starts_with("d/both") && l.ends_with("= mine"))
        .collect();
    assert_eq!(copies.len(), 1, "{theirs:?}");
    Ok(())
}

/// A folder a member moves, between two folders shared for editing, while its sync works in
/// it reaches the sharer as a move ([`moved_while_its_sync_works_in_it`]): taken as deleted
/// here, its delete was undone (the sharer had changed a file in it), and both sides had all
/// of it twice.
#[test]
fn a_folder_a_member_moves_while_its_sync_works_in_it_is_moved_there() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a_folder_to_move(&mut a)?;
    for name in [
        "d", "e", "sub", "in", "f0.txt", "g0.txt", "g1.txt", "keep.txt",
    ] {
        share_to_edit(&a, &server, name)?;
    }
    let (hook, then) = once_after_plan();
    let (mut b, out) = writing_member_with(&server, "b", move |cfg| {
        cfg.after_plan = Some(hook.clone());
    })?;
    b.sync()?;
    assert_eq!(b.tree_text(""), a.tree_text(""));
    let shared = |a: &Client| share_to_edit(a, &server, "new.txt");
    moved_while_its_sync_works_in_it(&mut a, &mut b, &then, shared, walked_twice)?;
    nothing_moved_out(&out)
}

/// The names of what the sharer's drive has in Recently deleted.
fn removed_names(server: &Server) -> Vec<String> {
    let server = server.lock().expect("server");
    let mut names: Vec<String> = (server.removed())
        .filter_map(|h| match &h.body {
            hbsync_remote::RemoteBody::Live { content, .. } => Some(content.name.clone()),
            hbsync_remote::RemoteBody::Deleted => None,
        })
        .collect();
    names.sort();
    names
}

/// A member's delete of what it may change is a removal on the sharer's drive: the item
/// goes to the sharer's Recently deleted (nothing is deleted for good), and off the
/// sharer's devices. A folder goes with all that is in it.
#[test]
fn a_members_delete_goes_to_the_sharers_recently_deleted() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/one.txt", "1")?;
    a.write("d/sub/two.txt", "2")?;
    a.write("d/keep.txt", "k")?;
    a.write("e/three.txt", "3")?;
    a.sync()?;
    for name in [
        "d",
        "sub",
        "one.txt",
        "two.txt",
        "keep.txt",
        "e",
        "three.txt",
    ] {
        share_to_edit(&a, &server, name)?;
    }
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    fs::remove_file(b.root.join("d/one.txt"))?;
    fs::remove_dir_all(b.root.join("d/sub"))?;
    b.sync()?;
    a.sync()?;
    let left = ["d/", "d/keep.txt = k", "e/", "e/three.txt = 3"];
    assert_eq!(a.tree_text(""), left);
    assert_eq!(b.tree_text(""), left);
    assert_eq!(removed_names(&server), ["one.txt", "sub", "two.txt"]);
    nothing_moved_out(&out)?;

    // The sharer restores one: it comes back to the member too.
    let one = common::header_named(&server, "one.txt");
    a.engine.drive().restore(&[one.node().ok_or("node")?])?;
    a.sync()?;
    b.sync()?;
    assert_eq!(b.read("d/one.txt")?, b"1");
    Ok(())
}

/// A file shared without its folder, at the member's top: deleted there, it goes to the
/// sharer's Recently deleted from the folder the sharer has it in, and comes back into that
/// folder when the sharer restores it. (A removal names no folder: it is sent by the file's
/// id and version alone.)
#[test]
fn a_members_delete_at_its_top_removes_the_file_where_the_sharer_has_it() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/in.txt", "one")?;
    a.write("d/other.txt", "two")?;
    a.sync()?;
    share_to_edit(&a, &server, "in.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), ["in.txt = one"]);

    fs::remove_file(b.root.join("in.txt"))?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.tree_text(""), ["d/", "d/other.txt = two"]);
    assert_eq!(removed_names(&server), ["in.txt"]);
    nothing_moved_out(&out)?;
    let node = common::header_named(&server, "in.txt")
        .node()
        .ok_or("node")?;
    a.engine.drive().restore(&[node])?;
    a.sync()?;
    assert_eq!(
        a.tree_text(""),
        ["d/", "d/in.txt = one", "d/other.txt = two"]
    );
    b.sync()?;
    assert_eq!(b.tree_text(""), ["in.txt = one"]);
    Ok(())
}

/// A folder with an item the member may only read: its delete here is undone, whole. The
/// folder comes back with all that was in it, and nothing is removed on the sharer's drive.
#[test]
fn a_members_delete_of_a_folder_it_may_not_empty_is_undone() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/mine-to-change.txt", "1")?;
    a.write("d/to-read.txt", "2")?;
    a.write("other.txt", "o")?;
    a.sync()?;
    for name in ["d", "mine-to-change.txt", "other.txt"] {
        share_to_edit(&a, &server, name)?;
    }
    a.remote
        .share(common::header_named(&server, "to-read.txt").file_id)?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    let all = [
        "d/",
        "d/mine-to-change.txt = 1",
        "d/to-read.txt = 2",
        "other.txt = o",
    ];
    assert_eq!(b.tree_text(""), all);

    fs::remove_dir_all(b.root.join("d"))?;
    b.sync()?;
    assert_eq!(b.tree_text(""), all);
    a.sync()?;
    assert_eq!(a.tree_text(""), all);
    assert!(
        removed_names(&server).is_empty(),
        "{:?}",
        removed_names(&server)
    );
    nothing_moved_out(&out)?;
    Ok(())
}

/// The owner `a`'s folder `Projects` of four files, and `keep.txt` beside it if `beside`,
/// all shared with the member for editing, synced on both.
fn projects_shared(
    beside: bool,
) -> Result<(Server, Client, Client, tempfile::TempDir), Box<dyn std::error::Error>> {
    let server = server();
    let mut a = Client::with_config(&server, "a", |cfg| cfg.guard.min = 2)?;
    for i in 0..4 {
        a.write(&format!("Projects/f{i}.txt"), format!("{i}"))?;
    }
    if beside {
        a.write("keep.txt", "k")?;
    }
    a.sync()?;
    let mut names = vec!["Projects", "f0.txt", "f1.txt", "f2.txt", "f3.txt"];
    names.extend(beside.then_some("keep.txt"));
    for name in names {
        share_to_edit(&a, &server, name)?;
    }
    // (The guard's least count of files lowered to this small folder.)
    let (mut b, out) = writing_member_with(&server, "b", |cfg| cfg.guard.min = 2)?;
    b.sync()?;
    Ok((server, a, b, out))
}

/// A member's delete of most of what it syncs is held by the guard (§7), as on its own
/// drive, and nothing is removed on the sharer's. Put back, the items come down again: no
/// write to the sharer's drive, nothing moved out, nothing held after.
#[test]
fn a_members_held_deletes_are_put_back_without_a_write() -> R {
    let (server, mut a, mut b, out) = projects_shared(true)?;
    fs::remove_dir_all(b.root.join("Projects"))?;
    let report = b.sync()?;
    assert_eq!(report.held.len(), 5, "{report:?}");
    assert!(removed_names(&server).is_empty(), "nothing sent");
    let before = drive_versions(&server);

    let held: Vec<NodeId> = report.held.iter().map(|op| op.node()).collect();
    assert_eq!(b.engine.put_back(&held)?, 5);
    let report = b.sync()?;
    assert!(report.held.is_empty(), "{report:?}");
    assert_eq!(b.read_text("Projects/f0.txt")?, "0");
    assert_eq!(b.read_text("Projects/f3.txt")?, "3");
    assert_eq!(
        drive_versions(&server),
        before,
        "a put back here writes nothing to the sharer's drive"
    );
    assert!(removed_names(&server).is_empty());
    nothing_moved_out(&out)?;
    // Nothing is left to send: the next sync is quiet, and the sharer has all of it.
    let report = b.sync()?;
    assert_eq!(report.ops_done, 0, "{report:?}");
    a.sync()?;
    assert_eq!(a.read_text("Projects/f0.txt")?, "0");
    // Deleted again and confirmed, the removal goes: the put back left no hold behind.
    fs::remove_dir_all(b.root.join("Projects"))?;
    let report = b.sync()?;
    assert_eq!(report.held.len(), 5, "{report:?}");
    b.engine
        .confirm_deletes(report.held.iter().map(|op| op.node()));
    b.sync()?;
    a.sync()?;
    assert_eq!(a.tree_text(""), ["keep.txt = k"]);
    Ok(())
}

/// The sharer's removal of all the member syncs is held on the member (§7). It is the
/// sharer's to put back (a restore on their drive): refused here, and it stays held till
/// confirmed.
#[test]
fn a_removal_the_sharer_made_is_not_put_back_by_a_member() -> R {
    let (server, mut a, mut b, _out) = projects_shared(false)?;
    fs::remove_dir_all(a.root.join("Projects"))?;
    let report = a.sync()?;
    a.engine
        .confirm_deletes(report.held.iter().map(|op| op.node()));
    a.sync()?;
    assert_eq!(removed_names(&server).len(), 5);

    let report = b.sync()?;
    assert!(!report.held.is_empty(), "{report:?}");
    assert_eq!(b.read_text("Projects/f0.txt")?, "0", "held: still here");
    let held: Vec<NodeId> = report.held.iter().map(|op| op.node()).collect();
    match b.engine.put_back(&held) {
        Err(hbsync_engine::EngineError::ReadOnly(_)) => {}
        other => return Err(format!("{other:?}").into()),
    }
    assert_eq!(removed_names(&server).len(), 5, "nothing restored there");
    let report = b.sync()?;
    assert!(!report.held.is_empty(), "still held: {report:?}");
    b.engine
        .confirm_deletes(report.held.iter().map(|op| op.node()));
    b.sync()?;
    assert!(b.tree_text("").is_empty(), "{:?}", b.tree_text(""));
    Ok(())
}

/// A member's write that is on its way to the sharer's server waits alone: the sync goes on,
/// what the sharer changed comes down in it, and the folder isn't stopped. Asked again, the
/// write waits as it is; delivered, it lands once: one edit there, no copy, nothing moved
/// out. (The whole share waited a minute for each such write.)
#[test]
fn a_members_write_on_its_way_waits_alone_and_lands_once() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/mine.txt", "one")?;
    a.write("d/theirs.txt", "one")?;
    a.sync()?;
    for name in ["d", "mine.txt", "theirs.txt"] {
        share_to_edit(&a, &server, name)?;
    }
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    b.remote.faults().on_their_way = true;
    b.write("d/mine.txt", "the member's edit")?;
    a.write("d/theirs.txt", "the sharer's edit")?;
    a.sync()?;
    // One sync (the helper's `sync` is several, till one does nothing). Their server is
    // asked once in it: the rounds after the first leave the write as it is.
    b.engine.scan_local()?;
    let report = b.engine.sync("2026-10-08", true)?;
    assert!(report.rounds > 1, "{} round(s)", report.rounds);
    // The write on its way isn't done, nor are its bytes, however many rounds planned it
    // (#588): the sharer's 17 bytes came down, the member's 17 are still to land.
    let progress = b.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (1, 2));
    assert_eq!((progress.bytes_done, progress.bytes_total), (17, 34));
    let left = format!("{:?}", report.skipped);
    assert_eq!(
        left.matches("to take a change of yours").count(),
        1,
        "{left}"
    );
    assert!(
        report
            .skipped
            .iter()
            .all(|(op, _)| op.node() == report.skipped[0].0.node())
    );
    assert!(report.unfinished);
    assert_eq!(report.not_before, Some(std::time::Duration::from_secs(60)));
    assert_eq!((report.on_their_way, report.pending), (1, 1));
    assert_eq!(b.read("d/theirs.txt")?, b"the sharer's edit");
    a.sync()?;
    assert_eq!(a.read("d/mine.txt")?, b"one", "not there yet");

    // Asked again at the next sync: it waits as it is, nothing sent a second time.
    let report = b.engine.sync("2026-10-08", true)?;
    let left = format!("{:?}", report.skipped);
    assert_eq!(
        left.matches("to take a change of yours").count(),
        1,
        "{left}"
    );
    let delivered = b.remote.deliver();
    assert!(matches!(delivered.as_slice(), [Ok(_)]), "{delivered:?}");
    b.remote.faults().on_their_way = false;
    let report = b.sync()?;
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert!(!report.unfinished);
    a.sync()?;
    let both = [
        "d/",
        "d/mine.txt = the member's edit",
        "d/theirs.txt = the sharer's edit",
    ];
    assert_eq!(a.tree_text(""), both);
    assert_eq!(b.tree_text(""), both);
    nothing_moved_out(&out)
}

/// What is made in a new folder whose own create is on its way waits for it, told so: it
/// isn't refused as going into a folder that is read-only, and nothing moves out. The folder
/// delivered, what is in it goes up at the next sync.
#[test]
fn what_is_in_a_new_folder_on_its_way_waits_for_it() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/theirs.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "theirs.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    b.remote.faults().on_their_way = true;
    b.write("d/New/below.txt", "below")?;
    let report = b.sync()?;
    let left = format!("{:?}", report.skipped);
    assert_eq!(report.skipped.len(), 2, "{left}");
    assert!(left.contains("to take a change of yours"), "{left}");
    assert!(left.contains("its folder is on its way"), "{left}");
    assert!(!left.contains("read-only"), "{left}");
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    nothing_moved_out(&out)?;

    let delivered = b.remote.deliver();
    assert!(matches!(delivered.as_slice(), [Ok(_)]), "{delivered:?}");
    b.remote.faults().on_their_way = false;
    b.sync()?;
    b.sync()?;
    a.sync()?;
    let both = [
        "d/",
        "d/New/",
        "d/New/below.txt = below",
        "d/theirs.txt = one",
    ];
    assert_eq!(a.tree_text(""), both);
    assert_eq!(b.tree_text(""), both);
    nothing_moved_out(&out)
}

/// Their server taking none of the member's writes, the run's other writes are held after
/// the first few that waited: not sent, each to wait for an answer that won't come. All of
/// them go up once it takes them again.
#[test]
fn writes_on_their_way_hold_the_runs_other_writes_after_a_few() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/theirs.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "theirs.txt")?;
    let theirs: Vec<String> = (0..20).map(|n| format!("theirs-{n:02}.txt")).collect();
    for name in &theirs {
        a.write(&format!("d/{name}"), "one")?;
    }
    a.sync()?;
    for name in &theirs {
        share_to_edit(&a, &server, name)?;
    }
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    b.remote.faults().on_their_way = true;
    let made = 24;
    for n in 0..made {
        b.write(&format!("d/new-{n:02}.txt"), "new")?;
    }
    for name in &theirs {
        a.write(&format!("d/{name}"), "the sharer's edit")?;
    }
    a.sync()?;
    // One sync: every write of the member's is left, most of them unsent, and all the
    // sharer changed comes down in it meanwhile.
    b.engine.scan_local()?;
    let report = b.engine.sync("2026-10-08", true)?;
    let left = format!("{:?}", report.skipped);
    let waiting: std::collections::HashSet<_> =
        report.skipped.iter().map(|(op, _)| op.node()).collect();
    assert_eq!(waiting.len(), made, "{left}");
    assert!(left.contains("held: "), "{left}");
    assert_eq!(
        report.on_their_way, made as u64,
        "sent or held, each counts"
    );
    for name in &theirs {
        assert_eq!(
            b.read(&format!("d/{name}"))?,
            b"the sharer's edit",
            "{name}"
        );
    }
    let sent = b.remote.deliver().len();
    assert!((3..made).contains(&sent), "{sent} of {made} were sent");

    b.remote.faults().on_their_way = false;
    b.sync()?;
    b.sync()?;
    a.sync()?;
    let all = made + theirs.len() + 2;
    assert_eq!(a.tree_text("").len(), all, "{:?}", a.tree_text(""));
    assert_eq!(a.tree_text(""), b.tree_text(""));
    nothing_moved_out(&out)
}

/// A member's delete on its way: what was deleted here stays deleted (it isn't fetched
/// again while the removal waits), nothing is in the sharer's Recently deleted yet, and
/// what is in a folder deleted waits with it. Delivered, all of it lands.
#[test]
fn a_members_delete_on_its_way_waits_and_lands() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/one.txt", "1")?;
    a.write("d/sub/two.txt", "2")?;
    a.write("d/keep.txt", "k")?;
    a.sync()?;
    for name in ["d", "sub", "one.txt", "two.txt", "keep.txt"] {
        share_to_edit(&a, &server, name)?;
    }
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    b.remote.faults().on_their_way = true;
    fs::remove_file(b.root.join("d/one.txt"))?;
    fs::remove_dir_all(b.root.join("d/sub"))?;
    let report = b.sync()?;
    assert!(!report.skipped.is_empty());
    assert!(report.refused.is_empty(), "{:?}", report.refused);
    let left = ["d/", "d/keep.txt = k"];
    assert_eq!(b.tree_text(""), left, "deleted here still");
    assert!(removed_names(&server).is_empty());
    a.sync()?;
    assert_eq!(a.tree_text("").len(), 5, "{:?}", a.tree_text(""));

    // The first lands; their server taking writes again, the rest follow.
    let delivered = b.remote.deliver();
    assert!(matches!(delivered.as_slice(), [Ok(_)]), "{delivered:?}");
    b.remote.faults().on_their_way = false;
    b.sync()?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.tree_text(""), left);
    assert_eq!(b.tree_text(""), left);
    assert_eq!(removed_names(&server), ["one.txt", "sub", "two.txt"]);
    nothing_moved_out(&out)
}

/// The member's client started again while its edit is on its way remembers no send: asked
/// again, the edit waits behind the one its server holds, and isn't sent a second time.
/// Landed, it is found on the drive as written: once, no copy of it, nothing moved out.
#[test]
fn an_edit_on_its_way_through_a_restart_lands_once() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/mine.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "mine.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    b.remote.faults().on_their_way = true;
    b.write("d/mine.txt", "the member's edit")?;
    let report = b.sync()?;
    assert!(!report.skipped.is_empty());

    b.remote = b.remote.sharing_token();
    b.restart()?;
    let report = b.sync()?;
    let left = format!("{:?}", report.skipped);
    assert!(left.contains("to take a change of yours"), "{left}");
    let delivered = b.remote.deliver();
    assert!(
        matches!(delivered.as_slice(), [Ok(_)]),
        "sent once: {delivered:?}"
    );

    b.sync()?;
    a.sync()?;
    let both = ["d/", "d/mine.txt = the member's edit"];
    assert_eq!(a.tree_text(""), both);
    assert_eq!(b.tree_text(""), both);
    nothing_moved_out(&out)
}

/// A new file of the member's that went up while its client was away (on its way through a
/// restart: no base of it here), and whose share alone its owner took back before the member
/// heard of it: the member reads none of it, and makes it again, under the id theirs has.
/// Their server refuses that (how, by what became of the file: homebase-api-notes, "A new
/// file under an id theirs has, unread"; a bad request on 2026-11-27, told once and the file
/// left waiting for good, #550). The file gets an id of its own and goes up at the next
/// sync as the member's new file, beside theirs, which is as it was: nothing waits, nothing
/// is sent twice after that.
#[test]
fn a_new_file_made_again_where_its_share_was_taken_back_goes_up_as_a_new_one() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/keep.txt", "k")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "keep.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    b.remote.faults().on_their_way = true;
    b.write("d/new.txt", "made by the member")?;
    b.sync()?;
    b.remote = b.remote.sharing_token();
    b.restart()?;
    assert_eq!(b.remote.deliver().len(), 1);
    let theirs = common::header_named(&server, "new.txt");
    a.remote.withdraw(theirs.file_id)?;
    server.lock().map_err(|_| "poisoned")?.tick();

    b.engine.scan_local()?;
    // Refused, once: the create, a look for theirs, the feed read again.
    let requests = |b: &Client| b.remote.faults().requests;
    let before = requests(&b);
    let report = b.engine.sync("2026-10-08", true)?;
    let left = format!("{:?}", report.skipped);
    assert_eq!(left.matches("Stale(").count(), 1, "{left}");
    assert!(report.refused.is_empty() && report.failed.is_empty());
    assert!(requests(&b) - before <= 3, "{}", requests(&b) - before);
    // Under its own id: the feed's read and the create.
    let before = requests(&b);
    let report = b.engine.sync("2026-10-08", true)?;
    assert_eq!(report.ops_done, 1, "{:?}", report.skipped);
    assert_eq!(requests(&b) - before, 2);
    // And nothing more: the feed's read alone.
    let before = requests(&b);
    let report = b.engine.sync("2026-10-08", true)?;
    assert_eq!((report.ops_done, report.pending), (0, 0));
    assert_eq!(requests(&b) - before, 1);
    nothing_moved_out(&out)?;
    // Both on their drive: theirs as it was, and the member's beside it.
    assert!(
        server
            .lock()
            .map_err(|_| "poisoned")?
            .live()
            .any(|h| *h == theirs),
        "theirs is as it was"
    );
    a.sync()?;
    let both = [
        "d/",
        "d/keep.txt = k",
        "d/new (conflict 1).txt = made by the member",
        "d/new.txt = made by the member",
    ];
    assert_eq!(a.tree_text(""), both);
    b.sync()?;
    assert_eq!(b.tree_text(""), [both[0], both[1], both[2]]);
    nothing_moved_out(&out)
}

/// Their server takes no new file from the member though the share's rows say it adds (its
/// circle lost the right: the rows don't tell). Refused, the file gets an id of its own and
/// goes up once more; refused again, it is refused as any write is, and gets no other id:
/// two sends, then none while the refusal holds. The file stays here.
#[test]
fn a_new_file_their_server_never_takes_is_sent_twice_and_no_more() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/keep.txt", "k")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "keep.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;

    b.remote.faults().their_server_refuses = true;
    b.write("d/new.txt", "the member's")?;
    let node_of = |b: &mut Client| -> Result<_, Box<dyn std::error::Error>> {
        let path = hbsync_platform::RelPath::new("d/new.txt")?;
        Ok(b.engine.db().read(|s| s.local_node_at(&path))?)
    };
    b.engine.scan_local()?;
    let first = node_of(&mut b)?.ok_or("no row")?;
    let report = b.sync()?;
    let left = format!("{:?}", report.skipped);
    assert_eq!(left.matches("Stale(").count(), 1, "{left}");
    let own = node_of(&mut b)?.ok_or("no row")?;
    assert_ne!(own, first, "an id of its own");
    // Again, under that id: refused as any write is, the id kept.
    let report = b.sync()?;
    let left = format!("{:?}", report.skipped);
    assert_eq!(left.matches("Refused(").count(), 1, "{left}");
    assert_eq!(node_of(&mut b)?, Some(own));
    // And not sent while the refusal holds: the feed's read alone.
    let before = b.remote.faults().requests;
    let report = b.sync()?;
    assert_eq!(b.remote.faults().requests - before, 1);
    assert_eq!(report.refused.len(), 1, "{:?}", report.refused);
    assert_eq!(node_of(&mut b)?, Some(own));
    assert_eq!(b.read("d/new.txt")?, b"the member's");
    nothing_moved_out(&out)
}

/// The owner `a` shares what is named `name` on its drive with the member, for reading.
fn share_to_read(a: &Client, server: &Server, name: &str) -> R {
    a.remote.share(common::header_named(server, name).file_id)?;
    server.lock().map_err(|_| "poisoned")?.tick();
    Ok(())
}

/// Whether the member's file at `rel` is read-only on disk.
fn read_only_here(b: &Client, rel: &str) -> bool {
    hbsync_platform::ops::is_read_only(&b.root.join(rel))
}

/// In a folder that writes to what is shared with it, a file this identity may change is
/// writable on disk (its save goes up); one shared for reading is read-only, as every file
/// of a folder that doesn't write (a save over it would only move out). The bit follows the
/// share: turned to editing, the file is made writable, and back.
#[test]
fn a_file_that_may_be_changed_is_writable_on_disk() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/edit.txt", "one")?;
    a.write("d/read.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "edit.txt")?;
    share_to_read(&a, &server, "read.txt")?;
    let (mut b, out) = writing_member(&server, "b")?;
    b.sync()?;
    assert!(!read_only_here(&b, "d/edit.txt"));
    assert!(read_only_here(&b, "d/read.txt"));

    // The shares turned round: the files as they are, their versions too.
    share_to_edit(&a, &server, "read.txt")?;
    share_to_read(&a, &server, "edit.txt")?;
    b.sync()?;
    assert!(read_only_here(&b, "d/edit.txt"));
    assert!(!read_only_here(&b, "d/read.txt"));

    // And a save of the one that may be changed now goes up, with no bit to clear first.
    fs::write(b.root.join("d/read.txt"), "the member's")?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.read("d/read.txt")?, b"the member's");
    nothing_moved_out(&out)
}

/// A folder that doesn't write keeps every file read-only, whatever its share says. Writing
/// from then on (the app was given the permission to send to other identities), the files
/// this identity may change are made writable at its first sync, the others left; and back,
/// where it no longer writes.
#[test]
fn the_folder_writing_or_not_puts_the_files_that_may_be_changed_right() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/edit.txt", "one")?;
    a.write("d/read.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "edit.txt")?;
    share_to_read(&a, &server, "read.txt")?;
    let out = tempfile::tempdir()?;
    let to = out.path().to_path_buf();
    let reading = FakeRemote::member(server.clone());
    let mut b = Client::on(reading.clone(), "b", move |cfg| {
        cfg.folder.read_only = Some(to.clone());
    })?;
    b.sync()?;
    assert!(read_only_here(&b, "d/edit.txt") && read_only_here(&b, "d/read.txt"));
    // In a folder that doesn't write, a file shared for reading is left as it is on disk
    // (one there from before files were placed read-only, say), planned again or not.
    let read = common::header_named(&server, "read.txt")
        .node()
        .ok_or("node")?;
    hbsync_platform::ops::set_read_only(&b.root.join("d/read.txt"), false)?;
    b.engine.db().write(|s| s.folder().mark_dirty(read))?;
    b.sync()?;
    assert!(!read_only_here(&b, "d/read.txt"));
    hbsync_platform::ops::set_read_only(&b.root.join("d/read.txt"), true)?;

    b.restart_with(Box::new(reading.clone().writing()), |cfg| {
        cfg.folder.writes = true;
    })?;
    b.sync()?;
    assert!(!read_only_here(&b, "d/edit.txt"));
    assert!(read_only_here(&b, "d/read.txt"));
    // The file's row is the file as it is now, its change time too: the next scan doesn't
    // read and hash it again for the bit.
    let node = common::header_named(&server, "edit.txt")
        .node()
        .ok_or("node")?;
    let row = b
        .engine
        .db()
        .read(|s| s.local_by_node(node))?
        .ok_or("row")?;
    let now = hbsync_platform::stat(&b.root.join("d/edit.txt"))?.fingerprint();
    assert_eq!(row.fingerprint, now);
    // Started again as it is: nothing to put right, and nothing planned for it.
    b.restart_with(Box::new(reading.clone().writing()), |cfg| {
        cfg.folder.writes = true;
    })?;
    let report = b.engine.sync("2026-10-08", true)?;
    assert_eq!(report.rounds, 0, "{report:?}");
    assert!(!read_only_here(&b, "d/edit.txt"));

    b.restart_with(Box::new(reading), |_| {})?;
    b.sync()?;
    assert!(read_only_here(&b, "d/edit.txt") && read_only_here(&b, "d/read.txt"));
    nothing_moved_out(&out)
}

/// Such a file is placed writable, not placed read-only and put right afterwards: in a sync
/// of one round, which plans nothing after the download.
#[test]
fn a_file_that_may_be_changed_is_placed_writable() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/edit.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_edit(&a, &server, "edit.txt")?;
    let out = tempfile::tempdir()?;
    let to = out.path().to_path_buf();
    let remote = FakeRemote::member(server.clone()).writing();
    let mut b = Client::on(remote, "b", move |cfg| {
        cfg.folder.read_only = Some(to.clone());
        cfg.folder.writes = true;
        cfg.max_rounds = 1;
    })?;
    let report = b.engine.sync("2026-10-08", true)?;
    assert_eq!(report.rounds, 1);
    assert_eq!(b.read("d/edit.txt")?, b"one");
    assert!(!read_only_here(&b, "d/edit.txt"));
    Ok(())
}

/// A file changed since it was last scanned, in a way that keeps its size and its time (here
/// its change time alone moved: a tag written, say), whose bit is then put right: the file's
/// row isn't written again with what the file holds now. The scan reads the file for the
/// change; with the new change time under the old row it never would.
#[test]
fn the_bit_put_right_hides_no_change_made_since_the_scan() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/edit.txt", "one")?;
    a.sync()?;
    share_to_edit(&a, &server, "d")?;
    share_to_read(&a, &server, "edit.txt")?;
    let (mut b, _out) = writing_member(&server, "b")?;
    b.sync()?;
    assert!(read_only_here(&b, "d/edit.txt"));
    let node = common::header_named(&server, "edit.txt")
        .node()
        .ok_or("node")?;
    let scanned = b
        .engine
        .db()
        .read(|s| s.local_by_node(node))?
        .ok_or("row")?;

    // Its share turned to editing, and the file touched meanwhile (its change time moves:
    // made read-only again, as it was), neither scanned yet.
    share_to_edit(&a, &server, "edit.txt")?;
    let at = b.root.join("d/edit.txt");
    std::thread::sleep(std::time::Duration::from_millis(20));
    hbsync_platform::ops::set_read_only(&at, false)?;
    hbsync_platform::ops::set_read_only(&at, true)?;
    let touched = hbsync_platform::stat(&at)?.fingerprint();
    if touched == scanned.fingerprint {
        // (A file system that keeps no change time: nothing to tell apart.)
        return Ok(());
    }
    b.engine.sync("2026-10-08", true)?;
    assert!(!read_only_here(&b, "d/edit.txt"));
    let row = b
        .engine
        .db()
        .read(|s| s.local_by_node(node))?
        .ok_or("row")?;
    assert_eq!(row.fingerprint, scanned.fingerprint, "left to the scan");
    Ok(())
}

/// A share that isn't written to says, with each sync's report, whether anything in it is
/// shared for editing (what the product asks its owner's approval by): not while all of it
/// is shared for reading, from the sync that learns of the first item shared for editing,
/// and not once the folder writes.
#[test]
fn a_share_not_written_to_tells_what_could_be_changed() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("d/one.txt", "one")?;
    a.sync()?;
    share_to_read(&a, &server, "d")?;
    share_to_read(&a, &server, "one.txt")?;
    let out = tempfile::tempdir()?;
    let to = out.path().to_path_buf();
    let reading = FakeRemote::member(server.clone());
    let mut b = Client::on(reading.clone(), "b", move |cfg| {
        cfg.folder.read_only = Some(to.clone());
    })?;
    assert!(!b.engine.sync("2026-10-08", true)?.editable);
    // (A sync with nothing to do says what the last one found.)
    assert!(!b.engine.sync("2026-10-08", true)?.editable);

    share_to_edit(&a, &server, "one.txt")?;
    assert!(b.engine.sync("2026-10-08", true)?.editable);
    assert!(b.engine.sync("2026-10-08", true)?.editable);
    // Shared for reading again: nothing could be changed any more, and for editing once
    // more: it could.
    share_to_read(&a, &server, "one.txt")?;
    assert!(!b.engine.sync("2026-10-08", true)?.editable);
    share_to_edit(&a, &server, "one.txt")?;
    assert!(b.engine.sync("2026-10-08", true)?.editable);

    // The folder writes: nothing to ask for.
    b.restart_with(Box::new(reading.writing()), |cfg| {
        cfg.folder.writes = true;
    })?;
    assert!(!b.engine.sync("2026-10-08", true)?.editable);
    Ok(())
}
