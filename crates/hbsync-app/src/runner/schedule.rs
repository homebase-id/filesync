//! When a folder syncs: what asks for a sync (a change here or in its part of the drive, a
//! request, work a sync left unfinished; never time alone, daemon.md "No poll") and what holds
//! it back (a pause, the backoff after a failure). Pure: the caller tells the time.

use std::time::{Duration, Instant};

use hbsync_engine::SyncReport;
use hbsync_engine::policy::{Shown, policy};
use hbsync_remote::{ErrorClass, Refusal};

use crate::protocol::State;

/// After a failure: wait this long, doubling up to [`MAX_BACKOFF`].
const FIRST_BACKOFF: Duration = Duration::from_secs(5);
const MAX_BACKOFF: Duration = Duration::from_secs(300);
/// Between two tries of files a sync couldn't read: [`FIRST_BACKOFF`], doubling up to this.
/// Soon at first (an app that held a file for a moment), seldom for one that stays so.
const MAX_REREAD: Duration = Duration::from_secs(3600);
/// The longest wait a server's `Retry-After` gets.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(3600);

/// How long to wait after each failure in a row.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Backoff(Duration);

impl Backoff {
    pub(crate) fn new() -> Backoff {
        Backoff(FIRST_BACKOFF)
    }

    /// The wait after a failure of `class`: the longest at once where only the user changes
    /// what it found ([`Policy::rarely`](hbsync_engine::policy::Policy::rarely)), and not less
    /// than the server said (`retry_after`, up to [`MAX_RETRY_AFTER`]).
    pub(crate) fn after(&mut self, class: ErrorClass, retry_after: Option<Duration>) -> Duration {
        let wait = self.next();
        let wait = if policy(class).rarely {
            MAX_BACKOFF
        } else {
            wait
        };
        retry_after.map_or(wait, |asked| wait.max(asked.min(MAX_RETRY_AFTER)))
    }

    /// The next wait of the ladder.
    pub(crate) fn next(&mut self) -> Duration {
        let wait = self.0;
        self.0 = (self.0 * 2).min(MAX_BACKOFF);
        wait
    }
}

/// What a folder or an account shows while it fails with an error of `class`.
pub(crate) fn shown(class: ErrorClass) -> State {
    match policy(class).shown {
        Shown::Offline => State::Offline,
        Shown::Denied => State::Denied,
        Shown::Failing => State::Failing,
    }
}

/// What a folder or an account shows while it fails ([`State`]), why, and whether the identity
/// refused it for want of the private drive's key ([`FolderStatus::lacks_key`]).
///
/// [`FolderStatus::lacks_key`]: crate::protocol::FolderStatus::lacks_key
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Showing {
    pub state: State,
    pub why: String,
    pub lacks_key: bool,
    /// Waiting for the owner's approval of the app ([`FolderStatus::needs_approval`]).
    ///
    /// [`FolderStatus::needs_approval`]: crate::protocol::FolderStatus::needs_approval
    pub needs_approval: bool,
}

impl Showing {
    /// After a failure of `class`, `why`: refused (`refusal`), or as its class shows; one that
    /// would show offline (no answer, a server in trouble or busy) shows `kept` instead, the
    /// identity's last refusal, while that is its last word on the login.
    pub(crate) fn failed(
        class: ErrorClass,
        refusal: Option<Refusal>,
        why: String,
        kept: Option<(String, Refusal)>,
    ) -> Showing {
        match (refusal, kept) {
            (Some(refusal), _) => Showing::refused((why, refusal)),
            (None, Some(kept)) if policy(class).shown == Shown::Offline => Showing::refused(kept),
            _ => Showing::failing(shown(class), why),
        }
    }

    /// Refused by the identity: `why`, and whether for want of the drive's key.
    pub(crate) fn refused((why, refusal): (String, Refusal)) -> Showing {
        Showing {
            state: State::Denied,
            why,
            lacks_key: refusal == Refusal::NoKey,
            needs_approval: false,
        }
    }

