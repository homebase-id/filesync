//! Files here that can't be read, which nothing else waits for (sync semantics §6.3): each
//! sync tries them again and names them, for whoever runs the syncs to try again later (#585).

use hbsync_engine::testkit::Held;

use super::*;

const DATE: &str = "2026-10-08";

fn unread(report: &hbsync_engine::SyncReport) -> Vec<&str> {
    report.unread.iter().map(|u| u.path.as_str()).collect()
}

/// An edited file that can't be read is left as it is, and the sync names it. Readable
/// again, unchanged (no event, no scan), the next sync reads and sends it.
#[test]
fn an_edit_that_cant_be_read_is_told_and_read_by_the_next_sync() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("doc.txt", "v1")?;
    a.write("other.txt", "o1")?;
    a.sync()?;
    b.sync()?;
    a.write("doc.txt", "v2, edited")?;
    a.write("other.txt", "o2")?;
    let Some(held) = Held::hold(&a.root.join("doc.txt"))? else {
        return Ok(());
    };
    a.engine.scan_local()?;
    let report = a.engine.sync(DATE, true)?;
    assert_eq!(report.ops_done, 1, "the other edit goes: {report:?}");
    assert_eq!(unread(&report), ["doc.txt"], "{report:?}");
    assert!(!report.unread[0].waited_for && report.waiting.is_empty());
    assert_eq!(report.pending, 1, "{report:?}");
    // Still unreadable: tried again by each sync, and still told.
    let again = a.engine.sync(DATE, false)?;
    assert_eq!(unread(&again), ["doc.txt"], "{again:?}");
    assert_eq!(again.ops_done, 0, "{again:?}");

    drop(held);
    let report = a.engine.sync(DATE, false)?;
    assert!(report.unread.is_empty(), "{report:?}");
    assert_eq!((report.ops_done, report.pending), (1, 0), "{report:?}");
    b.sync()?;
    assert_eq!(b.read_text("doc.txt")?, "v2, edited");
    assert_eq!(b.read_text("other.txt")?, "o2");
    Ok(())
}

/// A new file that can't be read (left to be hashed on send, its upload couldn't open it) is
/// one too from then on.
#[test]
fn a_new_file_that_cant_be_read_is_told_and_sent_once_it_can() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("new.txt", "fresh")?;
    let Some(held) = Held::hold(&a.root.join("new.txt"))? else {
        return Ok(());
    };
    a.sync()?;
    let report = a.engine.sync(DATE, false)?;
    assert_eq!(unread(&report), ["new.txt"], "{report:?}");
    assert_eq!(a.remote.faults().uploads, 0, "nothing sent");

    drop(held);
    let report = a.engine.sync(DATE, false)?;
    assert!(report.unread.is_empty(), "{report:?}");
    b.sync()?;
    assert_eq!(b.read_text("new.txt")?, "fresh");
    Ok(())
}

/// A file something else waits for (the drive's delete of its folder) that can't be read is
/// among them too, marked: told at once with what waits.
#[test]
fn a_file_something_waits_for_that_cant_be_read_is_marked_so() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("d/doc.txt", "v1")?;
    a.sync()?;
    b.sync()?;
    fs::remove_dir_all(b.root.join("d"))?;
    b.sync()?;
    a.write("d/doc.txt", "v2, edited")?;
    let Some(_held) = Held::hold(&a.root.join("d/doc.txt"))? else {
        return Ok(());
    };
    a.engine.scan_local()?;
    let report = a.engine.sync(DATE, true)?;
    assert_eq!(unread(&report), ["d/doc.txt"], "{report:?}");
    assert!(report.unread[0].waited_for, "{report:?}");
    assert_eq!(report.waiting.len(), 1, "{report:?}");
    assert!(a.root.join("d/doc.txt").exists());
    Ok(())
}

/// A large file written a moment ago isn't read by the sync: the observer's look reads it
/// once it is quiet, and a read now would be of a file still being written, at every sync.
#[test]
fn a_large_file_written_a_moment_ago_is_not_read_by_the_sync() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("big.bin", "v1")?;
    a.sync()?;
    let size = hbsync_local::Settle::default().from_size as usize;
    a.write("big.bin", vec![7u8; size])?;
    // Left unhashed by a scan (as the observer leaves one being written), and readable.
    let Some(held) = Held::hold(&a.root.join("big.bin"))? else {
        return Ok(());
    };
    a.engine.scan_local()?;
    drop(held);
    let report = a.engine.sync(DATE, true)?;
    assert!(report.unread.is_empty(), "it says nothing: {report:?}");
    assert_eq!((report.ops_done, report.pending), (0, 1), "{report:?}");
    assert_eq!(a.remote.faults().upload_bytes, 2, "not read, not sent");
    Ok(())
}

/// A file changed since the scan that couldn't read it isn't read by the sync (the scan its
/// change brings reads it), and says nothing.
#[test]
fn a_file_changed_since_it_couldnt_be_read_is_left_to_its_scan() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("doc.txt", "v1")?;
    a.sync()?;
    b.sync()?;
    a.write("doc.txt", "v2, edited")?;
    let Some(held) = Held::hold(&a.root.join("doc.txt"))? else {
        return Ok(());
    };
    a.engine.scan_local()?;
    drop(held);
    a.write("doc.txt", "v3, written on")?;
    let report = a.engine.sync(DATE, true)?;
    assert!(report.unread.is_empty(), "{report:?}");
    assert_eq!((report.ops_done, report.pending), (0, 1), "{report:?}");
    a.sync()?;
    b.sync()?;
    assert_eq!(b.read_text("doc.txt")?, "v3, written on");
    Ok(())
}
