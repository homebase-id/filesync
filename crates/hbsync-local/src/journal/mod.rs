//! Tier-B catch-up: replay the OS change journal instead of walking the whole tree.
//!
//! A journal only says *where* to look (which folders changed since a stored position). What
//! changed is always decided by rescanning those folders against the DB
//! ([`crate::scan::rescan_dirs`]), so a journal can make catch-up faster but never wrong.
//!
//! Whenever a journal can't vouch for completeness (wrapped, recreated, dropped events, a new
//! volume) catch-up falls back to the full walk (tier C) and stores a fresh position taken
//! *before* the walk, so changes made during the walk are replayed next time.

use std::path::Path;

use hbsync_platform::RelPath;
pub use hbsync_platform::journal::{
    ChangeJournal, JournalDelta, JournalError, Touched, open_journal,
};
use hbsync_state::{StateDb, StateError, keys};
use hbsync_types::NodeKind;

use crate::scan::{ScanOptions, ScanReport, rescan_dirs, scan};

/// How catch-up ran.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tier {
    /// Tier B: only the folders the journal named were rescanned.
    Journal { dirs: usize },
    /// Tier C: the whole tree was walked, for the given reason.
    FullWalk { reason: String },
}

#[derive(Debug)]
pub struct CatchUp {
    pub tier: Tier,
    pub report: ScanReport,
}

/// Brings the `local` rows and the dirty set up to date with the disk, using the journal when it
/// can and the full walk otherwise.
pub fn catch_up<J: ChangeJournal + ?Sized>(
    db: &mut StateDb,
    root: &Path,
    journal: Option<&mut J>,
    opts: &ScanOptions,
) -> Result<CatchUp, StateError> {
    let stored = db.read(|s| s.get_kv(keys::JOURNAL_CURSOR))?;
    let Some(journal) = journal else {
        let report = scan(db, root, opts)?;
        return Ok(CatchUp {
            tier: Tier::FullWalk {
                reason: "no journal".into(),
            },
            report,
        });
    };
    let reason = match stored {
        None => "no stored journal position".to_owned(),
        Some(cursor) => match replay(db, root, journal, &cursor, opts)? {
            Ok(replayed) => {
                replayed.store(db)?;
                return Ok(CatchUp {
                    tier: Tier::Journal {
                        dirs: replayed.dirs,
                    },
                    report: replayed.report,
                });
            }
            Err(why) => why,
        },
    };
    // Position first: anything that changes during the walk is replayed next time.
    let position = journal.now();
    let report = scan(db, root, opts)?;
    db.write(|s| match &position {
        Ok(cursor) => s.folder().set_kv(keys::JOURNAL_CURSOR, cursor),
        Err(_) => s.folder().delete_kv(keys::JOURNAL_CURSOR),
    })?;
    Ok(CatchUp {
        tier: Tier::FullWalk { reason },
        report,
    })
}

/// A journal replayed from a stored position ([`replay`]): what the rescan of the folders it
/// named found (and how many they were), and the position it read up to, to store.
pub(crate) struct Replayed {
    pub report: ScanReport,
    pub dirs: usize,
    cursor: String,
}

impl Replayed {
    /// Stores the position read up to: after the rescan, which is recorded, so the stored
    /// position never passes a change that isn't.
    pub(crate) fn store(&self, db: &mut StateDb) -> Result<(), StateError> {
        db.write(|s| s.folder().set_kv(keys::JOURNAL_CURSOR, &self.cursor))
    }
}

/// Replays the journal from the stored position `cursor`: the folders it names are rescanned,
/// and the position it read up to is the caller's to store ([`Replayed::store`]). Where the
/// journal can't vouch for what came since `cursor` (why), nothing is rescanned.
pub(crate) fn replay<J: ChangeJournal + ?Sized>(
    db: &mut StateDb,
    root: &Path,
    journal: &mut J,
    cursor: &str,
    opts: &ScanOptions,
) -> Result<Result<Replayed, String>, StateError> {
    Ok(match journal.since(cursor) {
        Ok(delta) if !delta.rescan_all => {
            let dirs = resolve_touched(db, root, &delta.touched)?;
            Ok(Replayed {
                report: rescan_dirs(db, root, &dirs, opts)?,
                dirs: dirs.len(),
                cursor: delta.cursor,
            })
        }
        Ok(_) => Err("journal asked for a full rescan".to_owned()),
        Err(e) => Err(e.to_string()),
    })
}

