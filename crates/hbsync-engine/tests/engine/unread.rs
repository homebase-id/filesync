//! Files here that can't be read, which nothing else waits for (sync semantics §6.3): each
//! sync tries them again, is left unfinished for them (so it is tried again: no event tells
//! when a file can be read again), and names them (#585).

use std::path::Path;
#[cfg(unix)]
use std::path::PathBuf;

use super::*;

const DATE: &str = "2026-10-08";

/// A file nothing can read until this is dropped, its bytes and times untouched: by its mode
/// on Unix, held open unshared on Windows (an app's lock).
struct Held {
    #[cfg(unix)]
    path: PathBuf,
    #[cfg(windows)]
    _open: fs::File,
}

impl Held {
    /// `None` where the file can be read all the same (root reads anything): nothing to test.
    fn hold(path: &Path) -> std::io::Result<Option<Held>> {
        #[cfg(unix)]
        let held = {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(path, fs::Permissions::from_mode(0o000))?;
            Held {
                path: path.to_path_buf(),
            }
        };
        #[cfg(windows)]
        let held = {
            use std::os::windows::fs::OpenOptionsExt;
            Held {
                _open: fs::OpenOptions::new().read(true).share_mode(0).open(path)?,
            }
        };
        Ok(fs::read(path).is_err().then_some(held))
    }
}

#[cfg(unix)]
impl Drop for Held {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&self.path, fs::Permissions::from_mode(0o644));
    }
}

fn unread(report: &hbsync_engine::SyncReport) -> Vec<&str> {
    report.unread.iter().map(|u| u.path.as_str()).collect()
}

/// An edited file that can't be read is left as it is: the sync names it and is unfinished.
/// Readable again, unchanged (no event, no scan), the next sync reads and sends it.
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
    assert!(report.unfinished, "tried again: {report:?}");
    assert!(
        report.waiting.is_empty(),
        "nothing waits for it: {report:?}"
    );
    assert_eq!(report.pending, 1, "{report:?}");
    // Still unreadable: tried again by each sync, and still told.
    let again = a.engine.sync(DATE, false)?;
    assert_eq!(unread(&again), ["doc.txt"], "{again:?}");
    assert!(again.unfinished && again.ops_done == 0, "{again:?}");

    drop(held);
    let report = a.engine.sync(DATE, false)?;
    assert!(report.unread.is_empty() && !report.unfinished, "{report:?}");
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
    assert!(report.unfinished, "{report:?}");
    assert_eq!(a.remote.faults().uploads, 0, "nothing sent");

    drop(held);
    let report = a.engine.sync(DATE, false)?;
    assert!(report.unread.is_empty() && !report.unfinished, "{report:?}");
    b.sync()?;
    assert_eq!(b.read_text("new.txt")?, "fresh");
    Ok(())
}

/// A file changed since the scan that couldn't read it isn't read by the sync (the scan its
/// change brings reads it), and says nothing: the sync isn't left unfinished for it.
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
    assert!(report.unread.is_empty() && !report.unfinished, "{report:?}");
    assert_eq!((report.ops_done, report.pending), (0, 1), "{report:?}");
    a.sync()?;
    b.sync()?;
    assert_eq!(b.read_text("doc.txt")?, "v3, written on");
    Ok(())
}