    /// As [`Showing::failed`], of what another identity shares. It waits
    /// ([`State::Waiting`]) where this computer's login isn't what stands in the way:
    /// someone else is waited for (`waiting`: who and what, the failure's own words,
    /// [`hbsync_engine::EngineError::waiting`]), which is the newest word and shown before
    /// anything kept; or the refusal in force (this failure's, or one kept through what
    /// would show offline) is its sharer's server refusing the token it gave, or the app
    /// wanting the owner's approval. Logging in again lifts none of these, and nothing says
    /// so. A server only busy shows offline, and this login refused as refused.
    pub(crate) fn shared(
        class: ErrorClass,
        refusal: Option<Refusal>,
        (waiting, why): (Option<&str>, String),
        kept: Option<(String, Refusal)>,
    ) -> Showing {
        let waits = |why: String, needs_approval| Showing {
            state: State::Waiting,
            why,
            lacks_key: false,
            needs_approval,
        };
        if let Some(who) = waiting {
            return waits(who.to_owned(), false);
        }
        let offline = policy(class).shown == Shown::Offline;
        let in_force = match refusal {
            Some(refusal) => Some((why.clone(), refusal)),
            None => kept.clone().filter(|_| offline),
        };
        match in_force {
            Some((why, refusal)) if !refusal.login_lifts() => {
                waits(why, refusal == Refusal::Permission)
            }
            _ => Showing::failed(class, refusal, why, kept),
        }
    }

    /// Shows `why` in `state`, not refused.
    pub(crate) fn failing(state: State, why: String) -> Showing {
        Showing {
            state,
            why,
            lacks_key: false,
            needs_approval: false,
        }
    }
}

/// What asked for a sync, told in its log line ([`Schedule::take_why`]), in this order.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Why {
    /// The folder started.
    Start,
    /// A change here (the watcher's).
    Local,
    /// A change in this folder's part of the drive.
    Drive,
    /// A walk of the folder (no watcher, or one back) found changes.
    Scan,
    /// The ignore rules changed, or the folders of shares at the top.
    Rules,
    /// Asked for: sync now, an answer to held deletes.
    Asked,
    Woke,
    /// The drive could be reached again.
    Online,
    Resumed,
    /// Work left unfinished, tried again (a sync's, a put back's).
    Retry,
    /// Files a sync couldn't read, or left as too young to, read again
    /// ([`Schedule::unread`]).
    Reread,
}

impl Why {
    fn word(self) -> &'static str {
        match self {
            Why::Start => "start",
            Why::Local => "a change here",
            Why::Drive => "a change on the drive",
            Why::Scan => "a walk of the folder",
            Why::Rules => "new ignore rules",
            Why::Asked => "asked",
            Why::Woke => "a wake-up",
            Why::Online => "back online",
            Why::Resumed => "resumed",
            Why::Retry => "unfinished work",
            Why::Reread => "a file to read again",
        }
    }
}

/// What asked for a sync since the last one began: "a change here, a change on the drive".
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Whys(std::collections::BTreeSet<Why>);

impl Whys {
    fn add(&mut self, why: Why) {
        self.0.insert(why);
    }

    fn is_empty(&self) -> bool {
        self.0.is_empty()
    }
}

impl std::fmt::Display for Whys {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let mut words = self.0.iter().map(|w| w.word());
        match words.next() {
            None => f.write_str("nothing"),
            Some(first) => {
                f.write_str(first)?;
                words.try_for_each(|w| write!(f, ", {w}"))
            }
        }
    }
}

/// How a sync ended, for [`Schedule::synced`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Synced {
    /// Nothing left that another try could do.
    Done,
    /// Stopped by a pause or a stop: the rest waits for resume.
    Stopped,
    /// Work left that another try may do (`SyncReport::unfinished`); `progressed`: this sync
    /// did some; `not_before`: what is left is tried again no sooner
    /// (`SyncReport::not_before`).
    Unfinished {
        progressed: bool,
        not_before: Option<Duration>,
    },
}

impl Synced {
    /// How the sync of `report` ended.
    pub(crate) fn of(report: &SyncReport) -> Self {
        if report.stopped {
            Synced::Stopped
        } else if report.unfinished {
            Synced::Unfinished {
                progressed: report.ops_done > 0,
                not_before: report.not_before,
            }
        } else {
            Synced::Done
        }
    }

    /// For the log's line of the sync, where it didn't end with nothing left: a sync is cut
    /// off after its rounds (a first upload takes many syncs) or left with what failed, and
    /// its line read as one that finished, as if Drive had given up (filesync #590). What is
    /// left is tried again as [`Schedule::synced`] says: soon after a sync that did
    /// something, unless what is left has a wait of its own (a write on its way to another
    /// identity's drive); after a growing wait otherwise.
    pub(crate) fn word(self) -> &'static str {
        match self {
            Synced::Done => "",
            Synced::Stopped => ", stopped before its end",
            Synced::Unfinished {
                progressed: true,
                not_before: None,
            } => ", more to do: it goes on",
            Synced::Unfinished { .. } => ", work left: tried again later",
        }
    }
}

/// The files a sync tried to read and couldn't (`SyncReport::unread`), against those of the
/// sync before, for [`Schedule::unread`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reread {
    None,
    /// The ones the sync before couldn't read either, or fewer.
    Same,
    /// One among them that the sync before didn't have.
    New,
}

