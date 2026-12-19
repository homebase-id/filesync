//! Syncing between devices: transfers, conflicts, names, parking, adoption and start-up.

use super::*;

#[test]
fn upload_then_download() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("Docs/report.txt", "quarterly")?;
    a.write("Docs/deep/nested.bin", "bytes")?;
    a.write("top.txt", "top")?;
    let report = a.sync()?;
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(server.lock().map_err(|_| "poisoned")?.live().count(), 5);
    // A second sync has nothing to do.
    assert!(a.engine.sync_once("2026-10-08")?.is_idle());

    b.sync()?;
    assert_eq!(b.tree_text(""), a.tree_text(""));
    assert_eq!(b.read_text("Docs/deep/nested.bin")?, "bytes");
    Ok(())
}

/// A file's updates carry its token (on Homebase: one request, no header read first), from the
/// write that made it or from the feed, whether this device or another wrote it; the fake
/// refuses another file's token.
#[test]
fn updates_carry_the_files_token() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("x/one.txt", "1")?;
    a.write("x/two.txt", "2")?;
    a.write("three.txt", "3")?;
    a.sync()?;
    b.sync()?;
    a.remote.faults().updates_without_token = 0;
    b.remote.faults().updates_without_token = 0;

    fs::rename(a.root.join("three.txt"), a.root.join("four.txt"))?;
    a.write("x/one.txt", "1 edited")?;
    a.sync()?;
    b.sync()?;
    fs::remove_dir_all(b.root.join("x"))?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    assert_eq!(b.read_text("four.txt")?, "3");
    assert!(b.read_text("x/one.txt").is_err());
    assert_eq!(a.remote.faults().updates_without_token, 0);
    assert_eq!(b.remote.faults().updates_without_token, 0);
    Ok(())
}

#[test]
fn edits_moves_and_deletes_propagate() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("x/one.txt", "1")?;
    a.write("x/two.txt", "2")?;
    a.write("y/three.txt", "3")?;
    a.sync()?;
    b.sync()?;

    a.write("x/one.txt", "1 edited")?;
    fs::rename(a.root.join("x/two.txt"), a.root.join("y/two-moved.txt"))?;
    fs::remove_dir_all(b.root.join("y"))?; // b deletes y (and three.txt) concurrently
    a.sync()?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    // two-moved.txt went into y, which b deleted: the live file kept y alive (edit/move wins).
    assert_eq!(b.read_text("y/two-moved.txt")?, "2");
    assert_eq!(b.read_text("x/one.txt")?, "1 edited");
    assert!(
        b.read_text("y/three.txt").is_err(),
        "the untouched file stays deleted"
    );
    // b's delete of three.txt went to Recently deleted on the drive, not into the void.
    let removed: Vec<_> = server
        .lock()
        .map_err(|_| "poisoned")?
        .removed()
        .filter_map(|h| h.removed_at().map(|at| (h.node(), at)))
        .collect();
    assert_eq!(removed.len(), 1, "{removed:?}");
    // And here, the local copy was deleted outright: nothing is kept (sync semantics §7).
    assert!(nothing_kept(&a), "kept");
    Ok(())
}

#[test]
fn concurrent_edits_keep_both_versions() -> R {
    let server = server();
    let mut a = Client::new(&server, "laptop")?;
    let mut b = Client::new(&server, "desktop")?;
    a.write("notes.txt", "base")?;
    a.sync()?;
    b.sync()?;
    a.write("notes.txt", "from laptop")?;
    b.write("notes.txt", "from desktop!")?;
    a.sync()?;
    let report = b.sync()?;
    assert!(!report.conflicts.is_empty());
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    let tree = b.tree_text("");
    assert!(
        tree.contains(&"notes.txt = from laptop".to_owned()),
        "{tree:?}"
    );
    assert!(
        tree.contains(&"notes (conflict desktop 2026-10-08).txt = from desktop!".to_owned()),
        "{tree:?}"
    );
    Ok(())
}

/// A sync that makes a conflict copy and is then refused keeps what it did for the telling:
/// the conflict is told although the sync failed.
#[test]
fn a_conflict_made_before_a_refusal_is_still_told() -> R {
    let server = server();
    let mut a = Client::new(&server, "laptop")?;
    let mut b = Client::new(&server, "desktop")?;
    a.write("notes.txt", "base")?;
    a.sync()?;
    b.sync()?;
    a.write("notes.txt", "from laptop")?;
    b.write("notes.txt", "from desktop!")?;
    a.sync()?;
    b.remote.faults().deny_writes = true;
    assert!(b.sync().is_err(), "refused");
    let partial = b
        .engine
        .take_unreported()
        .ok_or("what the sync did is kept")?;
    assert_eq!(partial.conflicts.len(), 1, "{partial:?}");
    assert!(b.engine.take_unreported().is_none(), "taken once");
    Ok(())
}

/// A change in a folder is planned from the few rows that may clash with its names; a clash
/// is then judged against the whole folder: the numbered name taken already is skipped. (The
/// test kit checks every plan against one made from whole folders.)
#[test]
fn a_clash_in_a_large_folder_takes_a_name_free_in_all_of_it() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    for i in 0..40 {
        a.write(&format!("big/f{i:02}.txt"), format!("{i}"))?;
    }
    a.write("big/x (conflict 1).txt", "taken")?;
    a.write("big/X.md", "other extension")?;
    a.sync()?;
    b.sync()?;
    a.write("big/X.txt", "from a")?;
    b.write("big/x.txt", "from b")?;
    a.sync()?;
    let report = b.sync()?;
    assert_eq!(report.conflicts.len(), 1, "{report:?}");
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    let tree = b.tree_text("big");
    assert!(
        tree.contains(&"x (conflict 1).txt = taken".to_owned()),
        "{tree:?}"
    );
    let kept = tree
        .iter()
        .filter(|e| e.ends_with("= from a") || e.ends_with("= from b"));
    let mut names: Vec<&str> = kept.map(|e| e.split(" = ").next().unwrap_or("")).collect();
    names.sort_by_key(|n| n.to_lowercase());
    assert_eq!(names.len(), 2, "{tree:?}");
    assert!(
        names[0].eq_ignore_ascii_case("x (conflict 2).txt"),
        "{tree:?}"
    );
    assert!(names[1].eq_ignore_ascii_case("x.txt"), "{tree:?}");
    Ok(())
}

