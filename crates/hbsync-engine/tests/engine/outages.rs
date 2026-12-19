//! A remote that fails, refuses, stops or slows a run: retries, stops, order of writes, progress.

use super::*;

#[test]
fn transient_failures_are_retried() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let mut b = Client::new(&server, "b")?;
    a.write("f.txt", "data")?;
    a.remote.faults().fail_next = 2;
    a.sync()?;
    b.remote.faults().cut_download_after = Some(2);
    b.sync()?;
    assert_eq!(b.read_text("f.txt")?, "data");
    Ok(())
}

#[test]
fn a_denied_remote_stops_the_sync_and_loses_nothing() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("kept.txt", "v1")?;
    a.sync()?;
    a.write("kept.txt", "v2")?;
    a.write("new/one.txt", "one")?;
    // The owner revoked the app: every request is refused.
    a.remote.faults().denied = true;
    let before = a.remote.faults().requests;
    a.engine.scan_local()?;
    let err = a
        .engine
        .sync_once("2026-10-09")
        .err()
        .ok_or("sync went through")?;
    assert_eq!(err.class(), hbsync_remote::ErrorClass::Denied, "{err}");
    let requests = a.remote.faults().requests - before;
    assert!(
        requests <= 2,
        "stopped at the first refusal, made {requests} requests"
    );
    assert_eq!(a.read_text("kept.txt")?, "v2");
    assert_eq!(a.read_text("new/one.txt")?, "one");

    // Reads work again but writes are refused: the executor stops at the first write.
    a.remote.faults().denied = false;
    a.remote.faults().deny_writes = true;
    let err = a
        .engine
        .sync_once("2026-10-09")
        .err()
        .ok_or("sync went through")?;
    assert_eq!(err.class(), hbsync_remote::ErrorClass::Denied, "{err}");
    assert_eq!(server.lock().map_err(|_| "poisoned")?.live().count(), 1);

    // Authorized again: the pending work goes through.
    a.remote.faults().deny_writes = false;
    a.sync()?;
    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), a.tree_text(""));
    assert_eq!(b.read_text("kept.txt")?, "v2");
    Ok(())
}

/// A remote that does something after each create, told how many it made: before the create
/// is answered.
pub(super) struct AfterCreates {
    inner: FakeRemote,
    creates: AtomicUsize,
    then: Box<dyn Fn(usize) + Send + Sync>,
}

impl AfterCreates {
    pub(super) fn new(inner: FakeRemote, then: impl Fn(usize) + Send + Sync + 'static) -> Self {
        AfterCreates {
            inner,
            creates: AtomicUsize::new(0),
            then: Box::new(then),
        }
    }

    /// One that asks the engine to stop after `after` creates (a pause or a shutdown arriving
    /// in the middle of a sync).
    fn stopping(inner: FakeRemote, after: usize, stop: &Arc<AtomicBool>) -> Self {
        let stop = Arc::clone(stop);
        Self::new(inner, move |made| {
            if made == after {
                stop.store(true, Ordering::SeqCst);
            }
        })
    }
}