/// Turns journal locations into folders below the root. Locations outside the root, and ids of
/// folders the DB doesn't know, are dropped: a new folder's creation is recorded in its parent.
fn resolve_touched(
    db: &mut StateDb,
    root: &Path,
    touched: &[Touched],
) -> Result<Vec<RelPath>, StateError> {
    let canonical_root = root.canonicalize().unwrap_or_else(|_| root.to_path_buf());
    let root_id = hbsync_platform::stat(root).ok().map(|m| m.file_id);
    let mut dirs = Vec::new();
    // One read for them all: a volume's journal names many folders, nearly all outside the
    // root.
    db.read(|s| {
        for t in touched {
            match t {
                Touched::Dir(abs) => {
                    let rel = abs
                        .strip_prefix(&canonical_root)
                        .or_else(|_| abs.strip_prefix(root));
                    if let Ok(rel) = rel {
                        dirs.push(relpath_prefix(rel));
                    }
                }
                Touched::DirId(id) if Some(*id) == root_id => dirs.push(RelPath::root()),
                Touched::DirId(id) => {
                    let rows = s.local_by_file_id(id)?;
                    dirs.extend(
                        rows.into_iter()
                            .filter(|r| r.kind == NodeKind::Folder)
                            .map(|r| r.path),
                    );
                }
            }
        }
        Ok(())
    })?;
    dirs.sort();
    dirs.dedup();
    Ok(dirs)
}