/// Downloads are put in place only once their bytes are durable, together: a group whose
/// barrier fails places none of them, and they come in a later try.
#[test]
fn downloads_wait_for_their_bytes_to_be_durable() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let (mut b, faults) = Client::with_faults(&server, "b", |_| {})?;
    for i in 0..20 {
        a.write(&format!("d/f{i}"), format!("{i}"))?;
    }
    a.sync()?;
    faults.fail(FailPoint::Barrier, usize::MAX);
    b.sync()?;
    assert!(
        b.entries("d").is_empty(),
        "nothing placed: {:?}",
        b.entries("d")
    );
    faults.fail(FailPoint::Barrier, 1);
    b.sync()?;
    assert_eq!(b.tree_text(""), a.tree_text(""));
    Ok(())
}

#[test]
fn name_swap_uses_a_parked_name() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("left", "L")?;
    a.write("right", "R")?;
    a.sync()?;
    b.sync()?;
    // a swaps the two names.
    fs::rename(a.root.join("left"), a.root.join("tmp"))?;
    fs::rename(a.root.join("right"), a.root.join("left"))?;
    fs::rename(a.root.join("tmp"), a.root.join("right"))?;
    a.sync()?;
    b.sync()?;
    assert_eq!(b.read_text("left")?, "R");
    assert_eq!(b.read_text("right")?, "L");
    assert_eq!(a.tree_text(""), b.tree_text(""));
    Ok(())
}

/// A file that takes the name of the folder it was in, the folder deleted, before another
/// device hears of either: there the folder, which holds the name and the file, is parked for
/// it and deleted once the file is out, in one go. Edited too (`edit`), the file's new version
/// is put there, the old one leaving the parked folder.
fn a_file_takes_the_name_of_the_folder_it_was_in(edit: bool) -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("Box/note", "one")?;
    a.sync()?;
    b.sync()?;
    fs::rename(a.root.join("Box/note"), a.root.join("tmp"))?;
    fs::remove_dir(a.root.join("Box"))?;
    fs::rename(a.root.join("tmp"), a.root.join("Box"))?;
    a.sync()?;
    if edit {
        a.write("Box", "two")?;
        a.sync()?;
    }
    let report = b.sync()?;
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(report.skipped.is_empty(), "{report:?}");
    assert_eq!(report.ops_done, 2, "{report:?}");
    // The folder is told by its name, not the one it was parked under.
    let told: Vec<_> = report.synced.iter().map(|s| s.path.as_str()).collect();
    assert_eq!(told, ["Box", "Box"], "{report:?}");
    let text = if edit { "two" } else { "one" };
    assert_eq!(b.tree_text(""), [format!("Box = {text}")]);
    assert_eq!(a.tree_text(""), b.tree_text(""));
    Ok(())
}

#[test]
fn a_moved_file_takes_the_name_of_the_folder_it_was_in() -> R {
    a_file_takes_the_name_of_the_folder_it_was_in(false)
}

/// The download waits in the executor's batch when the folder's delete comes up: that is
/// still to run then, so the folder is one that leaves.
#[test]
fn an_edited_file_takes_the_name_of_the_folder_it_was_in() -> R {
    a_file_takes_the_name_of_the_folder_it_was_in(true)
}

/// Another edited file left the folder too: its download runs beside the one that parks the
/// folder, and where that one is first, is planned again in the same sync (its old version
/// moved with the folder under it meanwhile).
#[test]
fn two_edited_files_leave_a_folder_and_one_takes_its_name() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("Box/note", "one")?;
    a.write("Box/other", "uno")?;
    a.sync()?;
    b.sync()?;
    fs::rename(a.root.join("Box/note"), a.root.join("tmp"))?;
    fs::rename(a.root.join("Box/other"), a.root.join("c"))?;
    fs::remove_dir(a.root.join("Box"))?;
    fs::rename(a.root.join("tmp"), a.root.join("Box"))?;
    a.sync()?;
    a.write("Box", "two")?;
    a.write("c", "dos")?;
    a.sync()?;
    let report = b.sync()?;
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(b.tree_text(""), ["Box = two", "c = dos"]);
    assert_eq!(a.tree_text(""), b.tree_text(""));
    assert_eq!(b.sync()?.ops_done, 0);
    Ok(())
}

#[test]
fn first_run_adopts_an_existing_copy_without_downloading() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    for (path, data) in [
        ("Photos/2024/img1.jpg", "jpeg1"),
        ("Photos/2024/img2.jpg", "jpeg2"),
        ("notes.md", "# notes"),
    ] {
        a.write(path, data)?;
    }
    a.sync()?;

    // b starts with the same files already on disk (restored from a backup, say).
    let mut b = Client::new(&server, "b")?;
    for (path, data) in [
        ("Photos/2024/img1.jpg", "jpeg1"),
        ("Photos/2024/img2.jpg", "jpeg2"),
        ("notes.md", "# notes"),
    ] {
        b.write(path, data)?;
    }
    let report = b.sync()?;
    assert_eq!(b.remote.faults().served, 0, "nothing was downloaded");
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_eq!(b.tree_text(""), a.tree_text(""));
    assert_eq!(
        server.lock().map_err(|_| "poisoned")?.live().count(),
        5,
        "no duplicates were uploaded"
    );
    Ok(())
}

#[test]
fn a_differing_copy_keeps_both_versions() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("doc.txt", "remote version")?;
    a.sync()?;
    let mut b = Client::new(&server, "b")?;
    b.write("doc.txt", "local version")?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    let contents: Vec<String> = b
        .tree_text("")
        .into_iter()
        .map(|e| e.split(" = ").nth(1).unwrap_or_default().to_owned())
        .collect();
    assert!(
        contents.contains(&"remote version".to_owned())
            && contents.contains(&"local version".to_owned()),
        "{:?}",
        b.tree_text("")
    );
    Ok(())
}