impl Remote for AfterCreates {
    fn changes(&self, cursor: Option<&str>, limit: usize) -> RemoteResult<ChangesPage> {
        self.inner.changes(cursor, limit)
    }
    fn change_refs(&self, cursor: Option<&str>, limit: usize) -> RemoteResult<RefsPage> {
        self.inner.change_refs(cursor, limit)
    }
    fn header(&self, file_id: RemoteFileId) -> RemoteResult<RemoteHeader> {
        self.inner.header(file_id)
    }
    fn holding(
        &self,
        folders: &[hbsync_types::NodeId],
        holds: hbsync_remote::Holds<'_>,
    ) -> RemoteResult<std::collections::HashSet<hbsync_types::NodeId>> {
        self.inner.holding(folders, holds)
    }
    fn create(
        &self,
        node: &NodeMeta,
        payload: Option<Upload<'_>>,
    ) -> RemoteResult<hbsync_types::Written> {
        let made = self.inner.create(node, payload);
        (self.then)(self.creates.fetch_add(1, Ordering::SeqCst) + 1);
        made
    }
    fn update(
        &self,
        target: &Target,
        meta: &NodeMeta,
        payload: Option<Upload<'_>>,
    ) -> RemoteResult<hbsync_types::Written> {
        self.inner.update(target, meta, payload)
    }
    fn delete(&self, files: &[hbsync_types::Doomed]) -> RemoteResult<hbsync_remote::Deletes> {
        self.inner.delete(files)
    }
    fn delete_for_good(
        &self,
        files: &[hbsync_types::Doomed],
    ) -> RemoteResult<hbsync_remote::ForGood> {
        self.inner.delete_for_good(files)
    }
    fn set_removed(
        &self,
        files: &[hbsync_types::Target],
        removed: bool,
    ) -> hbsync_remote::Result<hbsync_remote::Answers<hbsync_types::Written>> {
        self.inner.set_removed(files, removed)
    }
    fn cursor_time(&self, cursor: &str) -> Option<i64> {
        self.inner.cursor_time(cursor)
    }
    fn read(
        &self,
        file_id: RemoteFileId,
        range: Option<std::ops::Range<u64>>,
        sink: &mut dyn std::io::Write,
    ) -> RemoteResult<u64> {
        self.inner.read(file_id, range, sink)
    }
}

/// A remote whose writes take a while, counting how many run at once, and the writes after
/// which the drive held a cycle, and the requests that removed files. Writes ending before
/// `down_until` fail (an outage).
struct SlowWrites {
    inner: FakeRemote,
    running: AtomicUsize,
    most: AtomicUsize,
    cycles: AtomicUsize,
    removals: AtomicUsize,
    down_until: Mutex<Option<std::time::Instant>>,
}

impl SlowWrites {
    fn new(inner: FakeRemote) -> Arc<Self> {
        Arc::new(SlowWrites {
            inner,
            running: AtomicUsize::new(0),
            most: AtomicUsize::new(0),
            cycles: AtomicUsize::new(0),
            removals: AtomicUsize::new(0),
            down_until: Mutex::new(None),
        })
    }

    /// Fails with an outage while one lasts, else runs `f`.
    fn unless_down<T>(&self, f: impl FnOnce() -> RemoteResult<T>) -> RemoteResult<T> {
        let down = self.down_until.lock().map_or(true, |d| {
            d.is_some_and(|until| std::time::Instant::now() < until)
        });
        if down {
            return Err(hbsync_remote::RemoteError::Transient("outage".into()));
        }
        f()
    }

    fn write<T>(&self, f: impl FnOnce() -> T) -> T {
        let now = self.running.fetch_add(1, Ordering::SeqCst) + 1;
        self.most.fetch_max(now, Ordering::SeqCst);
        std::thread::sleep(std::time::Duration::from_millis(20));
        let done = f();
        if self.has_cycle() {
            self.cycles.fetch_add(1, Ordering::SeqCst);
        }
        self.running.fetch_sub(1, Ordering::SeqCst);
        done
    }

    /// Whether some live node on the drive is in a cycle.
    fn has_cycle(&self) -> bool {
        let server = self.inner.server();
        let parents: HashMap<NodeId, NodeId> = server
            .live()
            .filter_map(|h| Some((h.node()?, h.parent)))
            .collect();
        parents.keys().any(|&start| {
            let up = walk::up::<_, ()>(start, |at| Ok(parents.get(&at).map(|&p| ((), p))));
            matches!(
                up,
                Ok(walk::Up {
                    end: walk::End::Cycle,
                    ..
                })
            )
        })
    }
}