#[derive(Debug)]
pub(crate) struct Schedule {
    /// How often what is local is looked at (`RunnerConfig::look`).
    look: Duration,
    next_look: Instant,
    /// What asked for a sync since the last one ended (none: no sync wanted).
    why: Whys,
    /// The next sync reads the feed first, whatever the notifications say: it was asked for
    /// (sync now, a resume, a wake-up).
    read: bool,
    /// No sync before then (a failure's backoff, a folder that is gone).
    not_before: Instant,
    /// Paused, until a resume (a timed pause too: the daemon's timer sends it).
    paused: bool,
    backoff: Backoff,
    /// Work a sync left unfinished: tried again then. A timer of its own, with its own
    /// backoff, so a change meanwhile still syncs at once.
    retry: Option<Instant>,
    retry_backoff: Backoff,
    /// Files the last sync couldn't read, or left as too young to: read again by a sync then
    /// ([`Schedule::unread`]), and the wait after a try of the former.
    reread: Option<Instant>,
    reread_wait: Duration,
}

impl Schedule {
    /// A folder starting (paused or not): it syncs at once unless paused.
    pub(crate) fn new(now: Instant, look: Duration, paused: bool) -> Schedule {
        Schedule {
            look,
            next_look: now + look,
            why: Whys([Why::Start].into()),
            read: false,
            not_before: now,
            paused,
            backoff: Backoff::new(),
            retry: None,
            retry_backoff: Backoff::new(),
            reread: None,
            reread_wait: FIRST_BACKOFF,
        }
    }

    /// Something changed (here, or in this folder's part of the drive): a sync when allowed.
    pub(crate) fn want(&mut self, why: Why) {
        self.why.add(why);
    }

    /// A sync asked for now (sync now, a confirmation, a resume, a wake-up): without waiting
    /// out a backoff, reading the feed first.
    pub(crate) fn asked(&mut self, now: Instant, why: Why) {
        self.want(why);
        self.read = true;
        self.not_before = now;
    }

    /// What asked for the sync beginning now (`now`): unfinished work's retry, or the next
    /// try of files that couldn't be read, when nothing else did. Kept until a sync ends
    /// ([`Schedule::synced`]), so a failed one is asked for again.
    pub(crate) fn why(&self, now: Instant) -> Whys {
        let mut why = self.why.clone();
        if why.is_empty() {
            for (at, retry) in [(self.retry, Why::Retry), (self.reread, Why::Reread)] {
                if at.is_some_and(|at| now >= at) {
                    why.add(retry);
                }
            }
        }
        why
    }

    /// Whether unfinished work's retry has come, or the next try of files that couldn't be
    /// read.
    fn retry_due(&self, now: Instant) -> bool {
        [self.retry, self.reread]
            .into_iter()
            .flatten()
            .any(|at| now >= at)
    }

    /// Whether the sync starting now reads the feed first whatever the notifications say.
    /// Asked until a sync ended ([`Schedule::synced`]: it read first): a failed one asks again.
    pub(crate) fn read(&self) -> bool {
        self.read
    }

    /// The machine woke up: sync now, the backoff forgotten.
    pub(crate) fn woke(&mut self, now: Instant) {
        self.again(now, Why::Woke);
    }

    /// Sync now for `why`, the backoff forgotten.
    fn again(&mut self, now: Instant, why: Why) {
        self.asked(now, why);
        self.backoff = Backoff::new();
    }

    /// The drive can be reached again (the notifications connected): a sync that waits, for a
    /// failure's backoff or to try unfinished work again, goes now, its backoff forgotten.
    /// One that waits for nothing doesn't.
    pub(crate) fn online(&mut self, now: Instant) {
        if self.retry.is_some() || now < self.not_before {
            self.again(now, Why::Online);
            self.retry_backoff = Backoff::new();
        }
    }

    pub(crate) fn pause(&mut self) {
        self.paused = true;
    }

    pub(crate) fn paused(&self) -> bool {
        self.paused
    }

    /// Syncing goes on, at once. Whether it was paused.
    pub(crate) fn resume(&mut self, now: Instant) -> bool {
        self.asked(now, Why::Resumed);
        std::mem::take(&mut self.paused)
    }

    /// Whether it is time to look at what is local again; the next look is a look later. It
    /// asks for no sync by itself.
    pub(crate) fn look_due(&mut self, now: Instant) -> bool {
        if now < self.next_look {
            return false;
        }
        self.next_look = now + self.look;
        true
    }

