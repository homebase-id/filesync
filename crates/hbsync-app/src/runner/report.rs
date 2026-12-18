//! A finished sync as people see it: its conflicts and failures worded, the held deletes, and
//! the folder's status after it.

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::time::{Duration, Instant};

use hbsync_engine::exec::Skip;
use hbsync_engine::{Conflict, Engine, Op, SyncReport, Unread};
use hbsync_local::{IGNORE_FILE, STATE_DIR, ScanReport, SkipReason, SkippedRule};
use hbsync_state::StateError;
use hbsync_types::NodeId;

use crate::protocol::{FolderStatus, HeldDeletes, LastSync, Note, State};

/// Entries kept in [`FolderStatus::recent`] and [`crate::protocol::AccountStatus::recent`].
const RECENT: usize = 50;
/// Paths shown for held deletes.
const EXAMPLES: usize = 10;

/// A stale skip is told when it keeps coming back this long: something holds it back that the
/// plan can't see (a file written all the time, one this device can't read).
const STALLED_FOR: Duration = Duration::from_secs(600);
/// ...and at least this often within that time.
const STALLED_SKIPS: u32 = 3;

/// Each conflict, failure, told skip and told file that can't be read (`skips`, `unread`:
/// [`Stalled::told`]) of `report`, worded for people.
pub(super) fn notes(
    engine: &mut Engine,
    report: &SyncReport,
    skips: &[&(Op, Skip)],
    unread: &[&Unread],
) -> Result<Vec<String>, StateError> {
    let mut notes = Vec::new();
    for c in &report.conflicts {
        notes.push(describe_conflict(engine, c)?);
    }
    let failed = report.failed.iter().map(|(op, why)| (op, why.as_str()));
    // Refused before and not sent again: worded as when it was, so it is told once.
    let refused = report.refused.iter().map(|(op, why)| (op, why.as_str()));
    let skipped = skips.iter().map(|(op, why)| (op, why.as_str()));
    for (op, why) in failed.chain(refused).chain(skipped) {
        let path = engine.path_of(op.node())?.unwrap_or_else(|| "?".into());
        notes.push(format!("{path}: {} ({why})", op.kind()));
    }
    // A file that can't be read yet, which other changes wait for (sync semantics §6.3).
    for (path, why) in &report.waiting {
        notes.push(format!(
            "{path}: can't be read yet ({why}), so changes around it wait till it can"
        ));
    }
    notes.extend(unread_notes(unread));
    // What a delete left aside that this folder can't place (sync semantics §8a): told, kept.
    if !report.left_aside.is_empty() {
        notes.push(format!(
            "{}: left aside, as this device can't tell where they belong; look at them, and \
             delete by hand what isn't needed",
            listed(&report.left_aside)
        ));
    }
    if report.full {
        notes.push(
            "Homebase is out of storage: new and changed files wait until there is room".into(),
        );
    }
    Ok(notes)
}

/// What `report` says to the schedule of the files it couldn't read
/// ([`Schedule::unread`](super::schedule::Schedule::unread)): how those it read in vain
/// stand to `before`, the ones of the sync before (which they replace), and whether it left
/// any as too young to read.
pub(super) fn unread_since(
    report: &SyncReport,
    before: &mut HashSet<NodeId>,
) -> (super::schedule::Reread, bool) {
    use super::schedule::Reread as Since;
    let now: HashSet<NodeId> = report.unread.iter().map(|u| u.node).collect();
    let since = match now.is_empty() {
        true => Since::None,
        false if now.is_subset(before) => Since::Same,
        false => Since::New,
    };
    *before = now;
    (since, !report.young.is_empty())
}

/// The files `unread` that nothing else waits for and that still can't be read after a while,
/// worded: a note a reason, however many files (a folder of them is one line, not hundreds).
fn unread_notes(unread: &[&Unread]) -> Vec<String> {
    let mut by_why: Vec<(&str, Vec<&str>)> = Vec::new();
    for file in unread {
        match by_why.iter_mut().find(|(why, _)| *why == file.why) {
            Some((_, paths)) => paths.push(&file.path),
            None => by_why.push((&file.why, vec![&file.path])),
        }
    }
    (by_why.iter())
        .map(|(why, paths)| {
            let (it, is) = match paths.len() {
                1 => ("it", "isn't"),
                _ => ("they", "aren't"),
            };
            format!(
                "{}: can't be read ({why}), so {it} {is} synced till {it} can be",
                listed(paths)
            )
        })
        .collect()
}