impl Remote for SlowWrites {
    fn changes(&self, cursor: Option<&str>, limit: usize) -> RemoteResult<ChangesPage> {
        self.inner.changes(cursor, limit)
    }
    fn change_refs(&self, cursor: Option<&str>, limit: usize) -> RemoteResult<RefsPage> {
        self.inner.change_refs(cursor, limit)
    }
    fn header(&self, file_id: RemoteFileId) -> RemoteResult<RemoteHeader> {
        self.inner.header(file_id)
    }
    fn holding(
        &self,
        folders: &[hbsync_types::NodeId],
        holds: hbsync_remote::Holds<'_>,
    ) -> RemoteResult<std::collections::HashSet<hbsync_types::NodeId>> {
        self.inner.holding(folders, holds)
    }
    fn create(
        &self,
        node: &NodeMeta,
        payload: Option<Upload<'_>>,
    ) -> RemoteResult<hbsync_types::Written> {
        self.write(|| self.unless_down(|| self.inner.create(node, payload)))
    }
    fn update(
        &self,
        target: &Target,
        meta: &NodeMeta,
        payload: Option<Upload<'_>>,
    ) -> RemoteResult<hbsync_types::Written> {
        self.write(|| self.unless_down(|| self.inner.update(target, meta, payload)))
    }
    fn delete(&self, files: &[hbsync_types::Doomed]) -> RemoteResult<hbsync_remote::Deletes> {
        self.inner.delete(files)
    }
    fn delete_for_good(
        &self,
        files: &[hbsync_types::Doomed],
    ) -> RemoteResult<hbsync_remote::ForGood> {
        self.inner.delete_for_good(files)
    }
    fn set_removed(
        &self,
        files: &[hbsync_types::Target],
        removed: bool,
    ) -> hbsync_remote::Result<hbsync_remote::Answers<hbsync_types::Written>> {
        self.removals.fetch_add(1, Ordering::SeqCst);
        self.write(|| self.unless_down(|| self.inner.set_removed(files, removed)))
    }
    fn cursor_time(&self, cursor: &str) -> Option<i64> {
        self.inner.cursor_time(cursor)
    }
    fn read(
        &self,
        file_id: RemoteFileId,
        range: Option<std::ops::Range<u64>>,
        sink: &mut dyn std::io::Write,
    ) -> RemoteResult<u64> {
        self.inner.read(file_id, range, sink)
    }
}

/// Folder creates and renames run on the worker pool, several at once, and deletes together in
/// one request, each still after what it depends on: a folder before what goes into it, and
/// before what is in it when it goes.
#[test]
fn remote_writes_run_together_in_dependency_order() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let slow = SlowWrites::new(a.remote.clone());
    a.restart_with(Box::new(Arc::clone(&slow)), |_| {})?;
    a.write("keep.txt", "k")?; // deleting every file would be held (the mass-delete guard)
    for i in 0..12 {
        fs::create_dir_all(a.root.join(format!("d{i}/sub/deeper")))?;
        a.write(&format!("d{i}/sub/f.txt"), format!("{i}"))?;
    }
    let mut b = Client::new(&server, "b")?;
    let mut check = |a: &mut Client, what: &str| -> R {
        let report = a.sync()?;
        assert!(report.failed.is_empty(), "{what}: {report:?}");
        let again = a.engine.sync_once("2026-10-08")?;
        assert!(again.is_idle(), "{what}: all done: {again:?}");
        let most = slow.most.swap(0, Ordering::SeqCst);
        assert!(most > 1 || what == "deletes", "{what}: one write at a time");
        assert_eq!(slow.cycles.load(Ordering::SeqCst), 0, "{what}");
        b.sync()?;
        assert_eq!(b.tree_text(""), a.tree_text(""), "{what}");
        Ok(())
    };
    check(&mut a, "creates")?;
    for i in 0..12 {
        fs::rename(a.root.join(format!("d{i}")), a.root.join(format!("e{i}")))?;
    }
    check(&mut a, "renames")?;
    for i in 0..12 {
        fs::remove_dir_all(a.root.join(format!("e{i}")))?;
    }
    check(&mut a, "deletes")?;
    // 48 removals, a request for each level: the folders, then `sub`, then what is in that.
    assert_eq!(slow.removals.load(Ordering::SeqCst), 3);
    assert_eq!(server.lock().map_err(|_| "poisoned")?.live().count(), 1);
    Ok(())
}