    /// Whether to sync now: wanted (or unfinished work's retry has come), not paused, not
    /// backing off.
    pub(crate) fn due(&self, now: Instant) -> bool {
        !self.paused && (!self.why.is_empty() || self.retry_due(now)) && now >= self.not_before
    }

    /// Not now: tried again at the next look (the folder gone, rules that can't be read: both
    /// are local). Returns the wait.
    pub(crate) fn later(&mut self, now: Instant) -> Duration {
        self.not_before = self.next_look;
        self.next_look.saturating_duration_since(now)
    }

    /// A sync ended. Work it left unfinished is tried again after a backoff (5 s, doubling to
    /// 5 min while the tries do nothing, from the start again after one that did some), so
    /// stuck work isn't a full sync every few seconds.
    pub(crate) fn synced(&mut self, now: Instant, outcome: Synced) {
        self.backoff = Backoff::new();
        self.read = false;
        match outcome {
            Synced::Stopped => {}
            Synced::Done => {
                self.why = Whys::default();
                self.retry = None;
                self.retry_backoff = Backoff::new();
            }
            Synced::Unfinished {
                progressed,
                not_before,
            } => {
                self.why = Whys::default();
                if progressed {
                    self.retry_backoff = Backoff::new();
                }
                let after = self.retry_backoff.next();
                self.retry = Some(now + not_before.map_or(after, |wait| after.max(wait)));
            }
        }
    }

    /// A sync that wasn't stopped ended, with the files it tried to read and couldn't
    /// (`unread`: `SyncReport::unread`), and whether it left any unread as written a moment
    /// ago (`young`: `SyncReport::young`). Nothing tells when a file can be read (an app
    /// letting go of one it didn't change tells no one), so a sync tries again: 5 s after a
    /// file is first among those it couldn't read, then twice as long after each try that
    /// was due, up to an hour. A sync for another reason meanwhile tries them too, and
    /// leaves the next try where it was. A stat and an open of each such file a try. A young
    /// file only has the next try come within 5 s, by when it is old enough to read: the
    /// waits of files unreadable for long stay as they are.
    pub(crate) fn unread(&mut self, now: Instant, unread: Reread, young: bool) {
        match unread {
            Reread::None => {
                self.reread = None;
                self.reread_wait = FIRST_BACKOFF;
            }
            Reread::New => {
                self.reread = Some(now + FIRST_BACKOFF);
                self.reread_wait = FIRST_BACKOFF * 2;
            }
            Reread::Same if self.reread.is_none_or(|at| now >= at) => {
                self.reread = Some(now + self.reread_wait);
                self.reread_wait = (self.reread_wait * 2).min(MAX_REREAD);
            }
            Reread::Same => {}
        }
        if young {
            let soon = now + FIRST_BACKOFF;
            self.reread = Some(self.reread.map_or(soon, |at| at.min(soon)));
        }
    }

    /// When time alone next changes what [`Schedule::due`] or [`Schedule::look_due`] (when
    /// `looking`) say: the runner waits for an event until then. `None`: only an event can.
    pub(crate) fn next_wake(&self, now: Instant, looking: bool) -> Option<Instant> {
        let look = looking.then_some(self.next_look);
        let sync = match self.paused {
            true => None,
            false => {
                let wanted = (!self.why.is_empty()).then_some(now);
                let retries = [self.retry, self.reread].into_iter().flatten();
                let earliest = wanted.into_iter().chain(retries).min();
                earliest.map(|at| at.max(self.not_before))
            }
        };
        [look, sync].into_iter().flatten().min()
    }