/// What the feed tells of this device's own writes is no change of the drive's: a sync's
/// count of remote changes leaves them out (#590: a first upload with no other device
/// writing told 92, 121 and 1,458 of them).
#[test]
fn own_writes_coming_back_are_no_remote_changes() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    for i in 0..3 {
        a.write(&format!("d/f{i}.txt"), "mine")?;
    }
    a.engine.scan_local()?;
    let sent = a.engine.sync("2026-12-19", true)?;
    assert_eq!(sent.ops_done, 4, "{sent:?}");
    // The feed has all four now; none is news to the device that wrote them.
    let again = a.engine.sync("2026-12-19", true)?;
    assert!(again.feed.pages > 0, "{:?}", again.feed);
    assert_eq!((again.feed.live, again.feed.deleted), (0, 0));
    // Another device's write is.
    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    b.write("d/theirs.txt", "theirs")?;
    fs::remove_file(b.root.join("d/f0.txt"))?;
    b.sync()?;
    let news = a.engine.sync("2026-12-19", true)?;
    assert_eq!(
        (news.feed.live, news.feed.deleted),
        (1, 1),
        "{:?}",
        news.feed
    );
    // And this device's own removal, coming back, isn't.
    fs::remove_file(a.root.join("d/f1.txt"))?;
    a.engine.scan_local()?;
    let removed = a.engine.sync("2026-12-19", true)?;
    assert_eq!(removed.ops_done, 1, "{removed:?}");
    let again = a.engine.sync("2026-12-19", true)?;
    assert!(again.feed.pages > 0, "{:?}", again.feed);
    assert_eq!((again.feed.live, again.feed.deleted), (0, 0));
    Ok(())
}

#[test]
fn start_up_catches_up_both_sides_in_parallel() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("from-a/one.txt", "1")?;
    a.sync()?;
    let mut b = Client::new(&server, "b")?;
    b.write("from-b/two.txt", "2")?;
    let opts = b.engine.scan_options().clone();
    let mut observer = hbsync_local::LocalObserver::start(&b.root, opts);
    let report = b.engine.start_up(&mut observer, "2026-10-08")?;
    assert!(report.sync.feed.live >= 2, "{:?}", report.sync.feed);
    assert_eq!(report.local.report.added, 2);
    b.sync()?;
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    assert_eq!(a.read_text("from-b/two.txt")?, "2");
    Ok(())
}

#[test]
fn crossing_moves_park_the_occupant_in_one_pass() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("a", "A")?;
    a.write("b", "B")?;
    a.write("sub/keep", "k")?;
    a.sync()?;
    b.sync()?;
    // On a: b moves into sub, then a takes the name b. On client b, the move of a lands on a
    // name still held by b, which is about to leave: b gets parked first.
    // Two separate syncs on a, so both are moves (in one pass, a name taken over at the same
    // path counts as an edit of the node that was there).
    fs::rename(a.root.join("b"), a.root.join("sub/b"))?;
    a.sync()?;
    fs::rename(a.root.join("a"), a.root.join("b"))?;
    a.sync()?;
    // File-system clocks are coarse: let ctime move past b's recorded fingerprints.
    std::thread::sleep(std::time::Duration::from_millis(50));
    b.engine.scan_local()?;
    let pass = b.engine.sync_once("2026-10-08")?;
    assert!(
        pass.skipped.is_empty(),
        "the parked file's own move must not trip on its ctime: {:?}",
        pass.skipped
    );
    assert_eq!(b.read_text("b")?, "A");
    assert_eq!(b.read_text("sub/b")?, "B");
    assert_eq!(a.tree_text(""), b.tree_text(""));
    Ok(())
}

#[test]
fn case_only_rename_converges() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("report.pdf", "r")?;
    a.write("photos/p.jpg", "p")?;
    a.sync()?;
    b.sync()?;
    fs::rename(a.root.join("report.pdf"), a.root.join("Report.pdf"))?;
    fs::rename(a.root.join("photos"), a.root.join("Photos"))?;
    a.sync()?;
    let report = b.sync()?;
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(
        b.tree_text(""),
        ["Photos/", "Photos/p.jpg = p", "Report.pdf = r"]
    );
    assert_eq!(a.tree_text(""), b.tree_text(""));
    Ok(())
}

#[test]
fn new_folder_differing_only_in_case_from_a_leaving_one() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("photos/old.jpg", "old")?;
    a.sync()?;
    b.sync()?;
    // a renames photos away and creates a new Photos, in separate syncs.
    fs::rename(a.root.join("photos"), a.root.join("archive"))?;
    a.sync()?;
    a.write("Photos/new.jpg", "new")?;
    a.sync()?;
    let report = b.sync()?;
    assert!(report.failed.is_empty(), "{:?}", report.failed);
    assert_eq!(
        b.tree_text(""),
        [
            "Photos/",
            "Photos/new.jpg = new",
            "archive/",
            "archive/old.jpg = old"
        ]
    );
    assert_eq!(a.tree_text(""), b.tree_text(""));
    Ok(())
}

#[test]
fn a_second_conflict_with_the_same_bytes_gets_its_own_copy() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("f.txt", "base")?;
    a.sync()?;
    b.sync()?;
    for remote_edit in ["a1", "a2"] {
        a.write("f.txt", remote_edit)?;
        a.sync()?;
        b.write("f.txt", "same local bytes")?;
        let report = b.sync()?;
        assert!(
            report.failed.is_empty() && report.skipped.is_empty(),
            "{report:?}"
        );
        a.sync()?;
    }
    assert_eq!(a.tree_text(""), b.tree_text(""));
    let copies = b
        .tree_text("")
        .iter()
        .filter(|e| e.ends_with("= same local bytes"))
        .count();
    assert_eq!(copies, 2, "{:?}", b.tree_text(""));
    assert_eq!(b.read_text("f.txt")?, "a2");
    Ok(())
}

