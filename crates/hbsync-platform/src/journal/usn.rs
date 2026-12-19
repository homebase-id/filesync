//! Windows NTFS/ReFS USN change journal.
//!
//! Position format: `usn:<journal id hex>:<next usn>`. Each record names the folder it happened
//! in (`ParentFileReferenceNumber`), which becomes a [`Touched::DirId`]. A rename produces
//! records in both the old and the new folder.
//!
//! The journal is read with `FSCTL_READ_UNPRIVILEGED_USN_JOURNAL`, which doesn't need
//! administrator rights (Windows 10 1709+), through a handle to the sync root: any handle on
//! a volume reaches the volume's whole journal. Not through the volume's device (`\\.\C:`):
//! unelevated, that opens only without access, and the journal's controls refuse such a
//! handle (`ERROR_INVALID_FUNCTION`; filesync #604, **[verified]** on Windows 10 19045, where
//! a folder's handle opened with no access takes both). CI's runners are administrators and
//! don't show the difference.
//!
//! The handle is opened for each call and closed after it: a handle kept on a sync root would
//! keep every folder above it from being renamed (the folder of shares, above a share's
//! root). A root that is a link (a junction, a folder a volume is mounted at) has no journal
//! here: its own handle is on the volume the link is on, its files on another's.

use std::collections::HashSet;
use std::fs::File;
use std::io;
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};

use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::{
    FSCTL_QUERY_USN_JOURNAL, FSCTL_READ_UNPRIVILEGED_USN_JOURNAL, READ_USN_JOURNAL_DATA_V1,
    USN_JOURNAL_DATA_V0,
};

use super::{ChangeJournal, JournalDelta, JournalError, Touched};
use crate::{EntryKind, FileId};

// winerror.h
const ERROR_INVALID_FUNCTION: i32 = 1;
const ERROR_JOURNAL_DELETE_IN_PROGRESS: i32 = 1178;
const ERROR_JOURNAL_NOT_ACTIVE: i32 = 1179;
const ERROR_JOURNAL_ENTRY_DELETED: i32 = 1181;

#[derive(Debug)]
pub(crate) struct UsnJournal {
    /// The sync root: the way to its volume's journal ([`UsnJournal::volume`]).
    root: PathBuf,
    /// `VolumeSerialNumber` as in [`FileId::volume`].
    volume_serial: u64,
}

impl UsnJournal {
    pub(crate) fn open(root: &Path) -> io::Result<Self> {
        let meta = crate::stat(root)?;
        if meta.kind != EntryKind::Dir {
            return Err(io::Error::other(
                "the root is a link: no journal read for it",
            ));
        }
        let journal = UsnJournal {
            root: root.to_path_buf(),
            volume_serial: meta.file_id.volume,
        };
        let asked = journal.volume().and_then(|volume| query(&volume));
        asked.map_err(|e| match e {
            JournalError::Io(e) => e,
            JournalError::Unusable(msg) => io::Error::other(msg),
        })?;
        Ok(journal)
    }

    /// A handle for the journal's controls: the root's own, with no access asked, for one call.
    fn volume(&self) -> Result<File, JournalError> {
        crate::meta::open_attributes_with(&self.root, 0).map_err(JournalError::Io)
    }
}