    /// A sync failed with an error of `class`: tried again after a backoff, and not before the
    /// server said (`retry_after`, up to an hour). Returns the wait.
    pub(crate) fn failed(
        &mut self,
        now: Instant,
        class: ErrorClass,
        retry_after: Option<Duration>,
    ) -> Duration {
        let wait = self.backoff.after(class, retry_after);
        self.not_before = now + wait;
        wait
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The log's line says how a sync ended where it didn't end with nothing left, as the
    /// schedule takes it.
    #[test]
    fn a_sync_cut_off_says_so() {
        let report = |stopped, unfinished, ops_done| SyncReport {
            stopped,
            unfinished,
            ops_done,
            ..SyncReport::default()
        };
        let ended =
            |stopped, unfinished, ops_done| Synced::of(&report(stopped, unfinished, ops_done));
        // What is left waits for something: not "it goes on".
        let waits = Synced::of(&SyncReport {
            not_before: Some(Duration::from_secs(60)),
            ..report(false, true, 5)
        });
        assert_eq!(waits.word(), ", work left: tried again later");
        assert_eq!(ended(false, false, 5), Synced::Done);
        assert_eq!(ended(false, false, 5).word(), "");
        assert_eq!(ended(false, true, 5).word(), ", more to do: it goes on");
        assert_eq!(
            ended(false, true, 0).word(),
            ", work left: tried again later"
        );
        assert_eq!(ended(true, true, 5), Synced::Stopped);
        assert_eq!(ended(true, true, 5).word(), ", stopped before its end");
    }

    const LOOK: Duration = Duration::from_secs(60);

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    /// Work left that waits for another identity's server is tried again no sooner than it
    /// said, however short the backoff; a change still asks for a sync at once.
    #[test]
    fn work_that_waits_for_their_server_is_retried_no_sooner_than_said() {
        let t0 = Instant::now();
        let wait = Duration::from_secs(60);
        let mut s = Schedule::new(t0, LOOK, false);
        s.synced(
            t0,
            Synced::Unfinished {
                progressed: true,
                not_before: Some(wait),
            },
        );
        assert!(!s.due(t0 + Duration::from_secs(30)));
        assert_eq!(s.next_wake(t0, false), Some(t0 + wait));
        assert!(s.due(t0 + wait));
        s.want(Why::Local);
        assert!(s.due(t0 + Duration::from_secs(1)));
        // Without: the backoff's own few seconds.
        let mut s = Schedule::new(t0, LOOK, false);
        s.synced(
            t0,
            Synced::Unfinished {
                progressed: true,
                not_before: None,
            },
        );
        assert!(s.due(t0 + Duration::from_secs(30)));
    }

    /// A sync says what asked for it: the start, then what came since the sync before ended;
    /// unfinished work's retry when nothing else did. A sync that fails keeps them.
    #[test]
    fn a_sync_says_what_asked_for_it() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        assert_eq!(s.why(t0).to_string(), "start");
        s.synced(
            t0,
            Synced::Unfinished {
                progressed: false,
                not_before: None,
            },
        );
        assert_eq!(s.why(t0).to_string(), "nothing", "told once");
        for why in [Why::Local, Why::Drive, Why::Local] {
            s.want(why);
        }
        assert_eq!(
            s.why(t0).to_string(),
            "a change here, a change on the drive"
        );
        s.failed(t0, ErrorClass::Transient, None);
        assert_eq!(
            s.why(t0).to_string(),
            "a change here, a change on the drive",
            "a failed sync's, asked for again"
        );
        s.synced(
            t0,
            Synced::Unfinished {
                progressed: false,
                not_before: None,
            },
        );
        assert_eq!(s.why(t0 + ms(10_000)).to_string(), "unfinished work");
        s.woke(t0);
        assert_eq!(s.why(t0).to_string(), "a wake-up");
    }