/// Two computers with the same bytes against the drive's other version each make their own
/// conflict copy, under its own id: two copies, both named, nothing lost, and quiet after a
/// few rounds. (They shared one id: the second made its copy under the first's, with the
/// drive's node as its state, and could name it "".)
#[test]
fn two_computers_with_the_same_conflict_make_their_own_copies() -> R {
    let server = server();
    let mut phone = Client::new(&server, "phone")?;
    let mut laptop = Client::new(&server, "laptop")?;
    let mut desk = Client::new(&server, "desk")?;
    phone.write("report.txt", "base")?;
    phone.sync()?;
    laptop.sync()?;
    desk.sync()?;
    phone.write("report.txt", "theirs")?;
    phone.sync()?;
    laptop.write("report.txt", "mine")?;
    desk.write("report.txt", "mine")?;
    laptop.sync()?;
    desk.sync()?;
    let mut quiet = false;
    for _ in 0..6 {
        let done = phone.sync()?.ops_done + laptop.sync()?.ops_done + desk.sync()?.ops_done;
        if done == 0 {
            quiet = true;
            break;
        }
    }
    assert!(quiet, "still syncing after 6 rounds");
    let tree = desk.tree_text("");
    assert_eq!(
        tree,
        [
            "report (conflict desk 2026-10-08).txt = mine",
            "report (conflict laptop 2026-10-08).txt = mine",
            "report.txt = theirs",
        ]
    );
    assert_eq!(laptop.tree_text(""), tree);
    assert_eq!(phone.tree_text(""), tree);
    let server = server.lock().map_err(|_| "poisoned")?;
    assert_eq!(server.live().count(), 3);
    assert!(
        server.live_names().iter().all(|n| !n.is_empty()),
        "{:?}",
        server.live_names()
    );
    Ok(())
}

/// A conflict copy's download, planned with it, settles in its own run against the version it
/// acted on (the node's base is wanted, §5): the fork, the download and the copy's upload,
/// nothing after.
#[test]
fn a_conflict_copy_s_download_settles_in_its_run() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    conflicted(&mut a, &mut b, "f.txt")?;
    let report = b.sync()?;
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(report.ops_done, 3, "{report:?}");
    assert_eq!(b.read_text("f.txt")?, "theirs");
    Ok(())
}

/// A node whose item went into a conflict copy, its download not in yet, is free to adopt: the
/// drive's bytes put at its place here by hand become the node again (§5), with no second copy
/// and nothing transferred.
#[test]
fn a_wanted_node_adopts_its_bytes_put_back_by_hand() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let (mut b, faults) = Client::with_faults(&server, "b", |_| {})?;
    conflicted(&mut a, &mut b, "f.txt")?;
    faults.fail(FailPoint::Barrier, usize::MAX);
    b.sync()?;
    assert!(!b.root.join("f.txt").exists(), "{:?}", b.tree_text(""));
    b.write("f.txt", "theirs")?;
    faults.fail(FailPoint::Barrier, 0);
    let report = b.sync()?;
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(report.adopted, 1, "{report:?}");
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    assert_eq!(b.tree_text("").len(), 2, "{:?}", b.tree_text(""));
    Ok(())
}

/// A wanted file (its item gone into a conflict copy, its download not in yet, §5) is kept when
/// its folder is deleted here: the drive's version was never here to delete. The folder's other
/// files go, and it is made again with that file.
#[test]
fn a_folder_deleted_here_keeps_its_wanted_file() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let (mut b, faults) = Client::with_faults(&server, "b", |_| {})?;
    a.write("d/g.txt", "g")?;
    a.write("keep.txt", "k")?;
    conflicted(&mut a, &mut b, "d/f.txt")?;
    faults.fail(FailPoint::Barrier, usize::MAX);
    b.sync()?;
    // The drive goes back to the base's bytes; b's user deletes the folder.
    a.write("d/f.txt", "base")?;
    a.sync()?;
    fs::remove_dir_all(b.root.join("d"))?;
    faults.fail(FailPoint::Barrier, 0);
    b.sync()?;
    a.sync()?;
    for c in [&a, &b] {
        assert_eq!(c.read_text("d/f.txt")?, "base", "{:?}", c.tree_text(""));
        assert!(!c.root.join("d/g.txt").exists(), "{:?}", c.tree_text(""));
    }
    assert_eq!(a.tree_text(""), b.tree_text(""));
    Ok(())
}

/// The drive's version a conflict brought down is here again like any synced file (its base no
/// longer wanted, §5): deleting it here deletes it on the drive.
#[test]
fn a_conflict_s_download_deleted_here_goes_from_the_drive() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    conflicted(&mut a, &mut b, "f.txt")?;
    b.sync()?;
    assert_eq!(b.read_text("f.txt")?, "theirs");
    fs::remove_file(b.root.join("f.txt"))?;
    b.sync()?;
    a.sync()?;
    assert!(!a.root.join("f.txt").exists(), "{:?}", a.tree_text(""));
    assert!(!b.root.join("f.txt").exists(), "{:?}", b.tree_text(""));
    Ok(())
}

/// A conflict copy leaves the node's base wanted (§5): its download, gone stale as the drive
/// changed back to the base's bytes before it ran, never reads as a delete here.
#[test]
fn a_conflict_copy_whose_download_goes_stale_keeps_the_file() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let (mut b, faults) = Client::with_faults(&server, "b", |_| {})?;
    conflicted(&mut a, &mut b, "f.txt")?;
    // b makes its conflict copy, but the drive's version doesn't come down yet.
    faults.fail(FailPoint::Barrier, usize::MAX);
    b.sync()?;
    assert!(!b.root.join("f.txt").exists(), "{:?}", b.tree_text(""));
    // The drive goes back to the base's bytes before it does.
    a.write("f.txt", "base")?;
    a.sync()?;
    faults.fail(FailPoint::Barrier, 0);
    let report = b.sync()?;
    assert!(report.failed.is_empty(), "{report:?}");
    a.sync()?;
    assert_eq!(b.read_text("f.txt")?, "base");
    assert_eq!(a.read_text("f.txt")?, "base");
    assert_eq!(a.tree_text(""), b.tree_text(""));
    let copies = b
        .tree_text("")
        .iter()
        .filter(|e| e.ends_with("= mine"))
        .count();
    assert_eq!(copies, 1, "{:?}", b.tree_text(""));
    Ok(())
}

