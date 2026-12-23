//! `hbsync status --counts`: each synced folder counted where it is and as the account's
//! state DB has it, to tell at a glance whether what is on this computer is what is in the
//! cloud (docs/spec/daemon.md, "Counts").
//!
//! Run by the one who asks, not by the daemon: the folder is walked once (a listing per
//! folder, no file opened) with the rules its runner syncs it with, and the DB is read
//! through a connection that only reads. Nothing is written, here or in the folder, and
//! nothing is asked of the server: the cloud's count is the client's own copy of the drive,
//! as the feed last brought it.

use std::path::{Path, PathBuf};

use hbsync_engine::root::AccountReader;
use hbsync_local::OnDisk;
use hbsync_types::activity::Tally;
use serde::Serialize;

use crate::protocol::{DaemonStatus, FolderStatus};
use crate::{Identity, Paths, RootKind, words};

/// Every folder's counts, and each account's Recently deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Counts {
    pub folders: Vec<FolderCounts>,
    pub recently_deleted: Vec<DeletedCount>,
}

/// The files in an account's Recently deleted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeletedCount {
    pub identity: Identity,
    pub files: u64,
}

/// One synced folder, counted.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FolderCounts {
    pub identity: Identity,
    pub path: PathBuf,
    /// Whose drive it is of, when not the account's own.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sharer: Option<Identity>,
    /// Which part of the drive it holds, as the status names it ([`FolderStatus::what`]).
    pub what: String,
    /// What is in the folder now; `None`: its ignore rules can't be read.
    pub here: Option<OnDisk>,
    /// What the state DB has of it; `None`: it can't be read.
    pub recorded: Option<OnRecord>,
    /// Why a count is missing.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub problems: Vec<String>,
}

/// A folder as the account's state DB has it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize)]
pub struct OnRecord {
    /// What the last scan saw in the folder.
    pub scanned: Tally,
    /// What both sides last agreed on.
    pub synced: Tally,
    /// What is live in the folder's part of the drive, what this computer's rules leave
    /// there included.
    pub cloud: Tally,
    /// Items still to sync, as the status counts them.
    pub waiting: u64,
}

/// What a folder's counts come to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verdict {
    /// The folder here, what is in sync and its part of the cloud count the same, with
    /// nothing waiting and nothing left uncounted.
    Match,
    /// They don't, `waiting` items still to sync.
    Differ { waiting: u64 },
    /// A count is missing.
    Unknown,
}

impl FolderCounts {
    pub fn verdict(&self) -> Verdict {
        let (Some(here), Some(r)) = (&self.here, &self.recorded) else {
            return Verdict::Unknown;
        };
        let same = here.syncs == r.synced && r.cloud == r.synced;
        match same && here.unreadable == 0 && r.waiting == 0 {
            true => Verdict::Match,
            false => Verdict::Differ { waiting: r.waiting },
        }
    }

    pub fn matches(&self) -> bool {
        self.verdict() == Verdict::Match
    }