/// Where what changed in a read-only folder moved out to (sync semantics §13), worded: each
/// time it moves (an event, never told only once as a lasting note is), by where it went, the
/// first few named.
///
/// `writes_to`: the folder writes to what `writes_to` shares with the account for editing,
/// so what moved out is what couldn't go to them: said so, as the folder isn't read-only as a
/// whole.
pub(super) fn moved_out_notes(
    report: &SyncReport,
    writes_to: Option<&crate::Identity>,
) -> Vec<String> {
    let mut notes = Vec::new();
    // Why: of a folder that writes, whatever kept this one from going (shared for reading,
    // made where nothing can be added, changed on both sides where no copy can be).
    let why = match writes_to {
        Some(sharer) => format!("it can't be synced to {sharer} from where it is"),
        None => "this folder is read-only (what changes here isn't synced)".to_owned(),
    };
    // Each by the name it went out as, where not its own (taken there).
    let mut moved: Vec<(String, String)> = (report.moved_out.iter())
        .map(|(path, to)| {
            let into = to.parent().unwrap_or(to).display().to_string();
            let own = path.rsplit('/').next().unwrap_or(path);
            let named = to.file_name().map(|n| n.to_string_lossy().into_owned());
            let shown = match named {
                Some(n) if n != own => format!("{path} (as {n})"),
                _ => path.clone(),
            };
            (into, shown)
        })
        .collect();
    moved.sort();
    for group in moved.chunk_by(|a, b| a.0 == b.0) {
        let into = &group[0].0;
        let paths: Vec<String> = group.iter().map(|(_, path)| path.clone()).collect();
        notes.push(format!("{}: moved to {into}, as {why}", listed(&paths)));
    }
    notes
}

/// Notes told once: one that keeps coming back sync after sync (a file that can't be read)
/// isn't told again until it has gone away; one that comes twice in a sync (a node planned
/// again in a later sweep), once.
#[derive(Debug, Default)]
pub(super) struct Told(HashSet<String>);

impl Told {
    /// Of `notes` (a sync's that failed part way), those not told already, and told now: the
    /// others are kept for the next whole sync's [`Told::fresh`].
    pub(super) fn unseen(&mut self, mut notes: Vec<String>) -> Vec<String> {
        notes.retain(|n| self.0.insert(n.clone()));
        notes
    }

    /// The notes of the last sync that weren't in the one before, each once.
    pub(super) fn fresh(&mut self, mut notes: Vec<String>) -> Vec<String> {
        let before = std::mem::take(&mut self.0);
        notes.retain(|n| self.0.insert(n.clone()) && !before.contains(n));
        notes
    }
}

/// What is held back sync after sync: a stale skip, per operation, and a file that couldn't
/// be read ([`SyncReport::unread`]); when it first was and how often since, until it isn't
/// any more.
#[derive(Debug, Default)]
pub(super) struct Stalled(HashMap<Back, Streak>);

/// What [`Stalled`] counts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Back {
    /// An operation skipped: its node and kind.
    Op(NodeId, &'static str),
    /// A file read in vain.
    Read(NodeId),
}

#[derive(Debug, Clone, Copy)]
struct Streak {
    first: Instant,
    last: Instant,
    skips: u32,
    told: bool,
}