#[test]
fn adopting_a_copy_of_a_sha256_file_downloads_nothing() -> R {
    let server = server();
    // Another client (say, mobile) uploaded with SHA-256.
    server.lock().map_err(|_| "poisoned")?.seed_file(
        hbsync_types::NodeId::ROOT,
        "photo.jpg",
        b"photo bytes",
        hbsync_fileio::HashAlgorithm::Sha256,
    )?;

    // This client already has the same file.
    let mut b = Client::new(&server, "b")?;
    b.write("photo.jpg", "photo bytes")?;
    let report = b.sync()?;
    assert!(report.conflicts.is_empty(), "{:?}", report.conflicts);
    assert_eq!(b.remote.faults().served, 0, "nothing was downloaded");
    assert_eq!(b.tree_text(""), ["photo.jpg = photo bytes"]);
    assert_eq!(
        server.lock().map_err(|_| "poisoned")?.live().count(),
        1,
        "nothing was uploaded"
    );
    Ok(())
}

#[test]
fn adopting_a_wide_folder_takes_linear_time() -> R {
    const N: usize = 3000;
    let server = server();
    {
        let mut s = server.lock().map_err(|_| "poisoned")?;
        for i in 0..N {
            s.seed_file(
                hbsync_types::NodeId::ROOT,
                &format!("f{i}.txt"),
                format!("data {i}").as_bytes(),
                hbsync_fileio::HashAlgorithm::Blake3,
            )?;
        }
    }
    let dir = tempfile::tempdir()?;
    for i in 0..N {
        fs::write(dir.path().join(format!("f{i}.txt")), format!("data {i}"))?;
    }
    // Adoption alone, on an in-memory DB: no disk syncs in the measurement.
    let mut db = StateDb::open_in_memory()?;
    let opts = hbsync_local::ScanOptions {
        algorithm: hbsync_fileio::HashAlgorithm::Blake3,
        fs_family: hbsync_platform::FsFamily::Other,
        filter: Default::default(),
        exact_names: false,
        settle: None,
        hash_on_send: false,
    };
    hbsync_local::scan(&mut db, dir.path(), &opts)?;
    let cell = std::cell::RefCell::new(db);
    hbsync_engine::feed::pull(
        || cell.borrow_mut(),
        &FakeRemote::new(server.clone()),
        500,
        &mut None,
    )?;
    let mut db = cell.into_inner();
    let folder = hbsync_engine::FolderCtx::new(dir.path());
    let started = std::time::Instant::now();
    let adopted = hbsync_engine::adopt::adopt(&mut db, &folder)?;
    let took = started.elapsed();
    assert_eq!(adopted, N);
    // Matching each file against all its siblings took 50 s here (debug); grouped, under 1 s.
    assert!(took.as_secs() < 10, "adoption took {took:?}");
    Ok(())
}

#[test]
fn temp_files_no_download_wants_are_swept() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("doc.txt", "v1")?;
    a.sync()?;
    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    let tmp = b.root.join(".hbsync").join("tmp");
    fs::create_dir_all(&tmp)?;
    // Left by a crash or a failed placement: an unrelated file, a partial download of a node
    // that is in sync, and one of content that has been replaced since.
    let synced = server
        .lock()
        .map_err(|_| "poisoned")?
        .live()
        .find_map(|h| match &h.body {
            hbsync_remote::RemoteBody::Live { node, .. } => Some(*node),
            _ => None,
        })
        .ok_or("doc.txt is on the server")?;
    fs::write(tmp.join("junk"), "x")?;
    fs::write(
        tmp.join(format!("{}-0123456789abcdef.partial", synced.0.simple())),
        "v1",
    )?;
    a.write("doc.txt", "v2")?;
    a.sync()?;
    b.sync()?;
    assert_eq!(b.read_text("doc.txt")?, "v2");
    let left: Vec<_> = fs::read_dir(&tmp)?
        .flatten()
        .map(|e| e.file_name())
        .collect();
    assert!(left.is_empty(), "{left:?}");
    Ok(())
}

#[test]
fn what_was_synced_is_listed_and_kept() -> R {
    use hbsync_types::activity::SyncedKind::*;

    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    let kinds = |r: &hbsync_engine::SyncReport| -> Vec<_> {
        r.synced
            .iter()
            .map(|s| (s.kind, s.path.clone(), s.files, s.bytes))
            .collect()
    };
    a.write("Docs/report.txt", "quarterly")?;
    a.write("old.txt", "old")?;
    a.engine.scan_local()?;
    let mut up = a.engine.sync_once("2026-10-11")?;
    // That sync's progress: both files, all their bytes.
    assert_eq!(
        a.engine.progress().get(),
        hbsync_types::activity::Progress {
            files_done: 2,
            files_total: 2,
            bytes_done: 12,
            bytes_total: 12
        }
    );
    up.absorb(a.sync()?);
    let mut listed = kinds(&up);
    listed.sort();
    assert_eq!(
        listed,
        [
            (Uploaded, "Docs/report.txt".into(), 1, 9),
            (Uploaded, "old.txt".into(), 1, 3)
        ]
    );
    let down = b.sync()?;
    assert_eq!(kinds(&down).len(), 2);
    assert!(kinds(&down).iter().all(|k| k.0 == Downloaded));

    // A move and a delete here; the other device follows.
    fs::rename(a.root.join("Docs/report.txt"), a.root.join("report.txt"))?;
    fs::remove_file(a.root.join("old.txt"))?;
    let mut here = kinds(&a.sync()?);
    here.sort();
    assert_eq!(
        here,
        [
            (MovedRemotely, "report.txt".into(), 1, 0),
            (DeletedRemotely, "old.txt".into(), 1, 0)
        ]
    );
    let mut there = kinds(&b.sync()?);
    there.sort();
    assert_eq!(
        there,
        [
            (MovedLocally, "report.txt".into(), 1, 0),
            (DeletedLocally, "old.txt".into(), 1, 0)
        ]
    );

    // Many files in one folder come down as one entry.
    for i in 0..12 {
        a.write(&format!("Photos/p{i}.jpg"), "jpeg")?;
    }
    a.sync()?;
    let photos = kinds(&b.sync()?);
    assert_eq!(photos, [(Downloaded, "Photos".into(), 12, 48)]);

    // The list survives a restart, newest first.
    let recent = StateDb::open(&b.db_path())?.read(|s| s.recent_synced(3))?;
    assert_eq!(recent[0].path, "Photos");
    assert_eq!(recent.len(), 3);
    Ok(())
}