/// The longest valid [`RelPath`] prefix of a relative native path (a component that isn't
/// valid UTF-8 or a valid name ends it, so the containing folder is rescanned instead).
pub fn relpath_prefix(rel: &Path) -> RelPath {
    let mut path = RelPath::root();
    for component in rel.components() {
        let std::path::Component::Normal(name) = component else {
            continue;
        };
        match name.to_str().map(|n| path.join(n)) {
            Some(Ok(next)) => path = next,
            _ => break,
        }
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use hbsync_fileio::HashAlgorithm;
    use std::fs;

    /// A scripted journal for testing the catch-up logic on every OS.
    #[derive(Debug, Default)]
    struct FakeJournal {
        position: u64,
        answers: Vec<Result<JournalDelta, String>>,
    }

    impl ChangeJournal for FakeJournal {
        fn now(&mut self) -> Result<String, JournalError> {
            Ok(format!("fake:{}", self.position))
        }
        fn since(&mut self, _cursor: &str) -> Result<JournalDelta, JournalError> {
            match self.answers.pop() {
                Some(Ok(delta)) => Ok(delta),
                Some(Err(msg)) => Err(JournalError::Unusable(msg)),
                None => Ok(JournalDelta {
                    cursor: self.now()?,
                    ..Default::default()
                }),
            }
        }
    }

    fn opts(root: &Path) -> ScanOptions {
        ScanOptions::for_root(root, HashAlgorithm::Blake3)
    }

    #[test]
    fn falls_back_then_uses_journal() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        fs::create_dir_all(root.join("a/b"))?;
        fs::write(root.join("a/b/f"), b"1")?;
        let mut db = StateDb::open_in_memory()?;
        let mut journal = FakeJournal {
            position: 7,
            ..Default::default()
        };

        // First run: no stored position → full walk, position stored.
        let first = catch_up(&mut db, root, Some(&mut journal), &opts(root))?;
        assert!(matches!(first.tier, Tier::FullWalk { .. }));
        assert_eq!(first.report.added, 3);
        assert_eq!(
            db.read(|s| s.get_kv(keys::JOURNAL_CURSOR))?.as_deref(),
            Some("fake:7")
        );

        // The journal names the folder; only it is rescanned.
        fs::write(root.join("a/b/g"), b"2")?;
        let canonical = root.canonicalize()?;
        journal.answers.push(Ok(JournalDelta {
            touched: vec![
                Touched::Dir(canonical.join("a/b")),
                Touched::Dir("/elsewhere".into()),
            ],
            rescan_all: false,
            cursor: "fake:8".into(),
        }));
        let second = catch_up(&mut db, root, Some(&mut journal), &opts(root))?;
        assert_eq!(second.tier, Tier::Journal { dirs: 1 });
        assert_eq!(second.report.added, 1);
        assert_eq!(
            db.read(|s| s.get_kv(keys::JOURNAL_CURSOR))?.as_deref(),
            Some("fake:8")
        );

        // A folder named by file id.
        fs::write(root.join("a/h"), b"3")?;
        let a_id = hbsync_platform::stat(&root.join("a"))?.file_id;
        journal.answers.push(Ok(JournalDelta {
            touched: vec![Touched::DirId(a_id)],
            rescan_all: false,
            cursor: "fake:9".into(),
        }));
        let third = catch_up(&mut db, root, Some(&mut journal), &opts(root))?;
        assert_eq!(
            (third.tier, third.report.added),
            (Tier::Journal { dirs: 1 }, 1)
        );

        // The journal wrapped → full walk with a fresh position.
        journal.position = 42;
        journal.answers.push(Err("wrapped".into()));
        let fourth = catch_up(&mut db, root, Some(&mut journal), &opts(root))?;
        assert!(matches!(fourth.tier, Tier::FullWalk { reason } if reason.contains("wrapped")));
        assert_eq!(
            db.read(|s| s.get_kv(keys::JOURNAL_CURSOR))?.as_deref(),
            Some("fake:42")
        );
        Ok(())
    }

    /// The OS journal end to end: tier B on Windows (USN) and macOS (FSEvents), tier C on Linux.
    #[test]
    fn real_journal_catch_up() -> Result<(), Box<dyn std::error::Error>> {
        let dir = tempfile::tempdir()?;
        let root = dir.path().canonicalize()?;
        fs::create_dir_all(root.join("a/b"))?;
        fs::write(root.join("a/b/f"), b"1")?;
        let opts = opts(&root);
        let mut journal = open_journal(&root, opts.fs_family);
        if cfg!(any(windows, target_os = "macos")) {
            assert!(
                journal.is_some(),
                "{:?} should have a journal",
                opts.fs_family
            );
        }
        let mut db = StateDb::open_in_memory()?;
        let first = catch_up(&mut db, &root, journal.as_deref_mut(), &opts)?;
        assert!(matches!(first.tier, Tier::FullWalk { .. }));

        fs::write(root.join("a/b/g"), b"2")?;
        for _ in 0..20 {
            let next = catch_up(&mut db, &root, journal.as_deref_mut(), &opts)?;
            if journal.is_some() {
                assert!(matches!(next.tier, Tier::Journal { .. }), "{:?}", next.tier);
            }
            if next.report.added == 1 {
                return Ok(());
            }
            // FSEvents delivers with a small delay.
            std::thread::sleep(std::time::Duration::from_millis(500));
        }
        Err("the journal never reported the new file".into())
    }

    #[test]
    fn relpath_prefix_stops_at_bad_components() {
        assert_eq!(
            Some(relpath_prefix(Path::new("a/b"))),
            RelPath::new("a/b").ok()
        );
        assert_eq!(relpath_prefix(Path::new("")), RelPath::root());
        #[cfg(unix)]
        {
            use std::os::unix::ffi::OsStrExt;
            // Not UTF-8 in the middle: the path ends there, it doesn't skip to "a/c".
            let bad = Path::new(std::ffi::OsStr::from_bytes(b"a/\xff/c"));
            assert_eq!(Some(relpath_prefix(bad)), RelPath::new("a").ok());
        }
    }
}