/// Two moves that turn a nesting around (B out of A, A into B's child C) don't run together:
/// the drive never holds a cycle, not even for a moment.
#[test]
fn moves_that_turn_a_nesting_around_never_make_a_cycle() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let slow = SlowWrites::new(a.remote.clone());
    a.restart_with(Box::new(Arc::clone(&slow)), |_| {})?;
    fs::create_dir_all(a.root.join("A/B/C"))?;
    a.write("keep.txt", "k")?;
    a.sync()?;
    fs::rename(a.root.join("A/B"), a.root.join("B"))?;
    fs::rename(a.root.join("A"), a.root.join("B/C/A"))?;
    let report = a.sync()?;
    assert!(report.failed.is_empty(), "{report:?}");
    assert_eq!(
        slow.cycles.load(Ordering::SeqCst),
        0,
        "a cycle on the drive"
    );
    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), a.tree_text(""));
    assert!(b.root.join("B/C/A").is_dir());
    Ok(())
}

/// A folder's delete waits for an edited file moving out of it in the same batch: one sync
/// does both.
#[test]
fn a_folder_goes_after_an_edited_file_moves_out_of_it() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("keep.txt", "k")?;
    a.write("F/c.txt", "v1")?;
    a.sync()?;
    // Moved, then edited (seen apart: one node, moved with new bytes).
    fs::rename(a.root.join("F/c.txt"), a.root.join("c.txt"))?;
    a.engine.scan_local()?;
    a.write("c.txt", "version 2")?;
    fs::remove_dir_all(a.root.join("F"))?;
    a.engine.scan_local()?;
    let report = a.engine.sync_once("2026-10-09")?;
    assert!(report.failed.is_empty(), "{report:?}");
    assert!(report.pending == 0, "{report:?}");
    let live = server.lock().map_err(|_| "poisoned")?.live_names();
    assert_eq!(live, ["c.txt", "keep.txt"]);
    Ok(())
}

/// A short outage that fails many writes at once on the pool counts as one failure: the run
/// pauses, and the rest goes through in the same sync.
#[test]
fn a_short_outage_during_many_writes_pauses_and_goes_on() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    let slow = SlowWrites::new(a.remote.clone());
    a.restart_with(Box::new(Arc::clone(&slow)), |_| {})?;
    a.write("keep.txt", "k")?;
    for i in 0..20 {
        fs::create_dir_all(a.root.join(format!("d{i:02}")))?;
    }
    a.sync()?;
    for i in 0..20 {
        fs::rename(
            a.root.join(format!("d{i:02}")),
            a.root.join(format!("e{i:02}")),
        )?;
    }
    a.engine.scan_local()?;
    // Down for 50 ms: the eight renames in flight fail together, and the next round too.
    // Counted one by one, they would end the run as unreachable.
    *slow.down_until.lock().map_err(|_| "poisoned")? =
        Some(std::time::Instant::now() + std::time::Duration::from_millis(50));
    let report = a.engine.sync_once("2026-10-09")?;
    assert!(report.failed.is_empty(), "{report:?}");
    let mut expected: Vec<String> = (0..20).map(|i| format!("e{i:02}")).collect();
    expected.push("keep.txt".into());
    assert_eq!(
        server.lock().map_err(|_| "poisoned")?.live_names(),
        expected
    );
    Ok(())
}

#[test]
fn a_stopped_sync_keeps_what_it_did_and_the_next_one_finishes() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    for i in 0..10 {
        fs::create_dir_all(a.root.join(format!("d{i}")))?;
    }
    for i in 0..5 {
        a.write(&format!("f{i}.txt"), format!("{i}"))?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let remote = AfterCreates::stopping(a.remote.clone(), 3, &stop);
    a.restart_with(Box::new(remote), |_| {})?;
    a.engine.set_stop(Arc::clone(&stop));
    a.engine.scan_local()?;
    let report = a.engine.sync_once("2026-10-09")?;
    assert!(report.stopped, "{report:?}");
    let live = server.lock().map_err(|_| "poisoned")?.live().count();
    assert!((3..15).contains(&live), "stopped part way: {live} of 15 up");
    assert_eq!(report.ops_done, live, "what was done is reported");
    assert!(report.pending > 0);

    // While the flag is set, a sync stops before doing anything.
    let report = a.engine.sync_once("2026-10-09")?;
    assert!(report.stopped && report.ops_done == 0, "{report:?}");
    assert_eq!(server.lock().map_err(|_| "poisoned")?.live().count(), live);

    // Resumed: the rest goes up, and another device gets everything.
    stop.store(false, Ordering::SeqCst);
    a.sync()?;
    assert_eq!(server.lock().map_err(|_| "poisoned")?.live().count(), 15);
    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), a.tree_text(""));
    Ok(())
}