/// A pull that commits between a round's plan and its clearing of the marks the plan found
/// clean (another folder's engine, or an announcement) marks a node again that is dirty
/// already: the clear leaves that mark, so the change it brought is planned.
#[test]
fn a_change_pulled_between_plan_and_clear_is_planned() -> R {
    // f.txt's header on the drive, live.
    fn f_txt(server: &Mutex<hbsync_remote::fake::FakeServer>) -> RemoteHeader {
        let server = server.lock().expect("server");
        let live = server.live().find(|h| {
            matches!(&h.body, hbsync_remote::RemoteBody::Live { content, .. }
                if content.name == "f.txt")
        });
        live.cloned().expect("f.txt")
    }

    let server = server();
    // What runs once, after the next plan.
    let (hook, then) = once_after_plan();
    let mut a = Client::with_config(&server, "a", move |cfg| {
        cfg.after_plan = Some(hook.clone());
        // The pull lands between the narrow plan and the whole one too.
        cfg.check_narrow = false;
    })?;
    a.write("keep.txt", "k")?;
    a.write("f.txt", "one")?;
    a.sync()?;
    // f.txt dirty, with nothing to do: the plan finds it clean.
    let node = f_txt(&server).node().ok_or("removed")?;
    a.engine.db().write(|s| s.folder().mark_dirty(node))?;
    // Then another computer moves f.txt to Recently deleted, and this account pulls that.
    let (b, drive, at) = (
        FakeRemote::new(server.clone()),
        Arc::clone(a.engine.drive()),
        f_txt(&server),
    );
    *then.lock().map_err(|_| "poisoned")? = Some(Box::new(move || {
        let target = Target {
            at: at.at(),
            token: at.token.clone(),
        };
        b.set_removed(&[target], true).expect("b removes it");
        drive.pull(None).expect("the pull");
    }));
    a.sync_unasked()?;
    assert!(
        then.lock().map_err(|_| "poisoned")?.is_none(),
        "the pull came"
    );
    assert!(
        a.engine.db().read(|s| s.is_dirty(node))?,
        "the pull's mark stays"
    );
    // Planned at the next sweep of the dirty set.
    a.sync_unasked()?;
    assert!(!a.root.join("f.txt").exists(), "{:?}", a.tree_text(""));
    Ok(())
}

/// The state DB's log written for a create, in pages per file (a commit each, on both devices;
/// no checkpoint comes in between at this size). Each page is a 4 KiB write: an index, a
/// trigger or a row more in a file's commit shows here. 2026-10-24: 10.6 on the uploader and
/// 11.5 on the downloader before the base's file count left the disk, the uploader's own
/// answers stopped rewriting its dirty marks, and `local_key` became the unique index's
/// start; 8.5 and 9.4 after.
#[test]
fn a_create_writes_few_log_pages_per_file() -> R {
    const FILES: usize = 100;
    // The log's frames (a 32-byte header, then 24 bytes and a page each), and its salts, which
    // a checkpoint that starts it over changes: then frames go over old ones, uncounted.
    let log_pages = |c: &Client| -> (u64, Vec<u8>) {
        let mut wal = c.db_path().into_os_string();
        wal.push("-wal");
        let log = fs::read(&wal).unwrap_or_default();
        let page = log
            .get(8..12)
            .map_or(4096, |b| u32::from_be_bytes([b[0], b[1], b[2], b[3]]));
        let frames = (log.len() as u64).saturating_sub(32) / (24 + u64::from(page));
        (frames, log.get(16..24).unwrap_or_default().to_vec())
    };
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.sync()?;
    b.sync()?;
    let (a0, b0) = (log_pages(&a), log_pages(&b));
    for i in 0..FILES {
        a.write(&format!("d{}/f{i}.bin", i % 10), vec![i as u8; 100])?;
    }
    a.sync()?;
    b.sync()?;
    let per_file = |c: &Client, (before, salts): (u64, Vec<u8>)| {
        let (after, now) = log_pages(c);
        assert_eq!(salts, now, "a checkpoint started the log over: fewer files");
        (after - before) as f64 / FILES as f64
    };
    let (up, down) = (per_file(&a, a0), per_file(&b, b0));
    eprintln!("log pages per file: uploader {up:.2}, downloader {down:.2}");
    assert!(up <= 9.0, "uploader: {up:.2} pages per file");
    assert!(down <= 10.0, "downloader: {down:.2} pages per file");
    Ok(())
}

/// A sync folder that is gone when a sync runs (renamed away, its disk unmounted) isn't made
/// again by it: no state folder at its old place, no download put there. Back, it syncs as
/// if nothing had been.
#[test]
fn a_folder_that_is_gone_isnt_made_again_by_a_sync() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("Docs/report.txt", "quarterly")?;
    a.write("top.txt", "top")?;
    a.sync()?;

    let away = b.root.with_file_name("away");
    fs::rename(&b.root, &away)?;
    let synced = b.engine.sync_once("2026-10-08");
    assert!(!b.root.exists(), "made again: {synced:?}");
    assert!(!away.join("top.txt").exists());
    // It tried, and what it tried failed: nothing was skipped unseen.
    let failed = synced
        .as_ref()
        .map_or(true, |report| !report.failed.is_empty());
    assert!(failed, "nothing failed: {synced:?}");
    // Nor by an engine's config made for it (its state folder, its volume's probe).
    hbsync_engine::EngineConfig::new(&b.root, "b");
    assert!(!b.root.exists());

    fs::rename(&away, &b.root)?;
    b.sync()?;
    assert_eq!(b.read_text("Docs/report.txt")?, "quarterly");
    assert_eq!(b.tree_text(""), a.tree_text(""));
    Ok(())
}