    /// The counts as `hbsync status --counts` prints them.
    pub fn lines(&self) -> Vec<String> {
        let tally = |t: Tally| {
            let (files, folders) = (
                words::counted(t.files, "file"),
                words::counted(t.folders, "folder"),
            );
            format!("{files}, {folders}")
        };
        let cloud = match &self.sharer {
            Some(sharer) => format!("shared by {sharer}:"),
            None => "in your Homebase cloud:".to_owned(),
        };
        let mut rows: Vec<(&str, Tally)> = Vec::new();
        if let Some(here) = &self.here {
            rows.push(("on this computer:", here.syncs));
        }
        if let Some(r) = &self.recorded {
            rows.push((&cloud, r.cloud));
            rows.push(("in sync:", r.synced));
        }
        let width = rows.iter().map(|(label, _)| label.len()).max().unwrap_or(0);
        let mut out = vec![format!("{}: {}", self.what, self.path.display())];
        out.extend(
            rows.iter()
                .map(|(label, t)| format!("  {label:width$} {}", tally(*t))),
        );
        if let (Some(here), Some(r)) = (&self.here, &self.recorded)
            && here.syncs != r.scanned
        {
            out.push(format!(
                "  the last scan saw {} here: it is scanned again as it changes",
                tally(r.scanned)
            ));
        }
        if let Some(here) = &self.here {
            let mut left_out = Vec::new();
            if here.ignored > 0 {
                left_out.push(format!(
                    "{} ignored or junk (kept on this computer only)",
                    words::count(here.ignored)
                ));
            }
            if here.unsyncable > 0 {
                left_out.push(format!(
                    "{} that never sync (links, special files)",
                    words::count(here.unsyncable)
                ));
            }
            if !left_out.is_empty() {
                out.push(format!("  not counted here: {}", left_out.join(", ")));
            }
            if here.unreadable > 0 {
                out.push(format!(
                    "  {} couldn't be read: what is in them isn't counted",
                    words::counted(here.unreadable, "folder")
                ));
            }
        }
        out.extend(self.problems.iter().map(|why| format!("  {why}")));
        out.push(match self.verdict() {
            Verdict::Match => "  The counts match.".to_owned(),
            Verdict::Differ { waiting: 0 } => "  The counts differ.".to_owned(),
            Verdict::Differ { waiting } => format!(
                "  The counts differ: {} not synced yet.",
                words::counted(waiting, "item")
            ),
            Verdict::Unknown => "  The counts can't be compared.".to_owned(),
        });
        out
    }
}

/// Every folder of `status` counted, one after the other, and each of its accounts' Recently
/// deleted. Costs a walk of each folder; a folder whose rules or DB can't be read says why
/// and is counted as far as it can be.
pub fn count(paths: &Paths, status: &DaemonStatus) -> Counts {
    let folders = status
        .folders
        .iter()
        .map(|f| folder(paths, status, f))
        .collect();
    let recently_deleted = status
        .accounts
        .iter()
        .filter_map(|a| {
            let db = paths.account_db(&a.identity);
            let mut reader = AccountReader::open(&db, &a.identity).ok()??;
            let files = reader.removed_files().ok()?;
            Some(DeletedCount {
                identity: a.identity.clone(),
                files,
            })
        })
        .collect();
    Counts {
        folders,
        recently_deleted,
    }
}

fn folder(paths: &Paths, status: &DaemonStatus, f: &FolderStatus) -> FolderCounts {
    // A folder beside the account's main one knows the folder of shares by that one's
    // record, as its runner does.
    let main = (f.kind != RootKind::Main)
        .then(|| status.folders.iter().find(|m| is_main_of(m, f)))
        .flatten()
        .map(|m| m.path.as_path());
    let db = match &f.sharer {
        Some(sharer) => paths.shared_db(&f.identity, sharer),
        None => paths.account_db(&f.identity),
    };
    folder_at(&db, f, main)
}

fn is_main_of(main: &FolderStatus, f: &FolderStatus) -> bool {
    main.is_main() && main.identity == f.identity
}

/// The folder `f` counted, its state DB at `db` (the account's own, or the one of what its
/// sharer shares) and the account's main folder at `main` where `f` is a folder beside it:
/// walked with the rules its runner syncs it with.
pub fn folder_at(db: &Path, f: &FolderStatus, main: Option<&Path>) -> FolderCounts {
    let mut problems = Vec::new();
    // By case as its engine found the folder's volume, which the daemon tells: nothing is
    // probed (or written) here. One that hasn't said is taken as the OS' usual.
    let case_insensitive = f
        .case_insensitive
        .unwrap_or(hbsync_engine::CASE_INSENSITIVE_OS);
    let here = match crate::runner::load_filter(&f.path, case_insensitive, main) {
        Ok(filter) => Some(hbsync_local::count(&f.path, &filter)),
        Err(e) => {
            problems.push(format!("not counted on this computer: {e}"));
            None
        }
    };
    let recorded = match recorded(db, f) {
        Ok(recorded) => Some(recorded),
        Err(why) => {
            problems.push(format!("its sync state can't be read: {why}"));
            None
        }
    };
    FolderCounts {
        identity: f.identity.clone(),
        path: f.path.clone(),
        sharer: f.sharer.clone(),
        what: f.what(),
        here,
        recorded,
        problems,
    }
}

