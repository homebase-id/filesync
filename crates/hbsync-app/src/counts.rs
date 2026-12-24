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

impl Counts {
    /// Whether every folder's verdict is [`Verdict::Match`], of one folder at least: with
    /// none synced, nothing was checked.
    pub fn all_match(&self) -> bool {
        !self.folders.is_empty() && self.folders.iter().all(|f| f.verdict == Verdict::Match)
    }
}

/// The files in an account's Recently deleted; `None`: its state DB can't be read.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct DeletedCount {
    pub identity: Identity,
    pub files: Option<u64>,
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
    /// What the counts come to ([`FolderCounts::new`] works it out).
    pub verdict: Verdict,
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
    /// What both sides last agreed on.
    pub synced: Tally,
    /// What is live in the folder's part of the drive, what this computer's rules leave
    /// there included.
    pub cloud: Tally,
    /// Items still to sync, as the status counts them.
    pub waiting: u64,
    /// What the last scan saw in the folder: read only where the folder now doesn't count
    /// as what is in sync does (the scan's rows are read whole for it).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scanned: Option<Tally>,
}

/// What a folder's counts come to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Verdict {
    /// The folder here, what is in sync and its part of the cloud count the same, and
    /// nothing waits.
    Match,
    /// They count the same, but items are still to sync (a file changed in place, a delete
    /// to review).
    Waiting,
    /// They don't count the same.
    Differ,
    /// A count is missing, or short: folders here couldn't be listed.
    Unknown,
}

impl FolderCounts {
    /// The folder `f` with its counts, and what they come to.
    fn new(
        f: &FolderStatus,
        here: Option<OnDisk>,
        recorded: Option<OnRecord>,
        problems: Vec<String>,
    ) -> FolderCounts {
        let verdict = match (&here, &recorded) {
            (Some(here), Some(r)) if here.unreadable == 0 => {
                let same = here.syncs == r.synced && r.cloud == r.synced;
                match (same, r.waiting) {
                    (true, 0) => Verdict::Match,
                    (true, _) => Verdict::Waiting,
                    (false, _) => Verdict::Differ,
                }
            }
            _ => Verdict::Unknown,
        };
        FolderCounts {
            identity: f.identity.clone(),
            path: f.path.clone(),
            sharer: f.sharer.clone(),
            what: f.what(),
            verdict,
            here,
            recorded,
            problems,
        }
    }