/// What changes below a folder just before the engine moves that folder (another device's
/// move, carried out here) is read at the folder's new place: the watcher's events for it
/// name the old place, where nothing is any more.
#[test]
fn a_change_below_a_folder_the_engine_then_moves_is_read() -> R {
    use std::time::Duration;
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("top/deep/in/kept.txt", "kept")?;
    a.write("top/deep/in/going.txt", "going")?;
    a.write("other/here.txt", "here")?;
    a.sync()?;
    b.sync()?;
    let opts = b.engine.scan_options().clone();
    let mut observer = hbsync_local::LocalObserver::start(&b.root, opts);
    if !observer.has_watcher() {
        return Ok(());
    }
    b.engine.start_up(&mut observer, "2026-10-08")?;

    // On a, the folder moves. On b, before that move arrives, a file is made deep below the
    // folder and another is deleted there: the watcher has both, nothing is recorded yet.
    fs::rename(a.root.join("top"), a.root.join("other/top"))?;
    a.sync()?;
    b.write("top/deep/in/new.txt", "new")?;
    fs::remove_file(b.root.join("top/deep/in/going.txt"))?;
    std::thread::sleep(Duration::from_millis(200));
    // The engine carries out a's move first, as a pass does that is woken by the drive.
    let moved = b.engine.sync("2026-10-08", true)?;
    assert!(
        b.root.join("other/top/deep/in/new.txt").exists(),
        "the folder didn't move: {moved:?} {:?}",
        b.tree_text("")
    );

    // Now the watcher's events are recorded, as long as any come, and b syncs as the daemon
    // does: without a walk.
    let mut quiet = 0;
    while quiet < 15 {
        match b
            .engine
            .observe(&mut observer, Duration::from_millis(100))?
        {
            Some(_) => quiet = 0,
            None => quiet += 1,
        }
    }
    b.engine.sync("2026-10-08", true)?;
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    assert_eq!(a.read_text("other/top/deep/in/new.txt")?, "new");
    Ok(())
}

/// A file the user moves out of a folder just before the engine moves that folder stays the
/// node it was: a move on the drive, not a delete and a new file.
#[test]
fn a_file_moved_out_of_a_folder_the_engine_then_moves_stays_its_node() -> R {
    use std::time::Duration;
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("top/deep/in/big.txt", "big")?;
    a.write("top/deep/in/kept.txt", "kept")?;
    a.write("other/here.txt", "here")?;
    a.sync()?;
    b.sync()?;
    let node = node_named(&server, "big.txt");
    let opts = b.engine.scan_options().clone();
    let mut observer = hbsync_local::LocalObserver::start(&b.root, opts);
    if !observer.has_watcher() {
        return Ok(());
    }
    b.engine.start_up(&mut observer, "2026-10-08")?;

    fs::rename(a.root.join("top"), a.root.join("other/top"))?;
    a.sync()?;
    fs::rename(
        b.root.join("top/deep/in/big.txt"),
        b.root.join("other/big.txt"),
    )?;
    std::thread::sleep(Duration::from_millis(200));
    b.engine.sync("2026-10-08", true)?;
    let mut quiet = 0;
    while quiet < 15 {
        match b
            .engine
            .observe(&mut observer, Duration::from_millis(100))?
        {
            Some(_) => quiet = 0,
            None => quiet += 1,
        }
    }
    b.engine.sync("2026-10-08", true)?;
    a.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    assert_eq!(a.read_text("other/big.txt")?, "big");
    assert_eq!(node_named(&server, "big.txt"), node, "a new node");
    Ok(())
}

/// A folder moved here while a sync works in it stays the folder it was
/// ([`moved_while_its_sync_works_in_it`]; sync semantics §3).
#[test]
fn a_folder_moved_while_its_sync_works_in_it_stays_the_folder() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a_folder_to_move(&mut a)?;
    let (hook, then) = once_after_plan();
    let mut b = Client::with_config(&server, "b", move |cfg| {
        cfg.after_plan = Some(hook.clone());
    })?;
    b.sync()?;
    moved_while_its_sync_works_in_it(&mut a, &mut b, &then, |_| Ok(()), walked_twice)
}

/// As the daemon syncs, with a watcher and no walk: the look after the run leaves the
/// folder's rows and asks the observer, whose events move them before it looks.
#[test]
fn a_folder_moved_while_its_sync_works_in_it_is_told_by_the_watcher() -> R {
    use std::time::Duration;
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a_folder_to_move(&mut a)?;
    let (hook, then) = once_after_plan();
    let mut b = Client::with_config(&server, "b", move |cfg| {
        cfg.after_plan = Some(hook.clone());
    })?;
    b.sync()?;
    let opts = b.engine.scan_options().clone();
    let mut observer = hbsync_local::LocalObserver::start(&b.root, opts);
    if !observer.has_watcher() {
        return Ok(());
    }
    b.engine.start_up(&mut observer, "2026-10-08")?;
    moved_while_its_sync_works_in_it(
        &mut a,
        &mut b,
        &then,
        |_| Ok(()),
        |b| {
            let first = b.engine.sync("2026-10-08", true)?;
            // The folders the look left go to the observer, which looks once more (where
            // no event came for what is gone, nothing else would).
            b.engine.observe(&mut observer, Duration::ZERO)?;
            assert!(observer.deadline().is_some(), "not handed on");
            let mut quiet = 0;
            while quiet < 15 {
                match b
                    .engine
                    .observe(&mut observer, Duration::from_millis(100))?
                {
                    Some(_) => quiet = 0,
                    None => quiet += 1,
                }
            }
            Ok(vec![first, b.engine.sync("2026-10-08", true)?])
        },
    )
}

/// The files the DB holds as synced, and the recent list's entries (path, files), newest first.
type Listed = (u64, Vec<(String, u64)>);