/// The progress total holds every byte of the plan from the start, not only the batches that
/// have started.
#[test]
fn progress_knows_the_whole_plan_up_front() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    for i in 0..5 {
        a.write(&format!("d{i}/f.txt"), "0123456789")?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let remote = AfterCreates::stopping(a.remote.clone(), 2, &stop);
    a.restart_with(Box::new(remote), |_| {})?;
    a.engine.set_stop(Arc::clone(&stop));
    a.engine.scan_local()?;
    let report = a.engine.sync_once("2026-10-11")?;
    assert!(report.stopped, "{report:?}");
    let progress = a.engine.progress().get();
    assert_eq!(progress.bytes_total, 50, "{progress:?}");
    assert!(progress.bytes_done < 50, "stopped part way: {progress:?}");
    Ok(())
}

/// A file a round leaves undone is planned again by a later round of the same sync: it and
/// its bytes are in the totals once (#588: "71 GB of 334 GB" for a folder of 152 GB).
#[test]
fn a_file_planned_again_counts_once() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("a.txt", "0123456789")?;
    a.write("b.txt", "0123456789")?;
    a.write("stuck.txt", "0123456789")?;
    a.remote.faults().fail_writes_named = Some("stuck.txt".into());
    a.engine.scan_local()?;
    let report = a.engine.sync_once("2026-12-18")?;
    assert!(report.rounds > 1, "stuck.txt was planned again: {report:?}");
    assert_eq!((report.ops_done, report.pending), (2, 1), "{report:?}");
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (2, 3));
    assert_eq!(progress.bytes_total, 30, "{progress:?}");

    // The next sync isn't that one going on (it ended by itself): counted anew, and done.
    assert!(!a.engine.goes_on());
    a.remote.faults().fail_writes_named = None;
    let report = a.engine.sync_once("2026-12-18")?;
    assert_eq!((report.ops_done, report.pending), (1, 0), "{report:?}");
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (1, 1));
    assert_eq!((progress.bytes_done, progress.bytes_total), (10, 10));
    Ok(())
}

/// A sync stopped part way (a pause) is followed by one that goes on with its counts: all
/// five files, not only those that were left (#588).
#[test]
fn a_stopped_sync_is_gone_on_with_its_counts() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    for i in 0..5 {
        a.write(&format!("f{i}.txt"), "0123456789")?;
    }
    let stop = Arc::new(AtomicBool::new(false));
    let remote = AfterCreates::stopping(a.remote.clone(), 2, &stop);
    a.restart_with(Box::new(remote), |cfg| cfg.exec.transfer.workers = 1)?;
    a.engine.set_stop(Arc::clone(&stop));
    a.engine.scan_local()?;
    let report = a.engine.sync_once("2026-12-18")?;
    assert!(report.stopped && report.pending > 0, "{report:?}");
    let progress = a.engine.progress().get();
    assert_eq!(progress.files_total, 5, "{progress:?}");
    let done = progress.files_done;
    assert!((2..5).contains(&done), "stopped part way: {progress:?}");
    assert!(a.engine.goes_on());

    stop.store(false, Ordering::SeqCst);
    let report = a.engine.sync_once("2026-12-18")?;
    assert_eq!(report.ops_done as u64, 5 - done, "{report:?}");
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (5, 5));
    assert_eq!((progress.bytes_done, progress.bytes_total), (50, 50));
    Ok(())
}

