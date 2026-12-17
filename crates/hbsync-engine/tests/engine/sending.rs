//! Hash on send (sync semantics §3): a new file nothing on the drive can be compared with is
//! sent unread, and the hash of the bytes sent settles it; any other is read first.

use super::*;
use hbsync_fileio::{HashAlgorithm, hash_file};
use hbsync_platform::RelPath;
use hbsync_types::ContentHash;

/// The local row's hash, whether it is still left to be hashed on send, and its base's hash.
type Hashes = (Option<ContentHash>, bool, Option<ContentHash>);

/// [`Hashes`] of the item at `rel`.
fn hashes(c: &mut Client, rel: &str) -> Result<Hashes, Box<dyn std::error::Error>> {
    let path = RelPath::new(rel)?;
    let row = c
        .engine
        .db()
        .read(|s| s.get_local(&path))?
        .ok_or("no row")?;
    let base = c.engine.db().read(|s| s.get_base(row.node))?;
    Ok((
        row.hash,
        row.send_hash,
        base.and_then(|b| b.state.content).map(|c| c.hash),
    ))
}

/// A first sync of new files reads each once: the scan hashes none, the upload sends each, and
/// its hash settles the base and the local row alike, as `hash_file` reads the file.
#[test]
fn a_first_sync_reads_each_new_file_once() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut total = 0;
    for i in 0..12usize {
        let data = vec![i as u8; 1000 * (i + 1)];
        total += data.len() as u64;
        a.write(&format!("d{}/f{i}.bin", i % 3), data)?;
    }
    assert_eq!(a.engine.scan_local()?.hashed, 0);
    a.sync()?;
    assert_eq!(a.remote.faults().upload_bytes, total, "each file read once");
    for i in 0..12usize {
        let rel = format!("d{}/f{i}.bin", i % 3);
        let read = hash_file(&a.root.join(&rel), HashAlgorithm::Blake3)?.hash;
        assert_eq!(
            hashes(&mut a, &rel)?,
            (Some(read), false, Some(read)),
            "{rel}"
        );
    }
    assert_eq!(a.engine.scan_local()?.hashed, 0, "nothing to read again");
    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    assert_eq!(a.tree_text(""), b.tree_text(""));
    Ok(())
}

/// A new file where the drive has one of its name (another device's, unknown at the scan) is
/// read first: on a first run it is that node, adopted (nothing sent); later it is planned as
/// any file of that name, its bytes sent once.
#[test]
fn a_new_file_with_a_name_the_drive_has_is_read_first() -> R {
    let server = server();
    let mut b = Client::new(&server, "b")?;
    b.write("same.txt", "the bytes")?;
    b.sync()?;
    let mut a = Client::new(&server, "a")?;
    a.write("same.txt", "the bytes")?;
    assert_eq!(a.engine.scan_local()?.hashed, 0);
    let report = a.sync()?;
    assert_eq!(report.adopted, 1, "{report:?}");
    assert_eq!(a.remote.faults().uploads, 0, "nothing sent");
    assert_eq!(a.tree_text(""), ["same.txt = the bytes"]);

    b.write("later.txt", "b's")?;
    b.sync()?;
    a.write("later.txt", "a's")?;
    a.engine.scan_local()?;
    assert!(hashes(&mut a, "later.txt")?.1, "left to be hashed on send");
    a.sync()?;
    b.sync()?;
    a.sync()?;
    assert_eq!(a.remote.faults().upload_bytes, 3, "a's bytes sent once");
    assert_eq!(a.tree_text(""), b.tree_text(""));
    let texts = a.tree_text("");
    assert!(texts.iter().any(|t| t.ends_with("= a's")), "{texts:?}");
    assert!(texts.iter().any(|t| t.ends_with("= b's")), "{texts:?}");
    Ok(())
}

/// Moves the change time of the file at `path` and nothing else: its read-only attribute set
/// and taken off again.
#[cfg(windows)]
#[allow(clippy::permissions_set_readonly_false)]
fn move_change_time(path: &std::path::Path) -> std::io::Result<()> {
    // Past the clock's step, so the new time isn't the old one.
    std::thread::sleep(std::time::Duration::from_millis(30));
    let mut permissions = fs::metadata(path)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(path, permissions.clone())?;
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)
}

/// On Windows a file's change time alone tells nothing (`hbsync_platform::CHANGE_TIME_TELLS`),
/// and the scan's may be its folder's lagging copy of it (filesync #586). A new file whose
/// change time is another at its upload than at its scan, its bytes untouched, is sent all
/// the same: thrown away as "changed since it was hashed", a file whose listing lags would
/// never go up. Its row takes the file's own change time with the hash of what was sent, so
/// no scan reads it again.
#[cfg(windows)]
#[test]
fn a_change_time_that_moved_since_the_scan_doesnt_stop_the_upload() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("new.bin", "fresh")?;
    a.engine.scan_local()?;
    assert!(hashes(&mut a, "new.bin")?.1, "left to be hashed on send");
    let path = a.root.join("new.bin");
    let scanned = hbsync_platform::stat(&path)?;
    move_change_time(&path)?;
    let now = hbsync_platform::stat(&path)?;
    assert_ne!(now.ctime_ns, scanned.ctime_ns, "the change time moved");
    assert!(scanned.fingerprint().same_bytes(&now));

    let report = a.engine.sync("2026-10-08", true)?;
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_eq!((report.ops_done, report.pending), (1, 0), "{report:?}");
    assert_eq!(a.remote.faults().uploads, 1);
    let (hash, send_hash, _) = hashes(&mut a, "new.bin")?;
    assert!(hash.is_some() && !send_hash);
    let scan = a.engine.scan_local()?;
    assert_eq!(
        (scan.hashed, scan.dirty),
        (0, 0),
        "its row is the file's own"
    );

    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    assert_eq!(b.read_text("new.bin")?, "fresh");
    Ok(())
}

/// A synced file edited and hashed, then its change time moved again before its upload (on
/// Windows): the edit goes up as hashed (the drive checks the bytes against it), not held
/// back a round.
#[cfg(windows)]
#[test]
fn an_edit_whose_change_time_moved_since_the_scan_goes_up() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("doc.txt", "v1")?;
    a.sync()?;
    a.write("doc.txt", "v2, edited")?;
    a.engine.scan_local()?;
    move_change_time(&a.root.join("doc.txt"))?;
    let report = a.engine.sync("2026-10-08", true)?;
    assert!(report.skipped.is_empty(), "{:?}", report.skipped);
    assert_eq!((report.ops_done, report.pending), (1, 0), "{report:?}");
    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    assert_eq!(b.read_text("doc.txt")?, "v2, edited");
    Ok(())
}

/// Where a change time tells of a tag set since (macOS, Linux), a file whose change time
/// moved between its scan and its upload is read again first, as ever: its upload waits a
/// round.
#[cfg(unix)]
#[test]
fn a_change_time_that_tells_of_tags_holds_the_upload_a_round() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("new.bin", "fresh")?;
    a.engine.scan_local()?;
    let path = a.root.join("new.bin");
    std::thread::sleep(std::time::Duration::from_millis(30));
    // Its mode set as it is: the change time moves, nothing else.
    fs::set_permissions(&path, fs::metadata(&path)?.permissions())?;
    let report = a.engine.sync("2026-10-08", true)?;
    assert_eq!(report.skipped.len(), 1, "{report:?}");
    assert_eq!(a.remote.faults().uploads, 0);
    a.sync()?;
    assert_eq!(a.remote.faults().uploads, 1);
    Ok(())
}