/// [`Listed`] after each commit of a sync of `a`, read through a second connection. The
/// sync's `held`-th create (a folder's counts) isn't answered before the list has grown:
/// whatever the machine's pace, the round is still running then. One after the first file's,
/// or it waits out its twenty seconds.
fn listed_at_each_commit(a: &mut Client, held: usize) -> common::Res<Vec<Listed>> {
    use hbsync_state::testkit::{Commit, Hook, on_commit};

    let seen: Arc<Mutex<Vec<Listed>>> = Arc::default();
    // Opened before the hook is set: its own commits aren't hooked.
    let mut reader = StateDb::open(&a.db_path())?;
    let before = reader.read(|s| s.recent_synced(1000))?.len();
    let reader = Mutex::new(reader);
    let grown = Arc::new(AtomicBool::new(false));
    let hook = {
        let (seen, grown) = (Arc::clone(&seen), Arc::clone(&grown));
        Hook(Arc::new(move |at| {
            if at != Commit::After {
                return;
            }
            let now: Listed = (reader.lock().expect("reader"))
                .read(|s| {
                    let listed = s.recent_synced(1000)?;
                    let listed = listed.into_iter().map(|e| (e.path, e.files)).collect();
                    Ok((s.base_file_count()?, listed))
                })
                .expect("a read");
            if now.1.len() > before {
                grown.store(true, Ordering::SeqCst);
            }
            seen.lock().expect("seen").push(now);
        }))
    };
    let remote = outages::AfterCreates::new(a.remote.clone(), move |made| {
        // (Not for ever: the test then fails on what it saw.)
        let until = std::time::Instant::now() + std::time::Duration::from_secs(20);
        while made == held && !grown.load(Ordering::SeqCst) && std::time::Instant::now() < until {
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
    });
    on_commit(&a.db_path(), Some(hook));
    a.restart_with(Box::new(remote), |_| {})?;
    let report = a.sync();
    on_commit(&a.db_path(), None);
    report?;
    let seen = seen.lock().map_err(|_| "poisoned")?.clone();
    Ok(seen)
}

/// What [`listed_at_each_commit`] saw before the list was as the sync left it, and that.
fn till_the_end(seen: &[Listed]) -> common::Res<(&[Listed], &Listed)> {
    let end = seen.last().ok_or("no commit")?;
    let first = seen.iter().position(|now| now.1 == end.1).unwrap_or(0);
    Ok((&seen[..first], end))
}

/// What a sync has done is in the recent list while its round still runs (#589): a round takes
/// up to 20,000 items, hours of a first upload, and the list said nothing till it ended. Each
/// file by itself as it finishes; at the round's end the grouped entry in their place, as
/// before, what was listed earlier kept.
#[test]
fn what_is_synced_is_listed_while_the_round_runs() -> R {
    let server = server();
    // Told as each finishes (a daemon's run tells every two seconds).
    let mut a = Client::with_config(&server, "a", |cfg| {
        cfg.exec.told_every = std::time::Duration::ZERO;
    })?;
    a.write("old.txt", "old")?;
    a.sync()?;
    // More in one folder than are listed each by itself at the end.
    for i in 0..12 {
        a.write(&format!("d/f{i}.bin"), vec![i; 2000])?;
    }
    let seen = listed_at_each_commit(&mut a, 6)?;
    let (during, end) = till_the_end(&seen)?;
    // Nothing is listed before it is synced (old.txt is in both counts).
    for (synced, listed) in during {
        let files: u64 = listed.iter().map(|(_, files)| files).sum();
        assert!(
            files <= *synced,
            "{files} listed, {synced} synced: {listed:?}"
        );
    }
    // As the round ran: single files, above what was listed before.
    let old = ("old.txt".to_owned(), 1);
    let going = during
        .iter()
        .map(|(_, listed)| listed)
        .find(|listed| listed.len() > 1)
        .ok_or_else(|| format!("none listed before the round's end: {seen:?}"))?;
    assert_eq!(going.last(), Some(&old), "{going:?}");
    assert!(
        going[..going.len() - 1]
            .iter()
            .all(|(path, files)| path.starts_with("d/f") && *files == 1),
        "{going:?}"
    );
    // At its end: the folder's one entry, as before.
    assert_eq!(end.1, [("d".to_owned(), 12), old], "{seen:?}");
    Ok(())
}

/// A round that does more than the list shows of it as it goes keeps its newest there, and
/// takes none of what the list held before off it: the list's length is kept at the round's
/// end, as before.
#[test]
fn a_long_round_leaves_the_older_entries_on_the_list() -> R {
    use hbsync_types::activity::{Synced, SyncedKind};

    let server = server();
    let mut a = Client::with_config(&server, "a", |cfg| {
        cfg.exec.told_every = std::time::Duration::ZERO;
    })?;
    a.sync()?;
    // A full list from earlier syncs.
    let older: Vec<Synced> = (0..500)
        .map(|i| Synced {
            at: 1_700_000_000 + i,
            kind: SyncedKind::Downloaded,
            path: format!("older/{i}"),
            files: 1,
            bytes: 1,
        })
        .collect();
    StateDb::open(&a.db_path())?.write(|s| s.folder().add_synced(&older, 500))?;
    // 120 files, ten a folder: none are taken together.
    for i in 0..120 {
        a.write(&format!("n{}/f{i}.txt", i % 12), "new")?;
    }
    let seen = listed_at_each_commit(&mut a, 100)?;
    let counts = |listed: &[(String, u64)]| {
        let older = listed
            .iter()
            .filter(|(p, _)| p.starts_with("older/"))
            .count();
        (listed.len() - older, older)
    };
    let (during, end) = till_the_end(&seen)?;
    // As it goes: its newest 50 at most, and all the older ones.
    let mut most = 0;
    for (_, listed) in during {
        let (new, older) = counts(listed);
        assert!(new <= 50 && older == 500, "{new} new, {older} older");
        most = most.max(new);
    }
    assert!(most > 0, "none listed before the round's end");
    // At its end: all it did, and the list as long as it is kept.
    assert_eq!(counts(&end.1), (120, 380));
    Ok(())
}