impl Stalled {
    /// What of a sync ended at `now` to tell, each once: the skips this device can't do, and
    /// what was held back [`STALLED_SKIPS`] times over [`STALLED_FOR`] (once a streak), a
    /// stale skip or a file that couldn't be read (`unread`: one read at the next try, as an
    /// app held it for a moment, is never told; nor one something waits for, told with that).
    /// A skip waiting for another operation isn't told: that one says why.
    pub(super) fn told<'r>(
        &mut self,
        skipped: &'r [(Op, Skip)],
        unread: &'r [Unread],
        now: Instant,
    ) -> (Vec<&'r (Op, Skip)>, Vec<&'r Unread>) {
        let mut seen = HashSet::new();
        let mut skips = Vec::new();
        for item in skipped {
            let (op, why) = item;
            let key = Back::Op(op.node(), op.kind());
            if !seen.insert(key) {
                continue;
            }
            let tell = match why {
                Skip::Unsyncable(_) | Skip::Refused(_) => true,
                Skip::Waiting(_) => false,
                Skip::Stale(_) => self.stalls(key, now),
            };
            if tell {
                skips.push(item);
            }
        }
        let files = (unread.iter())
            .filter(|file| {
                let key = Back::Read(file.node);
                !file.waited_for && seen.insert(key) && self.stalls(key, now)
            })
            .collect();
        // A streak ends once it wasn't held back for a while (settled, read, or not planned).
        self.0.retain(|_, s| now < s.last + STALLED_FOR);
        (skips, files)
    }

    /// Counts `back` as held back once more at `now`; whether its streak is to be told now
    /// (it has lasted, and wasn't told).
    fn stalls(&mut self, back: Back, now: Instant) -> bool {
        let streak = self.0.entry(back).or_insert(Streak {
            first: now,
            last: now,
            skips: 0,
            told: false,
        });
        streak.last = now;
        streak.skips += 1;
        let stalled = streak.skips >= STALLED_SKIPS && now >= streak.first + STALLED_FOR;
        stalled && !std::mem::replace(&mut streak.told, stalled)
    }
}

/// The deletes the guard held, as [`shown`] (named by `token`), as the status shows them;
/// `None` when none were.
pub(super) fn held(
    engine: &mut Engine,
    shown: &Shown,
    token: &str,
) -> Result<Option<HeldDeletes>, StateError> {
    if shown.ops.is_empty() {
        return Ok(None);
    }
    let mut examples = Vec::new();
    for op in shown.ops.iter().take(EXAMPLES) {
        examples.extend(engine.path_of(op.node())?);
    }
    Ok(Some(HeldDeletes {
        here: shown.here,
        remotely: shown.ops.len() as u64 - shown.here,
        unfinished: shown.unfinished,
        examples,
        token: token.to_owned(),
    }))
}

/// Held deletes as the user is shown them ([`shown`]), counted as [`HeldDeletes`] counts them.
pub(super) struct Shown<'o> {
    pub ops: Vec<&'o Op>,
    /// Removals from the drive among them ([`HeldDeletes::here`]).
    pub here: u64,
    /// Deletes on this computer among them not held as a removal of every synced file: held
    /// for the removals from the drive they hold ([`HeldDeletes::unfinished`]).
    pub unfinished: u64,
}

/// The held deletes `held` as the user is shown them: what a held delete on this computer
/// takes (what a folder's removal elsewhere took along, or the node itself) is removed from the
/// drive with it, part of that item, not deleted here. `wiped`: [`Engine::held_wipes`].
pub(super) fn shown<'o>(held: &'o [Op], wiped: &HashSet<NodeId>) -> Shown<'o> {
    let with = hbsync_engine::held::together(held.iter());
    let mut shown = Shown {
        ops: Vec::with_capacity(held.len()),
        here: 0,
        unfinished: 0,
    };
    for op in held {
        match op {
            Op::RemoteDelete { node, .. } if with.contains_key(node) => continue,
            Op::RemoteDelete { .. } => shown.here += 1,
            Op::LocalDelete { node, .. } if !wiped.contains(node) => shown.unfinished += 1,
            _ => {}
        }
        shown.ops.push(op);
    }
    shown
}

/// The token of the held deletes as [`shown`] (what a delete here holds with it goes with its
/// answer, however much of it is left), a hash of their sorted [`Op::key`]s: made and checked
/// by one daemon process.
pub(super) fn held_token<'o>(shown: impl IntoIterator<Item = &'o Op>) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut sorted: Vec<(NodeId, bool)> = shown.into_iter().map(Op::key).collect();
    sorted.sort();
    let mut hasher = DefaultHasher::new();
    sorted.hash(&mut hasher);
    format!("{:016x}-{}", hasher.finish(), sorted.len())
}

/// The folder's status after a sync that ended at `at` (Unix seconds) and took `took`.
pub(super) fn record(
    s: &mut FolderStatus,
    report: &SyncReport,
    notes: Vec<String>,
    took: Duration,
    at: u64,
) {
    s.state = State::Idle;
    s.error = None;
    s.retry_at = None;
    s.pending = report.pending;
    s.on_their_way = report.on_their_way;
    s.needs_edit_approval = report.editable;
    s.last_sync = Some(LastSync {
        at,
        millis: took.as_millis() as u64,
        done: report.ops_done,
        downloaded_changes: report.feed.live + report.feed.deleted,
        adopted: report.adopted,
    });
    add_notes(&mut s.recent, &mut s.notes_added, notes, at);
}