    /// The counts as `hbsync status --counts` prints them.
    pub fn lines(&self) -> Vec<String> {
        let tally = |t: Tally| {
            let files = words::counted(t.files, "file");
            format!("{files}, {}", words::counted(t.folders, "folder"))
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
        // (In characters, as the padding counts: a sharer's name needn't be ASCII.)
        let width = rows.iter().map(|(label, _)| label.chars().count());
        let width = width.max().unwrap_or(0);
        let mut out = vec![format!("{}: {}", self.what, self.path.display())];
        out.extend(
            rows.iter()
                .map(|(label, t)| format!("  {label:width$} {}", tally(*t))),
        );
        let scanned = self.recorded.and_then(|r| r.scanned);
        if let (Some(here), Some(scanned)) = (&self.here, scanned)
            && here.syncs != scanned
        {
            out.push(format!("  the last scan saw {} here", tally(scanned)));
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
                    "{} that can't sync (links, special files, names your Homebase cloud \
                     doesn't take)",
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
        let waiting = self.recorded.map_or(0, |r| r.waiting);
        let not_synced = || format!("{} not synced yet", words::counted(waiting, "item"));
        out.push(match self.verdict {
            Verdict::Match => "  The counts match.".to_owned(),
            Verdict::Waiting => format!("  The counts match, with {}.", not_synced()),
            Verdict::Differ if waiting > 0 => format!("  The counts differ: {}.", not_synced()),
            Verdict::Differ => "  The counts differ.".to_owned(),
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
    let deleted = |identity: &Identity| -> Option<u64> {
        let db = paths.account_db(identity);
        let mut reader = AccountReader::open(&db, identity).ok()??;
        reader.removed_files().ok()
    };
    let recently_deleted = status
        .accounts
        .iter()
        .map(|a| DeletedCount {
            identity: a.identity.clone(),
            files: deleted(&a.identity),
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
    let recorded = match recorded(db, f, here.as_ref()) {
        Ok(recorded) => Some(recorded),
        Err(why) => {
            problems.push(format!("its sync state can't be read: {why}"));
            None
        }
    };
    FolderCounts::new(f, here, recorded, problems)
}

/// The folder as the state DB at `db` has it; what its last scan saw only where `here`,
/// the folder now, doesn't count as what is in sync does.
fn recorded(db: &Path, f: &FolderStatus, here: Option<&OnDisk>) -> Result<OnRecord, String> {
    let mut reader = AccountReader::open(db, &f.identity)
        .map_err(|e| e.to_string())?
        .ok_or("it has none yet")?;
    let counted = reader
        .counted(&f.path)
        .map_err(|e| e.to_string())?
        .ok_or("the folder isn't in it")?;
    let scanned = match here {
        Some(here) if here.syncs != counted.synced => {
            reader.scanned(&f.path).map_err(|e| e.to_string())?
        }
        _ => None,
    };
    Ok(OnRecord {
        synced: counted.synced,
        cloud: counted.drive,
        waiting: counted.waiting,
        scanned,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counts(here: Tally, recorded: OnRecord) -> FolderCounts {
        let anna = Identity::new("anna.example.com");
        let folder = FolderStatus::new(&anna, Path::new("/home/anna/Homebase"));
        let here = OnDisk {
            syncs: here,
            ..OnDisk::default()
        };
        FolderCounts::new(&folder, Some(here), Some(recorded), Vec::new())
    }

    fn tally(files: u64, folders: u64) -> Tally {
        Tally { files, folders }
    }

    fn last_line(counts: &FolderCounts) -> String {
        counts.lines().pop().unwrap_or_default()
    }

    /// The counts match when the folder here, what is in sync and its part of the cloud
    /// count the same and nothing waits; they are printed side by side, with what differs.
    #[test]
    fn the_counts_say_whether_they_match() {
        let same = OnRecord {
            synced: tally(1200, 1),
            cloud: tally(1200, 1),
            waiting: 0,
            scanned: None,
        };
        let matching = counts(tally(1200, 1), same);
        assert_eq!(matching.verdict, Verdict::Match);
        let what = matching.what.clone();
        assert_eq!(
            matching.lines(),
            [
                format!("{what}: /home/anna/Homebase").as_str(),
                "  on this computer:       1,200 files, 1 folder",
                "  in your Homebase cloud: 1,200 files, 1 folder",
                "  in sync:                1,200 files, 1 folder",
                "  The counts match.",
            ]
        );
        // The same counts with an item waiting (a file changed in place): said so.
        let waiting = OnRecord { waiting: 1, ..same };
        let edited = counts(tally(1200, 1), waiting);
        assert_eq!(edited.verdict, Verdict::Waiting);
        assert_eq!(
            last_line(&edited),
            "  The counts match, with 1 item not synced yet."
        );
        // A file here the last scan didn't see yet, and one waiting.
        let unscanned = OnRecord {
            scanned: Some(tally(1200, 1)),
            ..waiting
        };
        let mut behind = counts(tally(1201, 1), unscanned);
        behind.here = behind.here.map(|h| OnDisk {
            ignored: 2,
            unsyncable: 1,
            ..h
        });
        assert_eq!(behind.verdict, Verdict::Differ);
        assert_eq!(
            behind.lines()[4..],
            [
                "  the last scan saw 1,200 files, 1 folder here",
                "  not counted here: 2 ignored or junk (kept on this computer only), 1 that \
                 can't sync (links, special files, names your Homebase cloud doesn't take)",
                "  The counts differ: 1 item not synced yet.",
            ]
        );
        // More in the cloud than in sync, nothing waiting: it differs, and says no more.
        let cloud = tally(1203, 1);
        let more = counts(tally(1200, 1), OnRecord { cloud, ..same });
        assert_eq!(last_line(&more), "  The counts differ.");
        // A folder that couldn't be read leaves the count here short: not compared.
        let folder = FolderStatus::new(&more.identity, &more.path);
        let short = OnDisk {
            syncs: tally(1200, 1),
            unreadable: 1,
            ..OnDisk::default()
        };
        let unread = FolderCounts::new(&folder, Some(short), Some(same), Vec::new());
        assert_eq!(unread.verdict, Verdict::Unknown);
        // What another identity shares is named as theirs.
        let mut shared = counts(tally(1, 0), same);
        shared.sharer = Some(Identity::new("jörg.example.com"));
        let lines = shared.lines();
        assert!(lines[2].starts_with("  shared by jörg.example.com: 1,200 files"));
        // The numbers line up, whatever the name is in bytes.
        let column = |line: &str| line.chars().position(|c| c.is_ascii_digit());
        assert_eq!(column(&lines[1]), column(&lines[2]));
        assert_eq!(column(&lines[2]), column(&lines[3]));
        // The verdict is in the JSON, for one who checks by script.
        let json = serde_json::to_value(&edited).unwrap_or_default();
        assert_eq!(json["verdict"], "waiting");
        assert!(json["recorded"].get("scanned").is_none(), "{json}");
    }

    /// A folder with no state DB is counted where it is, and says why it can't be compared;
    /// so does its account's Recently deleted, which isn't left out.
    #[test]
    fn a_folder_without_its_db_is_counted_here_alone() -> std::io::Result<()> {
        let dir = tempfile::tempdir()?;
        let paths = Paths::under(dir.path());
        let root = dir.path().join("Homebase");
        std::fs::create_dir(&root)?;
        std::fs::write(root.join("a.txt"), b"a")?;
        let anna = Identity::new("anna.example.com");
        let status = DaemonStatus {
            version: String::new(),
            accounts: vec![crate::protocol::AccountStatus::new(&anna)],
            folders: vec![FolderStatus::new(&anna, &root)],
        };
        let got = count(&paths, &status);
        let [folder] = &got.folders[..] else {
            panic!("{got:?}");
        };
        assert_eq!(folder.here.map(|h| h.syncs), Some(tally(1, 0)));
        assert_eq!(folder.recorded, None);
        assert_eq!(folder.verdict, Verdict::Unknown);
        assert_eq!(last_line(folder), "  The counts can't be compared.");
        assert!(!got.all_match());
        // No folder at all: nothing checked, so no match either.
        let none = Counts {
            folders: Vec::new(),
            recently_deleted: Vec::new(),
        };
        assert!(!none.all_match());
        let deleted = DeletedCount {
            identity: anna,
            files: None,
        };
        assert_eq!(got.recently_deleted, [deleted]);
        Ok(())
    }
}