/// A pause the sync notices on its sweep's last page, before that page did anything, is
/// gone on with too (#588): the sweep ends there with nothing done, which doesn't hide the
/// stop.
#[test]
fn a_sync_stopped_before_its_last_page_began_is_gone_on_with() -> R {
    use hbsync_engine::testkit::AfterPlan;
    let server = server();
    // Stopped once the second page (the sweep's last) is planned: counted, nothing of it done.
    let stop = Arc::new(AtomicBool::new(false));
    let hook = {
        let (stop, plans) = (Arc::clone(&stop), AtomicUsize::new(0));
        AfterPlan(Arc::new(move || {
            if plans.fetch_add(1, Ordering::SeqCst) == 1 {
                stop.store(true, Ordering::SeqCst);
            }
        }))
    };
    // A page of two a sync: the first sync sends two files and is cut by its round limit.
    let mut a = Client::with_config(&server, "a", move |cfg| {
        cfg.batch = 2;
        cfg.max_rounds = 1;
        cfg.after_plan = Some(hook.clone());
    })?;
    for i in 0..3 {
        a.write(&format!("f{i}.txt"), "0123456789")?;
    }
    a.engine.set_stop(Arc::clone(&stop));
    a.engine.scan_local()?;
    a.engine.sync_once("2026-12-18")?;
    let report = a.engine.sync_once("2026-12-18")?;
    assert!(report.stopped && report.ops_done == 0, "{report:?}");
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (2, 3));
    assert!(a.engine.goes_on());

    // Resumed: the third file goes up, after a sync whose page holds the first two (sent,
    // nothing to do for them yet), and all three are in the counts.
    stop.store(false, Ordering::SeqCst);
    for _ in 0..10 {
        if a.engine.sync_once("2026-12-18")?.ops_done > 0 {
            break;
        }
    }
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (3, 3));
    Ok(())
}

/// A sync that fails part way (the drive out of reach, the login refused) is tried again by
/// one that goes on with its counts (#588).
#[test]
fn a_failed_sync_is_gone_on_with_its_counts() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    for i in 0..3 {
        a.write(&format!("f{i}.txt"), "0123456789")?;
    }
    let refusing = a.remote.clone();
    let remote = AfterCreates::new(a.remote.clone(), move |made| {
        if made == 1 {
            refusing.faults().denied = true;
        }
    });
    a.restart_with(Box::new(remote), |cfg| cfg.exec.transfer.workers = 1)?;
    a.engine.scan_local()?;
    let err = a
        .engine
        .sync_once("2026-12-18")
        .err()
        .ok_or("it went through")?;
    assert_eq!(err.class(), hbsync_remote::ErrorClass::Denied, "{err}");
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (1, 3));
    assert!(a.engine.goes_on());

    a.remote.faults().denied = false;
    a.engine.sync_once("2026-12-18")?;
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (3, 3));
    assert_eq!((progress.bytes_done, progress.bytes_total), (30, 30));
    assert!(!a.engine.goes_on());
    Ok(())
}

/// A sync that goes on and fails before it plans anything (the drive out of reach as it
/// starts) leaves the counts to the one after it (#588).
#[test]
fn a_sync_that_goes_on_and_fails_at_once_keeps_the_counts() -> R {
    let server = server();
    let mut a = Client::with_config(&server, "a", |cfg| {
        cfg.batch = 2;
        cfg.max_rounds = 1;
    })?;
    for i in 0..4 {
        a.write(&format!("f{i}.txt"), "0123456789")?;
    }
    a.engine.scan_local()?;
    a.engine.sync_once("2026-12-18")?;
    assert!(a.engine.goes_on());
    a.remote.faults().denied = true;
    assert!(a.engine.sync_once("2026-12-18").is_err());
    assert!(a.engine.goes_on(), "all it counted is done, and it goes on");
    a.remote.faults().denied = false;
    a.engine.sync_once("2026-12-18")?;
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (4, 4));
    Ok(())
}