    #[test]
    fn it_syncs_at_start_then_when_something_changes() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        assert!(s.due(t0));
        s.synced(t0, Synced::Done);
        assert!(!s.due(t0 + ms(10)));
        s.want(Why::Local);
        assert!(s.due(t0 + ms(20)));
    }

    /// No poll: time alone asks for no sync, however long nothing happens.
    #[test]
    fn nothing_syncs_without_a_reason() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        s.synced(t0, Synced::Done);
        assert!(!s.look_due(t0 + LOOK - ms(1)));
        assert!(s.look_due(t0 + LOOK));
        assert!(
            !s.look_due(t0 + LOOK + ms(1)),
            "the next look is a look later"
        );
        assert!(!s.due(t0 + LOOK * 100));
    }

    /// Work a sync left unfinished is tried again after a backoff that doubles while the tries
    /// do nothing, starts over after one that did some, and holds back nothing else.
    #[test]
    fn unfinished_work_backs_off_without_holding_back_changes() {
        let t0 = Instant::now();
        let s5 = Duration::from_secs(5);
        let stuck = Synced::Unfinished {
            progressed: false,
            not_before: None,
        };
        let mut s = Schedule::new(t0, LOOK, false);
        s.synced(t0, stuck);
        assert!(!s.due(t0 + s5 - ms(1)));
        assert!(s.due(t0 + s5));
        // Stuck: twice as long each time.
        s.synced(t0, stuck);
        assert!(!s.due(t0 + s5 * 2 - ms(1)));
        assert!(s.due(t0 + s5 * 2));
        // A change meanwhile syncs at once.
        s.want(Why::Local);
        assert!(s.due(t0 + ms(1)));
        // A try that did some: from the start again.
        s.synced(
            t0,
            Synced::Unfinished {
                progressed: true,
                not_before: None,
            },
        );
        assert!(s.due(t0 + s5));
        // Finished: nothing more.
        s.synced(t0, Synced::Done);
        assert!(!s.due(t0 + LOOK * 100));
    }

    /// Files a sync couldn't read are tried again on a ladder of their own: 5 s, doubling to
    /// an hour with each try that was due; what else is synced meanwhile moves nothing, and a
    /// file new among them starts it over.
    #[test]
    fn files_that_couldnt_be_read_are_tried_again_ever_more_seldom() {
        let t0 = Instant::now();
        let s5 = Duration::from_secs(5);
        let mut s = Schedule::new(t0, LOOK, false);
        s.synced(t0, Synced::Done);
        s.unread(t0, Reread::New, false);
        assert_eq!(s.next_wake(t0, false), Some(t0 + s5));
        assert!(!s.due(t0 + s5 - ms(1)));
        assert!(s.due(t0 + s5));
        assert_eq!(s.why(t0 + s5).to_string(), "a file to read again");
        // A dozen changes synced meanwhile, each trying in vain too: the try stays where it is.
        for i in 1..=12 {
            s.want(Why::Local);
            assert!(s.due(t0 + ms(i)), "a change syncs at once");
            s.synced(t0 + ms(i), Synced::Done);
            s.unread(t0 + ms(i), Reread::Same, false);
        }
        assert_eq!(s.next_wake(t0 + ms(12), false), Some(t0 + s5));
        // Each try that was due and still couldn't: twice as long till the next.
        let (mut now, mut waits) = (t0, Vec::new());
        for _ in 0..12 {
            now = s.next_wake(now, false).unwrap_or(now);
            s.synced(now, Synced::Done);
            s.unread(now, Reread::Same, false);
            waits.extend(s.next_wake(now, false).map(|at| (at - now).as_secs()));
        }
        assert_eq!(
            waits,
            [10, 20, 40, 80, 160, 320, 640, 1280, 2560, 3600, 3600, 3600]
        );
        // A large file left as written a moment ago: a try within 5 s, by when it can be
        // read; the long wait of the others stays (the try after is an hour on again).
        s.unread(now, Reread::Same, true);
        assert_eq!(s.next_wake(now, false), Some(now + s5));
        now += s5;
        s.synced(now, Synced::Done);
        s.unread(now, Reread::Same, false);
        assert_eq!(
            s.next_wake(now, false),
            Some(now + Duration::from_secs(3600))
        );
        // Another file can't be read (one stays so for good): from 5 s again.
        s.unread(now, Reread::New, false);
        assert_eq!(s.next_wake(now, false), Some(now + s5));
        // All read: nothing more. A young one alone: one try, 5 s on.
        s.synced(now, Synced::Done);
        s.unread(now, Reread::None, false);
        assert!(!s.due(now + LOOK * 100));
        s.unread(now, Reread::None, true);
        assert_eq!(s.next_wake(now, false), Some(now + s5));
        assert_eq!(s.why(now + s5).to_string(), "a file to read again");
    }

    /// The drive reachable again: waiting work goes at once; a folder waiting for nothing
    /// doesn't sync.
    #[test]
    fn online_lets_waiting_work_go() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        s.synced(t0, Synced::Done);
        s.online(t0);
        assert!(!s.due(t0), "nothing waits");
        s.synced(
            t0,
            Synced::Unfinished {
                progressed: false,
                not_before: None,
            },
        );
        s.online(t0 + ms(1));
        assert!(s.due(t0 + ms(1)), "unfinished work");
        s.synced(t0, Synced::Done);
        s.failed(t0, ErrorClass::Transient, None);
        s.online(t0 + ms(2));
        assert!(s.due(t0 + ms(2)), "a failure's backoff");
    }

    /// A folder that is gone is looked for again at the next look.
    #[test]
    fn later_is_the_next_look() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        assert_eq!(s.later(t0 + ms(10)), LOOK - ms(10));
        assert!(!s.due(t0 + LOOK - ms(1)));
        assert!(s.due(t0 + LOOK));
    }

    #[test]
    fn failures_back_off_doubling_and_waking_forgets_it() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        assert_eq!(
            s.failed(t0, ErrorClass::Transient, None),
            Duration::from_secs(5)
        );
        assert!(!s.due(t0 + Duration::from_secs(4)));
        assert!(s.due(t0 + Duration::from_secs(5)));
        assert_eq!(
            s.failed(t0, ErrorClass::Transient, None),
            Duration::from_secs(10)
        );
        assert_eq!(
            s.failed(t0, ErrorClass::Denied, None),
            MAX_BACKOFF,
            "a refusal is asked rarely"
        );
        s.woke(t0);
        assert!(s.due(t0));
        assert_eq!(s.failed(t0, ErrorClass::Bug, None), FIRST_BACKOFF);
        // A sync now doesn't wait out the backoff, nor forget it.
        s.asked(t0, Why::Asked);
        assert!(s.due(t0));
        assert_eq!(s.failed(t0, ErrorClass::Bug, None), Duration::from_secs(10));
    }

    /// A pause holds syncs until resumed (a timed one's end is the daemon's to tell).
    #[test]
    fn a_pause_holds_syncs_until_resumed() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, true);
        assert!(!s.due(t0), "started paused");
        s.want(Why::Local);
        assert!(!s.due(t0 + Duration::from_secs(3600)));
        assert!(s.resume(t0));
        assert!(!s.paused());
        assert!(s.due(t0));
        s.pause();
        assert!(!s.due(t0));
        assert!(s.resume(t0));
        assert!(!s.resume(t0), "resumed once");
    }

    /// Idle, nothing wakes the runner but the look, and that only while it looks; whatever
    /// time alone would change is woken for, and nothing earlier.
    #[test]
    fn the_next_wake_is_the_first_thing_time_changes() {
        let t0 = Instant::now();
        let s5 = Duration::from_secs(5);
        let mut s = Schedule::new(t0, LOOK, false);
        assert_eq!(s.next_wake(t0, true), Some(t0), "starting: at once");
        s.synced(t0, Synced::Done);
        assert_eq!(s.next_wake(t0, true), Some(t0 + LOOK));
        assert_eq!(s.next_wake(t0, false), None, "idle with a watcher: never");
        for at in [t0 + ms(1), t0 + LOOK - ms(1)] {
            assert!(!s.due(at));
        }

        // A failure's backoff: a change waits for its end.
        let wait = s.failed(t0, ErrorClass::Transient, None);
        assert_eq!(s.next_wake(t0, false), None, "nothing wanted");
        s.want(Why::Local);
        assert_eq!(s.next_wake(t0, false), Some(t0 + wait));
        assert!(!s.due(t0 + wait - ms(1)));
        assert!(s.due(t0 + wait));

        // Unfinished work: its retry.
        s.synced(
            t0,
            Synced::Unfinished {
                progressed: false,
                not_before: None,
            },
        );
        assert_eq!(s.next_wake(t0, false), Some(t0 + s5));
        assert!(s.due(t0 + s5));

        // Paused (a timed pause too: the daemon ends it): no sync, only the look.
        s.pause();
        s.want(Why::Local);
        assert_eq!(s.next_wake(t0, false), None);
        assert_eq!(s.next_wake(t0, true), Some(t0 + LOOK));
    }

    #[test]
    fn a_sync_stopped_by_a_pause_is_still_wanted() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        s.synced(t0, Synced::Stopped);
        assert!(s.due(t0));
    }

    /// A server that says when to ask again isn't asked before then (up to an hour), however
    /// short the backoff.
    #[test]
    fn a_failure_waits_for_the_servers_retry_after() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        let asked = Duration::from_secs(600);
        assert_eq!(s.failed(t0, ErrorClass::RateLimited, Some(asked)), asked);
        assert!(!s.due(t0 + asked - ms(1)));
        assert!(s.due(t0 + asked));
        let day = Duration::from_secs(24 * 3600);
        assert_eq!(
            s.failed(t0, ErrorClass::RateLimited, Some(day)),
            MAX_RETRY_AFTER
        );
    }

    /// A sync that fails shows offline when the drive can't be reached, whatever reported it,
    /// and never for a fault of this computer's own.
    #[test]
    fn offline_is_the_drive_out_of_reach() {
        use hbsync_engine::EngineError;
        use hbsync_engine::exec::Stopped;
        use hbsync_engine::feed::FeedError;
        use hbsync_remote::RemoteError;
        let transient = || RemoteError::Transient("cut".into());
        let offline = [
            EngineError::Stopped(Stopped::Unreachable("cut".into())),
            EngineError::Feed(FeedError::Remote(transient())),
            EngineError::Remote(transient()),
        ];
        for e in offline {
            assert_eq!(shown(e.class()), State::Offline, "{e}");
        }
        let disk = EngineError::Feed(FeedError::Remote(RemoteError::Io(std::io::Error::other(
            "disk",
        ))));
        assert_eq!(shown(disk.class()), State::Failing);
        let denied = EngineError::Remote(RemoteError::Denied(
            "401".into(),
            hbsync_remote::Refusal::Credentials,
        ));
        assert_eq!(shown(denied.class()), State::Denied);
    }

    /// What another identity shares waits where someone else is waited for (the newest
    /// word: before a refusal kept), where its sharer's server refuses the token, or where the
    /// app wants the owner's approval, a kept one of those through what would show offline
    /// too. A server only busy shows offline; this login refused (its credentials, the
    /// drive's key) shows refused; any other failure as it would.
    #[test]
    fn a_share_waits_where_this_login_isnt_what_is_refused() {
        use ErrorClass::{Denied, RateLimited, Refused as Odd, Transient};
        let shared = |class, refusal, waiting, kept: Option<(&str, Refusal)>| {
            let kept = kept.map(|(why, r)| (why.to_owned(), r));
            let s = Showing::shared(class, refusal, (waiting, "now".into()), kept);
            (s.state, s.why, s.needs_approval, s.lacks_key)
        };
        let waits = |why: &str, approval| (State::Waiting, why.to_owned(), approval, false);
        let (token, approval) = (Refusal::Token, Refusal::Permission);
        assert_eq!(shared(Denied, Some(token), None, None), waits("now", false));
        assert_eq!(
            shared(Denied, Some(approval), None, None),
            waits("now", true)
        );
        assert_eq!(
            shared(RateLimited, None, Some("for tom"), None),
            waits("for tom", false)
        );
        // Someone waited for now, an approval kept from before: given since, or theirs would
        // not have been asked.
        assert_eq!(
            shared(
                RateLimited,
                None,
                Some("for tom"),
                Some(("not given", approval))
            ),
            waits("for tom", false)
        );
        // Kept, and nothing answers now: still waiting. Kept, and something else fails: that.
        assert_eq!(
            shared(Transient, None, None, Some(("not given", approval))),
            waits("not given", true)
        );
        let failing = shared(Odd, None, None, Some(("not given", approval)));
        assert_eq!((failing.0, failing.2), (State::Failing, false));
        // A server only busy, which says nothing of whom to wait for: offline, as ever.
        let busy = shared(RateLimited, None, None, None);
        assert_eq!((busy.0, busy.1.as_str()), (State::Offline, "now"));
        // This login's: refused.
        for (refusal, key) in [(Refusal::Credentials, false), (Refusal::NoKey, true)] {
            let refused = shared(Denied, Some(refusal), None, None);
            assert_eq!(refused, (State::Denied, "now".to_owned(), false, key));
            let kept = shared(Transient, None, None, Some(("401", refusal)));
            assert_eq!(kept, (State::Denied, "401".to_owned(), false, key));
        }
    }

    /// A refusal kept shows through what would show offline (a 503 with `Retry-After` too),
    /// not through a fault of this computer's own nor another answer; and says whether for want
    /// of the key.
    #[test]
    fn a_refusal_kept_shows_through_what_would_show_offline() {
        use ErrorClass::{Denied, LocalFault, RateLimited, Refused as Odd, Transient};
        let failed = |class, refusal, kept: Option<(&str, Refusal)>| {
            let kept = kept.map(|(why, r)| (why.to_owned(), r));
            let s = Showing::failed(class, refusal, "now".into(), kept);
            (s.state, s.why, s.lacks_key)
        };
        let (login, key) = (Refusal::Credentials, Refusal::NoKey);
        let shows = |state, why: &str, key| (state, why.to_owned(), key);
        assert_eq!(
            failed(Transient, None, None),
            shows(State::Offline, "now", false)
        );
        assert_eq!(
            failed(Denied, Some(key), None),
            shows(State::Denied, "now", true)
        );
        let kept = Some(("401", login));
        assert_eq!(
            failed(Transient, None, kept),
            shows(State::Denied, "401", false)
        );
        assert_eq!(
            failed(RateLimited, None, kept),
            shows(State::Denied, "401", false)
        );
        assert_eq!(
            failed(LocalFault, None, kept),
            shows(State::Failing, "now", false)
        );
        assert_eq!(failed(Odd, None, kept), shows(State::Failing, "now", false));
        let kept = Some(("no key", key));
        assert_eq!(
            failed(Transient, None, kept),
            shows(State::Denied, "no key", true)
        );
        assert_eq!(
            failed(Denied, Some(login), kept),
            shows(State::Denied, "now", false)
        );
    }

    /// A sync asked for reads the feed first; one that failed leaves that for the next try,
    /// one that ended doesn't.
    #[test]
    fn an_asked_read_outlives_a_failed_sync() {
        let t0 = Instant::now();
        let mut s = Schedule::new(t0, LOOK, false);
        assert!(!s.read(), "a start reads anyway");
        s.asked(t0, Why::Asked);
        assert!(s.read());
        s.failed(t0, ErrorClass::Bug, None);
        assert!(s.read(), "the failed sync may not have read");
        s.synced(t0, Synced::Done);
        assert!(!s.read());
    }
}