/// The folder as the state DB at `db` has it.
fn recorded(db: &Path, f: &FolderStatus) -> Result<OnRecord, String> {
    let counted = AccountReader::open(db, &f.identity)
        .map_err(|e| e.to_string())?
        .ok_or("it has none yet")?
        .counted(&f.path)
        .map_err(|e| e.to_string())?
        .ok_or("the folder isn't in it")?;
    Ok(OnRecord {
        scanned: counted.seen,
        synced: counted.synced,
        cloud: counted.drive,
        waiting: counted.waiting,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(here: Tally, recorded: OnRecord) -> FolderCounts {
        FolderCounts {
            identity: Identity::new("anna.example.com"),
            path: PathBuf::from("/home/anna/Homebase"),
            sharer: None,
            what: "anna.example.com".to_owned(),
            here: Some(OnDisk {
                syncs: here,
                ..OnDisk::default()
            }),
            recorded: Some(recorded),
            problems: Vec::new(),
        }
    }

    fn tally(files: u64, folders: u64) -> Tally {
        Tally { files, folders }
    }

    fn status_of(identity: &Identity, path: &Path) -> DaemonStatus {
        DaemonStatus {
            version: String::new(),
            accounts: Vec::new(),
            folders: vec![FolderStatus::new(identity, path)],
        }
    }

    /// The counts match when the folder here, what is in sync and its part of the cloud
    /// count the same and nothing waits; they are printed side by side, with what differs.
    #[test]
    fn the_counts_say_whether_they_match() {
        let same = OnRecord {
            scanned: tally(1200, 1),
            synced: tally(1200, 1),
            cloud: tally(1200, 1),
            waiting: 0,
        };
        let matching = counts(tally(1200, 1), same);
        assert!(matching.matches());
        assert_eq!(
            matching.lines(),
            [
                "anna.example.com: /home/anna/Homebase",
                "  on this computer:       1,200 files, 1 folder",
                "  in your Homebase cloud: 1,200 files, 1 folder",
                "  in sync:                1,200 files, 1 folder",
                "  The counts match.",
            ]
        );
        // A file here the last scan didn't see yet, and one waiting.
        let mut behind = counts(tally(1201, 1), OnRecord { waiting: 1, ..same });
        behind.here = behind.here.map(|h| OnDisk {
            ignored: 2,
            unsyncable: 1,
            ..h
        });
        assert!(!behind.matches());
        assert_eq!(
            behind.lines()[4..],
            [
                "  the last scan saw 1,200 files, 1 folder here: it is scanned again as it changes",
                "  not counted here: 2 ignored or junk (kept on this computer only), \
                 1 that never sync (links, special files)",
                "  The counts differ: 1 item not synced yet.",
            ]
        );
        // More in the cloud than in sync, nothing waiting: it differs, and says no more.
        let more = counts(
            tally(1200, 1),
            OnRecord {
                cloud: tally(1203, 1),
                ..same
            },
        );
        assert_eq!(
            more.lines().last().map(String::as_str),
            Some("  The counts differ.")
        );
        // A folder that couldn't be read leaves the count here short: no match.
        let mut unread = counts(tally(1200, 1), same);
        unread.here = unread.here.map(|h| OnDisk { unreadable: 1, ..h });
        assert!(!unread.matches());
        // What another identity shares is named as theirs.
        let mut shared = counts(tally(1, 0), same);
        shared.sharer = Some(Identity::new("tom.example.com"));
        assert!(shared.lines()[2].starts_with("  shared by tom.example.com:"));
    }

    /// A folder with no state DB is counted where it is, and says why it can't be compared.
    #[test]
    fn a_folder_without_its_db_is_counted_here_alone() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::under(dir.path());
        let root = dir.path().join("Homebase");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("a.txt"), b"a")?;
        let anna = Identity::new("anna.example.com");
        let got = count(&paths, &status_of(&anna, &root));
        let [folder] = &got.folders[..] else {
            panic!("{got:?}");
        };
        assert_eq!(folder.here.map(|h| h.syncs), Some(tally(1, 0)));
        assert_eq!(folder.recorded, None);
        assert_eq!(
            folder.lines().last().map(String::as_str),
            Some("  The counts can't be compared.")
        );
        assert!(got.recently_deleted.is_empty());
        Ok(())
    }
}