/// Adds `notes`, made at `at` (Unix seconds), to a folder's or an account's `recent` ones,
/// counting them in `added`.
pub(crate) fn add_notes(recent: &mut Vec<Note>, added: &mut u64, notes: Vec<String>, at: u64) {
    *added += notes.len() as u64;
    recent.extend(notes.into_iter().map(|text| Note { at, text }));
    let excess = recent.len().saturating_sub(RECENT);
    recent.drain(..excess);
}

/// The note for the lines of the ignore rules that aren't valid rules (skipped, matching
/// nothing, as in Git): one note naming them all (the first few and how many more), with why
/// the first doesn't parse. `None` if every line is valid.
/// How a sync ended, for the log's line of it, where that wasn't at its end: a sync is cut
/// off after its rounds (a first upload takes many syncs) or left with what failed, and its
/// line read as one that finished, as if Drive had given up (filesync #590). What is left is
/// tried again by a later sync: at once after one that did something, after a growing wait
/// otherwise (`Schedule::synced`).
pub(super) fn ended(report: &SyncReport) -> &'static str {
    match (report.stopped, report.unfinished, report.ops_done > 0) {
        (true, ..) => ", stopped before its end",
        (false, true, true) => ", more to do: it goes on",
        (false, true, false) => ", work left: tried again later",
        (false, false, _) => "",
    }
}

pub(super) fn rules_note(skipped: &[SkippedRule]) -> Option<String> {
    const SHOWN: usize = 5;
    let first = skipped.first()?;
    let file = format!("{STATE_DIR}/{IGNORE_FILE}");
    if let [one] = skipped {
        return Some(format!(
            "{file} line {} isn't a valid rule and is skipped: {}",
            one.line, one.message
        ));
    }
    let mut lines: Vec<String> = skipped
        .iter()
        .take(SHOWN)
        .map(|s| s.line.to_string())
        .collect();
    if skipped.len() > SHOWN {
        lines.push(format!("{} more", skipped.len() - SHOWN));
    }
    let (last, rest) = lines.split_last()?;
    Some(format!(
        "{file} lines {} and {last} aren't valid rules and are skipped (line {}: {})",
        rest.join(", "),
        first.line,
        first.message
    ))
}

/// What a scan skipped, as told ([`scan_notes`]).
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct ScanTold {
    /// What the user may want to know, one note a reason.
    pub notes: Vec<String>,
    /// The links newly skipped: by design, for the log only, each named.
    pub links: Vec<String>,
}

/// What `scan` skipped that the user may want to know, each item once (`told`, a hash of its
/// reason and path: 8 bytes an item; once a run of the daemon), one note a reason with a few of
/// its paths: a folder it can't read, a name the drive can't hold, a device it doesn't sync.
/// Links are left out by design, as junk, ignored items and the client's own folder are: they
/// are returned apart, for the log, never a problem. (A file locked for now is hashed later.)
///
/// `whole`: the scan walked the whole folder; `told` becomes what it skipped, so an item fixed
/// and skipped again later is told again, and `told` holds no more than the folder skips.
pub(super) fn scan_notes(scan: &ScanReport, told: &mut HashSet<u64>, whole: bool) -> ScanTold {
    // Notes' reasons by their index in `SAID`; links apart.
    const SAID: [&str; 3] = [
        "can't be read, so what is in it isn't synced",
        "its name can't be used on Homebase, so it isn't synced",
        "not a file or a folder, so it isn't synced",
    ];
    const LINK: usize = SAID.len();
    let before = match whole {
        true => std::mem::take(told),
        false => HashSet::new(),
    };
    let unreadable = scan.unreadable.iter().map(|p| (0, p.to_string()));
    let skipped = scan.skipped.iter().filter_map(|(path, why)| {
        let reason = match why {
            SkipReason::NotUnicode | SkipReason::InvalidName => 1,
            SkipReason::Special => 2,
            SkipReason::Symlink => LINK,
            SkipReason::Excluded | SkipReason::Junk | SkipReason::Ignored => return None,
        };
        Some((reason, path.display().to_string()))
    });
    let mut new: [Vec<String>; LINK + 1] = Default::default();
    for (reason, path) in unreadable.chain(skipped) {
        let mut hasher = DefaultHasher::new();
        (reason, &path).hash(&mut hasher);
        let key = hasher.finish();
        if told.insert(key) && !before.contains(&key) {
            new[reason].push(path);
        }
    }
    let links = std::mem::take(&mut new[LINK]);
    let notes = new
        .iter()
        .zip(SAID)
        .filter(|(paths, _)| !paths.is_empty())
        .map(|(paths, said)| format!("{}: {said}", listed(paths)))
        .collect();
    ScanTold { notes, links }
}