/// The journal of the volume `volume` is a handle on.
fn query(volume: &File) -> Result<USN_JOURNAL_DATA_V0, JournalError> {
    let mut data = USN_JOURNAL_DATA_V0::default();
    let mut returned = 0u32;
    // SAFETY: out buffer is a POD struct with its size; no overlapped I/O.
    let ok = unsafe {
        DeviceIoControl(
            volume.as_raw_handle(),
            FSCTL_QUERY_USN_JOURNAL,
            std::ptr::null(),
            0,
            (&raw mut data).cast(),
            size_of::<USN_JOURNAL_DATA_V0>() as u32,
            &mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(classify(io::Error::last_os_error()));
    }
    Ok(data)
}

impl ChangeJournal for UsnJournal {
    fn now(&mut self) -> Result<String, JournalError> {
        let data = query(&self.volume()?)?;
        Ok(format!("usn:{:x}:{}", data.UsnJournalID, data.NextUsn))
    }

    /// The volume's, of a fixed size: everything written on the volume fills it.
    fn ages(&self) -> bool {
        true
    }

    /// More than half the journal's size was written since (or it is out of it already): at
    /// the pace the volume is written, it lasts about as long again as it has. A journal that
    /// can't be asked just now says nothing against it; one ahead of the journal (the volume
    /// put back from an image) is left to the next read, which finds it so.
    fn aging(&mut self, cursor: &str) -> bool {
        let Ok(data) = self.volume().and_then(|volume| query(&volume)) else {
            return false;
        };
        match parse(cursor) {
            Ok((journal_id, at)) if journal_id == data.UsnJournalID => {
                getting_old(at, data.FirstUsn, data.NextUsn, data.MaximumSize)
            }
            // Another journal's, or none of one: of no use to a catch-up as it is.
            _ => true,
        }
    }

    fn since(&mut self, cursor: &str) -> Result<JournalDelta, JournalError> {
        let (journal_id, mut start) = parse(cursor)?;
        let volume = self.volume()?;
        let data = query(&volume)?;
        if data.UsnJournalID != journal_id {
            return Err(JournalError::Unusable("USN journal was recreated".into()));
        }
        // (The first record still held: `LowestValidUsn`, asked here before, is the journal
        // instance's first ever and never moves, so a position passed by was only found by
        // the read failing, with the OS's words for it.)
        if start < data.FirstUsn {
            return Err(JournalError::Unusable("USN journal wrapped".into()));
        }
        // A position the journal hasn't reached: the volume was put back as it was earlier (an
        // image restored). Nothing after it can be read, and all of it may differ.
        if start > data.NextUsn {
            return Err(JournalError::Unusable(
                "USN journal is behind the stored position".into(),
            ));
        }
        // Read up to the end as of now; later records belong to the next catch-up.
        let end = data.NextUsn;
        // Each folder once, as the records are read: the read is of the whole volume, which
        // names the same few over and over, and each costs whoever resolves it a lookup.
        let mut seen = HashSet::new();
        let mut touched = Vec::new();
        let mut buf = vec![0u64; 64 * 1024 / 8];
        while start < end {
            let request = READ_USN_JOURNAL_DATA_V1 {
                StartUsn: start,
                ReasonMask: u32::MAX,
                ReturnOnlyOnClose: 0,
                Timeout: 0,
                BytesToWaitFor: 0,
                UsnJournalID: journal_id,
                MinMajorVersion: 2,
                MaxMajorVersion: 3,
            };
            let mut returned = 0u32;
            // SAFETY: in/out buffers with their sizes; no overlapped I/O.
            let ok = unsafe {
                DeviceIoControl(
                    volume.as_raw_handle(),
                    FSCTL_READ_UNPRIVILEGED_USN_JOURNAL,
                    (&raw const request).cast(),
                    size_of::<READ_USN_JOURNAL_DATA_V1>() as u32,
                    buf.as_mut_ptr().cast(),
                    (buf.len() * 8) as u32,
                    &mut returned,
                    std::ptr::null_mut(),
                )
            };
            if ok == 0 {
                return Err(classify(io::Error::last_os_error()));
            }
            // SAFETY: the buffer holds `returned` initialized bytes.
            let bytes =
                unsafe { std::slice::from_raw_parts(buf.as_ptr().cast::<u8>(), returned as usize) };
            let next = i64::from_le_bytes(field(bytes, 0)?);
            parse_records(&bytes[8..], self.volume_serial, &mut seen, &mut touched)?;
            if next <= start {
                break;
            }
            start = next;
        }
        Ok(JournalDelta {
            touched,
            rescan_all: false,
            cursor: format!("usn:{journal_id:x}:{start}"),
        })
    }
}

/// Whether the position `at` is getting old in a journal of `size` bytes at most that holds
/// `first..next`: below `first` (passed by already), or more than half a journal behind
/// `next` (a position is a byte offset into all the journal ever held).
fn getting_old(at: i64, first: i64, next: i64, size: u64) -> bool {
    at < first || u64::try_from(next.saturating_sub(at)).is_ok_and(|behind| behind > size / 2)
}

fn parse(cursor: &str) -> Result<(u64, i64), JournalError> {
    let bad = || JournalError::Unusable(format!("not a USN position: {cursor:?}"));
    let rest = cursor.strip_prefix("usn:").ok_or_else(bad)?;
    let (id, usn) = rest.split_once(':').ok_or_else(bad)?;
    Ok((
        u64::from_str_radix(id, 16).map_err(|_| bad())?,
        usn.parse().map_err(|_| bad())?,
    ))
}

fn field<const N: usize>(bytes: &[u8], at: usize) -> Result<[u8; N], JournalError> {
    bytes
        .get(at..at + N)
        .and_then(|s| s.try_into().ok())
        .ok_or_else(|| JournalError::Unusable("truncated USN record".into()))
}

/// Parses `USN_RECORD_V2` / `V3` records into the folders they happened in.
fn parse_records(
    mut bytes: &[u8],
    volume: u64,
    seen: &mut HashSet<FileId>,
    out: &mut Vec<Touched>,
) -> Result<(), JournalError> {
    while bytes.len() >= 8 {
        let len = u32::from_le_bytes(field(bytes, 0)?) as usize;
        if len < 8 || len > bytes.len() {
            // What the rest of the chunk names would be passed over.
            return Err(JournalError::Unusable("truncated USN record".into()));
        }
        let record = &bytes[..len];
        let major = u16::from_le_bytes(field(record, 4)?);
        let (parent, attrs, file) = match major {
            2 => (
                u128::from(u64::from_le_bytes(field(record, 16)?)),
                u32::from_le_bytes(field(record, 52)?),
                u128::from(u64::from_le_bytes(field(record, 8)?)),
            ),
            3 => (
                u128::from_le_bytes(field(record, 24)?),
                u32::from_le_bytes(field(record, 68)?),
                u128::from_le_bytes(field(record, 8)?),
            ),
            _ => {
                return Err(JournalError::Unusable(format!(
                    "USN record version {major}"
                )));
            }
        };
        // A folder's own record (created, renamed): rescan it too, in case it's the root of
        // something we only know by id.
        let own = (attrs & FILE_ATTRIBUTE_DIRECTORY != 0).then_some(file);
        for file in [Some(parent), own].into_iter().flatten() {
            let id = FileId { volume, file };
            if seen.insert(id) {
                out.push(Touched::DirId(id));
            }
        }
        bytes = &bytes[len..];
    }
    Ok(())
}

fn classify(err: io::Error) -> JournalError {
    match err.raw_os_error() {
        Some(
            ERROR_JOURNAL_ENTRY_DELETED
            | ERROR_JOURNAL_NOT_ACTIVE
            | ERROR_JOURNAL_DELETE_IN_PROGRESS
            | ERROR_INVALID_FUNCTION,
        ) => JournalError::Unusable(err.to_string()),
        _ => JournalError::Io(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    type R = Result<(), Box<dyn std::error::Error>>;

    /// A position is getting old once more than half a journal was written since, or the
    /// journal has passed it by.
    #[test]
    fn a_position_half_a_journal_behind_is_getting_old() {
        let size = 1_000;
        assert!(!getting_old(5_000, 4_200, 5_000, size), "the newest");
        assert!(!getting_old(4_500, 4_200, 5_000, size), "half behind");
        assert!(getting_old(4_499, 4_200, 5_000, size), "more than half");
        assert!(getting_old(4_100, 4_200, 5_000, size), "passed by");
        // A journal not yet at its size: what it holds says nothing, how far behind does.
        assert!(!getting_old(10, 0, 400, size));
        assert!(
            !getting_old(6_000, 4_200, 5_000, size),
            "ahead of the journal"
        );
        assert!(!getting_old(0, 0, 0, 0), "an empty journal");
        assert!(getting_old(i64::MIN, 0, i64::MAX, u64::MAX));
        assert!(!getting_old(i64::MAX, 0, i64::MIN, 0));
    }

    /// A real journal's positions: the newest isn't getting old; another journal's is; one the
    /// journal no longer holds is, and can't be read from ("wrapped").
    #[test]
    fn a_real_journals_positions_get_old() -> R {
        let dir = tempfile::tempdir()?;
        let Some(mut journal) = journal_of(dir.path())? else {
            return Ok(());
        };
        assert!(journal.ages());
        let now = journal.now()?;
        assert!(!journal.aging(&now));
        let (id, _) = parse(&now)?;
        assert!(journal.aging(&format!("usn:{:x}:0", id ^ 1)), "another's");
        let first = query(&journal.volume()?)?.FirstUsn;
        if first > 0 {
            let gone = format!("usn:{id:x}:{}", first - 1);
            assert!(journal.aging(&gone));
            let err = journal.since(&gone).expect_err("passed by");
            assert!(
                matches!(&err, JournalError::Unusable(why) if why.contains("wrapped")),
                "{err}"
            );
        }
        Ok(())
    }

    /// The journal for `root`; none where its file system has none (FAT) or its volume's isn't
    /// active (a new data volume). Not getting it for any other reason fails the test.
    fn journal_of(root: &Path) -> Result<Option<UsnJournal>, Box<dyn std::error::Error>> {
        if !crate::fskind::detect(root)?.supports_journal() {
            return Ok(None);
        }
        let not_active = format!("os error {ERROR_JOURNAL_NOT_ACTIVE}");
        match UsnJournal::open(root) {
            Err(e) if e.to_string().contains(&not_active) => {
                eprintln!("no active USN journal: {e}");
                Ok(None)
            }
            opened => Ok(Some(opened?)),
        }
    }

    #[test]
    fn records_name_the_changed_folders() -> R {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let Some(mut journal) = journal_of(root)? else {
            return Ok(());
        };
        fs::create_dir(root.join("sub"))?;
        let cursor = journal.now()?;
        fs::write(root.join("sub").join("new.txt"), b"x")?;
        let delta = journal.since(&cursor)?;
        let sub_id = crate::stat(&root.join("sub"))?.file_id;
        assert!(
            delta.touched.contains(&Touched::DirId(sub_id)),
            "{:?}",
            delta.touched
        );
        assert_ne!(delta.cursor, cursor);
        // Nothing new since the returned cursor touches "sub".
        let again = journal.since(&delta.cursor)?;
        assert!(!again.touched.contains(&Touched::DirId(sub_id)));
        Ok(())
    }

    /// A move between two folders names both, however deep below the root the handle is on.
    #[test]
    fn a_move_names_the_folder_it_left_and_the_one_it_came_to() -> R {
        let dir = tempfile::tempdir()?;
        let root = dir.path();
        let Some(mut journal) = journal_of(root)? else {
            return Ok(());
        };
        let (from, to) = (root.join("from").join("deep"), root.join("to"));
        fs::create_dir_all(&from)?;
        fs::create_dir(&to)?;
        fs::write(from.join("f.txt"), b"x")?;
        let cursor = journal.now()?;
        fs::rename(from.join("f.txt"), to.join("f.txt"))?;
        let delta = journal.since(&cursor)?;
        for folder in [&from, &to] {
            let id = crate::stat(folder)?.file_id;
            assert!(
                delta.touched.contains(&Touched::DirId(id)),
                "{folder:?}: {:?}",
                delta.touched
            );
        }
        Ok(())
    }

    /// A folder above the root is renamed while its journal is there: no handle is kept on
    /// the root between calls (the folder of shares, above a share's root).
    #[test]
    fn a_folder_above_the_root_is_renamed_while_the_journal_is_open() -> R {
        let dir = tempfile::tempdir()?;
        let root = dir.path().join("above").join("root");
        fs::create_dir_all(&root)?;
        let Some(mut journal) = journal_of(&root)? else {
            return Ok(());
        };
        journal.now()?;
        fs::rename(dir.path().join("above"), dir.path().join("renamed"))?;
        Ok(())
    }

    /// A root that is a link has no journal: its files are on whatever volume it leads to.
    #[test]
    fn a_root_that_is_a_junction_has_no_journal() -> R {
        let dir = tempfile::tempdir()?;
        let (folder, link) = (dir.path().join("folder"), dir.path().join("link"));
        fs::create_dir(&folder)?;
        if journal_of(&folder)?.is_none() {
            return Ok(());
        }
        // (A junction needs no privilege, as a symbolic link does.)
        let made = std::process::Command::new("cmd")
            .args(["/c", "mklink", "/J"])
            .args([&link, &folder])
            .output()?;
        assert!(made.status.success(), "{made:?}");
        assert!(UsnJournal::open(&link).is_err());
        Ok(())
    }

    /// A position the journal hasn't reached (the volume put back from an image) reads as
    /// unusable, not as nothing changed.
    #[test]
    fn a_position_ahead_of_the_journal_is_unusable() -> R {
        let dir = tempfile::tempdir()?;
        let Some(mut journal) = journal_of(dir.path())? else {
            return Ok(());
        };
        let now = journal.now()?;
        let (id, next) = parse(&now)?;
        let ahead = format!("usn:{id:x}:{}", next + (1 << 40));
        let err = journal.since(&ahead).expect_err("ahead of the journal");
        assert!(matches!(err, JournalError::Unusable(_)));
        Ok(())
    }

    #[test]
    fn a_record_cut_short_is_unusable() {
        // A length of 4: less than a record's own header.
        let bytes = [4u8, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let read = parse_records(&bytes, 1, &mut HashSet::new(), &mut Vec::new());
        assert!(matches!(read, Err(JournalError::Unusable(_))));
    }

    #[test]
    fn foreign_journal_id_is_unusable() -> R {
        let dir = tempfile::tempdir()?;
        let Some(mut journal) = journal_of(dir.path())? else {
            return Ok(());
        };
        let err = journal.since("usn:1:0").expect_err("different journal id");
        assert!(matches!(err, JournalError::Unusable(_)));
        Ok(())
    }
}