/// An upload has no resume: what a try that broke off sent comes off the bytes done, which
/// its next try sends again, so they never run ahead of the total (#588).
#[test]
fn a_broken_uploads_bytes_come_off_the_count() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    a.write("big.bin", vec![7u8; 300_000])?;
    a.remote.faults().cut_upload_after = Some(100_000);
    a.engine.scan_local()?;
    let report = a.engine.sync_once("2026-12-18")?;
    assert_eq!((report.ops_done, report.pending), (0, 1), "{report:?}");
    let progress = a.engine.progress().get();
    assert_eq!((progress.bytes_done, progress.bytes_total), (0, 300_000));
    let report = a.engine.sync_once("2026-12-18")?;
    assert_eq!((report.ops_done, report.pending), (1, 0), "{report:?}");
    let progress = a.engine.progress().get();
    assert_eq!(
        (progress.bytes_done, progress.bytes_total),
        (300_000, 300_000)
    );
    Ok(())
}

/// A sync cut short by its round limit is followed by one that goes on where it stopped,
/// with its counts: what is shown doesn't start over with what is left (#588). What is synced
/// after one of them ended by itself counts anew.
#[test]
fn a_sync_that_goes_on_keeps_its_counts() -> R {
    let server = server();
    let mut a = Client::with_config(&server, "a", |cfg| {
        cfg.batch = 2;
        cfg.max_rounds = 1;
    })?;
    for i in 0..5 {
        a.write(&format!("f{i}.txt"), "0123456789")?;
    }
    a.engine.scan_local()?;
    // Two files a sync: its one round plans a page of two.
    for (done, unfinished) in [(2, true), (4, true), (5, false)] {
        let report = a.engine.sync_once("2026-12-18")?;
        assert_eq!(report.unfinished, unfinished, "{report:?}");
        assert_eq!(a.engine.goes_on(), unfinished);
        let progress = a.engine.progress().get();
        assert_eq!((progress.files_done, progress.files_total), (done, done));
        assert_eq!(
            (progress.bytes_done, progress.bytes_total),
            (done * 10, done * 10)
        );
    }
    // (What was uploaded is settled by later rounds, two nodes a sync here: till one ends by
    // itself, they go on.)
    for _ in 0..10 {
        if !a.engine.sync_once("2026-12-18")?.unfinished {
            break;
        }
    }
    assert!(!a.engine.goes_on());
    a.write("later.txt", "0123")?;
    a.engine.scan_local()?;
    for _ in 0..10 {
        if a.engine.sync_once("2026-12-18")?.ops_done > 0 {
            break;
        }
    }
    let progress = a.engine.progress().get();
    assert_eq!((progress.files_done, progress.files_total), (1, 1));
    assert_eq!((progress.bytes_done, progress.bytes_total), (4, 4));
    Ok(())
}

/// When the remote stops answering mid-plan, the run gives up after a few transient errors in
/// a row (pausing between them) instead of trying every queued operation four times.
#[test]
fn a_dead_remote_ends_the_run_early_and_loses_nothing() -> R {
    let server = server();
    let mut a = Client::new(&server, "a")?;
    for i in 0..60 {
        a.write(&format!("f{i:02}.txt"), format!("content {i}"))?;
    }
    a.engine.scan_local()?;
    // The feed answers, then nothing does.
    a.remote.faults().script = std::iter::once(false)
        .chain(std::iter::repeat_n(true, 10_000))
        .collect();
    let before = a.remote.faults().requests;
    let err = a
        .engine
        .sync_once("2026-10-09")
        .err()
        .ok_or("sync went through")?;
    assert!(
        matches!(
            err,
            hbsync_engine::EngineError::Stopped(hbsync_engine::exec::Stopped::Unreachable(_))
        ),
        "{err}"
    );
    // Trying every op four times would be 240 requests. An outage stops the pool, and the
    // writes in flight count as one failure: a pool's worth (8) at most for each of the 6.
    let requests = a.remote.faults().requests - before;
    assert!(requests <= 50, "gave up after {requests} requests");
    assert_eq!(server.lock().map_err(|_| "poisoned")?.live().count(), 0);

    // Back up: everything goes through.
    a.remote.faults().script.clear();
    a.sync()?;
    let mut b = Client::new(&server, "b")?;
    b.sync()?;
    assert_eq!(b.tree_text(""), a.tree_text(""));
    assert_eq!(b.tree_text("").len(), 60);
    Ok(())
}