/// `paths` for a note: the first few, and how many more.
fn listed<S: AsRef<str>>(paths: &[S]) -> String {
    const SHOWN: usize = 3;
    let shown: Vec<&str> = paths.iter().take(SHOWN).map(AsRef::as_ref).collect();
    let shown = shown.join(", ");
    match paths.len().saturating_sub(SHOWN) {
        0 => shown,
        more => format!("{shown} and {more} more"),
    }
}

fn describe_conflict(engine: &mut Engine, c: &Conflict) -> Result<String, StateError> {
    let mut path = |node| -> Result<String, StateError> {
        Ok(engine.path_of(node)?.unwrap_or_else(|| "?".into()))
    };
    Ok(match c {
        Conflict::EditEdit { node, copy } => format!(
            "{}: edited on two devices; this device's version is kept as {}",
            path(*node)?,
            path(*copy)?
        ),
        Conflict::MoveMove { node } => {
            format!("{}: moved on two devices; the other move won", path(*node)?)
        }
        Conflict::EditDelete { node } => format!(
            "{}: deleted on one device and edited on another; the edit was kept",
            path(*node)?
        ),
        Conflict::NameClash { node } => {
            format!("{}: renamed, as the name was taken", path(*node)?)
        }
        Conflict::NameTaken { node } => format!(
            "{}: not synced here, as another item in its folder has its name (or one differing \
             only in case)",
            engine.drive_path_of(*node)?.unwrap_or_else(|| "?".into())
        ),
        Conflict::Cycle { node } => format!(
            "{}: a move that would have put a folder inside itself was undone",
            path(*node)?
        ),
        // Where it is now: in Recovered files, as a rule.
        Conflict::Orphan { node } => format!(
            "{}: moved here, as its folder was deleted for good elsewhere",
            path(*node)?
        ),
        Conflict::CopyWaits { node } => format!(
            "{}: edited on two devices; a conflict copy is waiting to be made",
            path(*node)?
        ),
    })
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use hbsync_platform::RelPath;

    use super::*;

    /// The log's line says how a sync ended where it didn't end by itself with nothing left.
    #[test]
    fn a_sync_cut_off_says_so() {
        let report = |stopped, unfinished, ops_done| SyncReport {
            stopped,
            unfinished,
            ops_done,
            ..SyncReport::default()
        };
        assert_eq!(ended(&report(false, false, 5)), "");
        assert_eq!(ended(&report(false, false, 0)), "");
        assert_eq!(ended(&report(false, true, 5)), ", more to do: it goes on");
        assert_eq!(
            ended(&report(false, true, 0)),
            ", work left: tried again later"
        );
        assert_eq!(ended(&report(true, true, 5)), ", stopped before its end");
    }

    /// One note for the lines that aren't valid rules: by line, why the first doesn't parse;
    /// none when all are valid.
    #[test]
    fn skipped_rules_make_one_note() {
        let skip = |line| SkippedRule {
            line,
            message: format!("bad {line}"),
        };
        assert_eq!(rules_note(&[]), None);
        assert_eq!(
            rules_note(&[skip(3)]).as_deref(),
            Some(".hbsync/ignore line 3 isn't a valid rule and is skipped: bad 3")
        );
        assert_eq!(
            rules_note(&[skip(3), skip(5), skip(9)]).as_deref(),
            Some(
                ".hbsync/ignore lines 3, 5 and 9 aren't valid rules and are skipped \
                 (line 3: bad 3)"
            )
        );
        let many: Vec<SkippedRule> = (1..=8).map(skip).collect();
        assert_eq!(
            rules_note(&many).as_deref(),
            Some(
                ".hbsync/ignore lines 1, 2, 3, 4, 5 and 3 more aren't valid rules and are \
                 skipped (line 1: bad 1)"
            )
        );
    }

    /// What a scan skipped and the user may want to know is told, each once; what is skipped
    /// by design (junk, ignored) isn't, and a link is only returned for the log, once.
    #[test]
    fn scan_skips_are_told_once() {
        let scan = ScanReport {
            unreadable: vec![RelPath::new("Locked").unwrap_or_default()],
            skipped: vec![
                ("bad\u{fffd}name".into(), SkipReason::NotUnicode),
                ("link".into(), SkipReason::Symlink),
                ("Thumbs.db".into(), SkipReason::Junk),
                ("private".into(), SkipReason::Ignored),
            ],
            ..ScanReport::default()
        };
        let mut told = HashSet::new();
        let ScanTold { notes, links } = scan_notes(&scan, &mut told, false);
        // A link isn't a problem: left out by design, as junk and ignored items are; logged.
        assert_eq!(notes.len(), 2, "{notes:?}");
        assert!(notes[0].starts_with("Locked: can't be read"), "{notes:?}");
        assert!(notes.iter().all(|n| !n.contains("link")), "{notes:?}");
        assert_eq!(links, ["link"]);
        assert_eq!(
            scan_notes(&scan, &mut told, false),
            ScanTold::default(),
            "once"
        );
        // Many of one reason: one note, a few of them named.
        let names = ScanReport {
            skipped: (0..10)
                .map(|i| (format!("n{i}").into(), SkipReason::InvalidName))
                .collect(),
            ..ScanReport::default()
        };
        assert_eq!(
            scan_notes(&names, &mut told, false).notes,
            ["n0, n1, n2 and 7 more: its name can't be used on Homebase, so it isn't synced"]
        );
        // A whole scan forgets what it no longer skips: skipped again later, it is told again.
        let none = ScanReport::default();
        assert_eq!(scan_notes(&none, &mut told, true), ScanTold::default());
        assert!(told.is_empty());
        assert_eq!(scan_notes(&names, &mut told, true).notes.len(), 1);
        assert_eq!(
            scan_notes(&names, &mut told, true),
            ScanTold::default(),
            "once"
        );
    }

    #[test]
    fn a_note_is_told_once_until_it_goes_away() {
        let mut told = Told::default();
        let note = |s: &str| vec![s.to_owned()];
        assert_eq!(
            told.fresh(note("a.txt: can't read")),
            note("a.txt: can't read")
        );
        assert!(told.fresh(note("a.txt: can't read")).is_empty());
        assert!(told.fresh(Vec::new()).is_empty());
        assert_eq!(
            told.fresh(note("a.txt: can't read")),
            note("a.txt: can't read")
        );
    }

    #[test]
    fn the_status_keeps_the_newest_notes_and_counts_them_all() {
        let mut s = FolderStatus::new(&"a.example".into(), Path::new("/home/a/Homebase"));
        s.state = State::Syncing;
        s.error = Some("earlier".into());
        let report = SyncReport {
            ops_done: 3,
            pending: 2,
            on_their_way: 1,
            ..SyncReport::default()
        };
        let notes: Vec<String> = (0..60).map(|i| format!("note {i}")).collect();
        record(
            &mut s,
            &report,
            notes,
            Duration::from_millis(1500),
            1_800_000_000,
        );
        assert_eq!((s.state, s.error, s.pending), (State::Idle, None, 2));
        assert_eq!(s.on_their_way, 1);
        assert_eq!(s.notes_added, 60);
        assert_eq!(s.recent.len(), RECENT);
        assert_eq!(s.recent.last().map(|n| n.text.as_str()), Some("note 59"));
        let last = s.last_sync.ok_or("no last sync");
        assert_eq!(last.map(|l| (l.done, l.millis)), Ok((3, 1500)));
    }

    #[test]
    fn stale_skips_are_told_only_when_they_keep_coming_back() {
        let (stuck, waiting, bad) = (NodeId::new(), NodeId::new(), NodeId::new());
        let settle = |node| Op::Settle { node };
        let sync = vec![
            (settle(stuck), Skip::Stale("changed on disk".into())),
            (settle(stuck), Skip::Stale("changed on disk".into())),
            (settle(waiting), Skip::Waiting("its children first".into())),
            (
                settle(bad),
                Skip::Unsyncable("name can't be used here".into()),
            ),
        ];
        let nodes =
            |told: Vec<&(Op, Skip)>| told.iter().map(|(op, _)| op.node()).collect::<Vec<_>>();
        let mut stalled = Stalled::default();
        let mut told = |skipped, at| stalled.told(skipped, &[], at).0;
        let t0 = Instant::now();
        let minute = Duration::from_secs(60);
        assert_eq!(
            nodes(told(&sync, t0)),
            [bad],
            "only what can't be done, once"
        );
        // Skipped again and again within seconds (a file written all the time): not yet.
        for i in 1..20 {
            assert_eq!(
                nodes(told(&sync[..1], t0 + Duration::from_secs(i))),
                Vec::<NodeId>::new()
            );
        }
        // Still skipped after ten minutes: told, once.
        assert_eq!(nodes(told(&sync[..1], t0 + 10 * minute)), [stuck]);
        assert_eq!(
            nodes(told(&sync[..1], t0 + 11 * minute)),
            Vec::<NodeId>::new()
        );
        // Not skipped for ten minutes: the streak ended, a new one starts.
        assert!(told(&[], t0 + 22 * minute).is_empty());
        assert_eq!(
            nodes(told(&sync[..1], t0 + 23 * minute)),
            Vec::<NodeId>::new()
        );
    }

    /// A file that can't be read is told as a stale skip is: once it has lasted, once a
    /// streak; one read at the next try never, nor one something waits for (told with that).
    #[test]
    fn a_file_that_cant_be_read_is_told_once_it_lasts() {
        let file = |name: &str, waited_for| Unread {
            node: NodeId::new(),
            path: name.into(),
            why: "Permission denied (os error 13)".into(),
            waited_for,
        };
        let files = [
            file("stuck.pst", false),
            file("held.doc", true),
            file("scanned.doc", false),
        ];
        let mut stalled = Stalled::default();
        let mut told = |unread, at| -> Vec<String> {
            let (_, told) = stalled.told(&[], unread, at);
            told.iter().map(|u| u.path.clone()).collect()
        };
        let t0 = Instant::now();
        let minute = Duration::from_secs(60);
        assert!(told(&files, t0).is_empty(), "not at once");
        // The tries of the schedule's ladder, the third file read at the first.
        for secs in [5, 15, 35, 75, 155, 315, 635] {
            let now = told(&files[..2], t0 + Duration::from_secs(secs));
            let want: &[&str] = if secs < 600 { &[] } else { &["stuck.pst"] };
            assert_eq!(now, want, "after {secs} s");
        }
        assert!(told(&files[..2], t0 + 21 * minute).is_empty(), "once");
        // Read, then unreadable again much later: a new streak.
        assert!(told(&[], t0 + 40 * minute).is_empty());
        assert!(told(&files[..1], t0 + 41 * minute).is_empty());
    }

    /// What a sync's report tells the schedule: a file new among those read in vain starts
    /// the clock over, the same ones or fewer don't, and one left as too young is told apart
    /// (it asks for a try soon, whatever the others' wait).
    #[test]
    fn the_schedule_is_told_how_the_unread_files_changed() {
        use super::super::schedule::Reread as Since;
        let file = |node| Unread {
            node,
            path: "f".into(),
            why: "locked".into(),
            waited_for: false,
        };
        let (a, b, big) = (NodeId::new(), NodeId::new(), NodeId::new());
        let report = |unread: &[NodeId], young: &[NodeId]| SyncReport {
            unread: unread.iter().map(|n| file(*n)).collect(),
            young: young.to_vec(),
            ..SyncReport::default()
        };
        let mut before = HashSet::new();
        let mut told =
            |unread: &[NodeId], young: &[NodeId]| unread_since(&report(unread, young), &mut before);
        assert_eq!(told(&[], &[]), (Since::None, false));
        assert_eq!(told(&[a], &[]), (Since::New, false));
        assert_eq!(told(&[a], &[big]), (Since::Same, true), "not new for it");
        assert_eq!(told(&[a, b], &[]), (Since::New, false));
        assert_eq!(told(&[b], &[]), (Since::Same, false), "fewer");
        assert_eq!(told(&[], &[big]), (Since::None, true));
        assert_eq!(
            told(&[b], &[]),
            (Since::New, false),
            "back after all were read"
        );
    }

    /// Files that can't be read make a note a reason, the first few named.
    #[test]
    fn files_that_cant_be_read_are_told_by_reason() {
        let file = |name: &str, why: &str| Unread {
            node: NodeId::new(),
            path: name.into(),
            why: why.into(),
            waited_for: false,
        };
        let locked = "in use by another program";
        let files = [
            file("a.pst", locked),
            file("b.txt", "Permission denied"),
            file("c.pst", locked),
            file("d.pst", locked),
            file("e.pst", locked),
        ];
        let unread: Vec<&Unread> = files.iter().collect();
        assert_eq!(
            unread_notes(&unread),
            [
                "a.pst, c.pst, d.pst and 1 more: can't be read (in use by another program), \
                 so they aren't synced till they can be",
                "b.txt: can't be read (Permission denied), so it isn't synced till it can be",
            ]
        );
    }

    /// A folder removed elsewhere, held with what its removal took along (removed from the
    /// drive with it): one item removed on another device. A removal of a file deleted here
    /// beside it is one deleted here.
    #[test]
    fn what_a_held_folder_took_along_is_shown_with_it() {
        let (d, f, x) = (NodeId::new(), NodeId::new(), NodeId::new());
        let delete = |node| Op::RemoteDelete {
            node,
            parent: d,
            file_id: hbsync_types::RemoteFileId(hbsync_types::Uuid::nil()),
            expected: hbsync_types::VersionTag(hbsync_types::Uuid::nil()),
        };
        let g = NodeId::new();
        let held = [
            delete(f),
            delete(x),
            delete(g),
            Op::LocalDelete {
                node: d,
                subtree: vec![d, f],
            },
            Op::LocalDelete {
                node: g,
                subtree: vec![g],
            },
        ];
        let seen = shown(&held, &HashSet::new());
        let nodes: Vec<NodeId> = seen.ops.iter().map(|op| op.node()).collect();
        assert_eq!(nodes, [x, d, g], "each delete here, once");
        assert_eq!(seen.here, 1, "x alone is deleted here");
        assert_eq!(seen.unfinished, 2, "d with f, g with its own removal");
        // Held as a removal of every synced file, d is told so, whatever it holds with it.
        assert_eq!(shown(&held, &HashSet::from([d])).unfinished, 1);
    }

    #[test]
    fn a_token_names_exactly_its_deletes() {
        let (a, b) = (NodeId::new(), NodeId::new());
        let delete_here = |node| Op::LocalDelete {
            node,
            subtree: vec![node],
        };
        let delete = |node| Op::RemoteDelete {
            node,
            parent: NodeId::ROOT,
            file_id: hbsync_types::RemoteFileId(hbsync_types::Uuid::nil()),
            expected: hbsync_types::VersionTag(hbsync_types::Uuid::nil()),
        };
        assert_eq!(
            held_token(&[delete_here(a), delete_here(b)]),
            held_token(&[delete_here(b), delete_here(a)])
        );
        assert_ne!(
            held_token(&[delete_here(a), delete_here(b)]),
            held_token(&[delete_here(a)])
        );
        assert_ne!(
            held_token(&[delete_here(a)]),
            held_token(&[delete(a)]),
            "its way counts"
        );
    }

    /// What moved out is told by where it went, and why: of a read-only folder that it is
    /// one; of a share that writes, that this item couldn't go to its owner.
    #[test]
    fn what_moved_out_is_told_with_why() {
        let report = SyncReport {
            moved_out: vec![(
                "report.txt".into(),
                "/home/anna/moved out/report.txt".into(),
            )],
            ..SyncReport::default()
        };
        assert_eq!(
            moved_out_notes(&report, None),
            [
                "report.txt: moved to /home/anna/moved out, as this folder is read-only (what \
              changes here isn't synced)"
            ]
        );
        let tom = crate::Identity::from("tom.example");
        assert_eq!(
            moved_out_notes(&report, Some(&tom)),
            [
                "report.txt: moved to /home/anna/moved out, as it can't be synced to tom.example \
              from where it is"
            ]
        );
    }
}
