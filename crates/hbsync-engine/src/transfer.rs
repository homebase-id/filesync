//! Running transfers in parallel: a bounded worker pool, priorities, and a bandwidth cap.
//!
//! Workers only move bytes (network and temp files). Everything that touches the state DB or
//! places files in the sync root happens on the caller's thread, before ([`Job`] preparation)
//! and after (the `commit` callback), so the DB keeps a single writer.
//!
//! Order: removals first (they move no bytes; a request takes [`BATCH_FILES`]), then smallest
//! first, so many small files aren't stuck behind one large one.
//!
//! Small files wait on round trips, so many run at once. Large ones wait on bandwidth, so only
//! a few do: more wouldn't move bytes faster, each would just finish later (and an upload cut
//! off starts over).

use std::collections::VecDeque;
use std::io::{self, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use hbsync_fileio::{CompletedFile, FileIoError, HashAlgorithm, PartialFile, hash_file};
use hbsync_platform::Fingerprint;
use hbsync_remote::{
    Answers, BATCH_FILES, ErrorClass, NodeMeta, Pace, Planned, Remote, RemoteError, Upload,
};
use hbsync_types::activity::SyncedKind;

#[cfg(doc)]
use crate::activity::Counters;
use hbsync_types::{ContentHash, NodeId, RemoteFileId, Target, Written};

use crate::policy::{InRun, policy};

#[derive(Debug, Clone, Copy)]
pub struct TransferConfig {
    /// Concurrent transfers.
    pub workers: usize,
    /// Concurrent transfers of large files, the rest of the workers being free for small ones.
    pub large_at_once: usize,
    /// Size from which a file counts as large, in bytes.
    pub large_from: u64,
    /// Combined bandwidth cap for all transfers, bytes per second.
    pub max_bytes_per_sec: Option<u64>,
}

impl Default for TransferConfig {
    fn default() -> Self {
        TransferConfig {
            workers: 8,
            large_at_once: 2,
            large_from: 8 << 20,
            max_bytes_per_sec: None,
        }
    }
}

/// A token bucket shared by all workers. Holds at most one second of tokens.
#[derive(Debug)]
pub(crate) struct Throttle {
    rate: f64,
    state: Mutex<(f64, Instant)>,
}

impl Throttle {
    pub(crate) fn new(bytes_per_sec: u64) -> Self {
        let rate = bytes_per_sec.max(1) as f64;
        Throttle {
            rate,
            state: Mutex::new((0.0, Instant::now())),
        }
    }

    /// Blocks until `n` bytes may pass.
    pub(crate) fn take(&self, n: usize) {
        let wait = {
            let Ok(mut s) = self.state.lock() else { return };
            let now = Instant::now();
            let (tokens, last) = &mut *s;
            *tokens =
                (*tokens + now.duration_since(*last).as_secs_f64() * self.rate).min(self.rate);
            *last = now;
            *tokens -= n as f64;
            if *tokens < 0.0 {
                Duration::from_secs_f64(-*tokens / self.rate)
            } else {
                Duration::ZERO
            }
        };
        if !wait.is_zero() {
            std::thread::sleep(wait);
        }
    }
}

/// What every byte of a transfer goes through: the bandwidth cap, if any, and the count of
/// bytes moved, if anyone watches.
#[derive(Debug, Default)]
pub(crate) struct Meter<'a> {
    pub throttle: Option<Throttle>,
    pub moved: Option<&'a AtomicU64>,
}

/// One upload's bytes through a [`Meter`], counted for themselves too, so that it ends as
/// its file's size in the count of bytes moved, or as nothing (filesync #588: bytes done ran
/// ahead of the total, which holds each file's size once). An upload has no resume: what a
/// try that fails sent is sent again by the next. And what is sent isn't the file's size to
/// the byte (encrypted, up to a block more). A download's bytes stay as they came: its
/// partial file is gone on with (where it isn't, a hash that doesn't fit or a file changed
/// on the drive meanwhile, they count twice).
struct OneUpload<'a> {
    meter: &'a Meter<'a>,
    sent: AtomicU64,
}

impl Pace for OneUpload<'_> {
    fn take(&self, bytes: usize) {
        self.meter.take(bytes);
        self.sent.fetch_add(bytes as u64, Ordering::Relaxed);
    }
}

impl OneUpload<'_> {
    /// The try ended: its bytes count as `size`, whatever it sent.
    fn ended_as(&self, size: u64) {
        if let Some(moved) = self.meter.moved {
            let sent = self.sent.load(Ordering::Relaxed);
            moved.fetch_add(size.saturating_sub(sent), Ordering::Relaxed);
            moved.fetch_sub(sent.saturating_sub(size), Ordering::Relaxed);
        }
    }
}

/// Uploads: the remote paces what it sends.
impl Pace for Meter<'_> {
    fn take(&self, bytes: usize) {
        if let Some(t) = &self.throttle {
            t.take(bytes);
        }
        if let Some(moved) = self.moved {
            moved.fetch_add(bytes as u64, Ordering::Relaxed);
        }
    }
}

/// A writer whose bytes go through a [`Meter`].
#[derive(Debug)]
pub(crate) struct MeteredWrite<'a, W> {
    pub inner: W,
    pub meter: &'a Meter<'a>,
}

impl<W: Write> Write for MeteredWrite<'_, W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let max = buf.len().min(64 * 1024);
        self.meter.take(max);
        self.inner.write(&buf[..max])
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Bytes of a download gathered before they are written to its temp file.
const DOWNLOAD_BUFFER: usize = 64 * 1024;

/// A download: the payload of `file_id`, verified against `expected`, into the temp folder.
#[derive(Debug, Clone)]
pub struct Download {
    pub node: NodeId,
    pub file_id: RemoteFileId,
    pub expected: ContentHash,
    pub size: u64,
    /// Applied to the temp file before it becomes visible; `None` (a file the drive has no
    /// date for) leaves the file's own.
    pub mtime_ms: Option<i64>,
    pub executable: Option<bool>,
    pub tmp_dir: PathBuf,
    /// Identifies the exact content, so a partial file is only resumed for the same bytes.
    pub key: String,
    /// The hash the `local` rows keep (computed too if the remote uses another algorithm).
    pub local_algorithm: HashAlgorithm,
}

/// The byte-moving half of a transfer.
#[derive(Debug, Clone)]
pub enum Job {
    Download(Download),
    /// Uploads the file at `path` as `meta`: a create, or with `target` an update of that
    /// file at that version. `hash` is of its bytes as they were when its fingerprint was
    /// `seen`, or they are hashed as they are sent: sent only while the file still shows it.
    Upload {
        meta: NodeMeta,
        target: Option<Target>,
        /// The folder the file is in on the drive, for an update ([`Remote::update_from`]).
        from: Option<NodeId>,
        path: PathBuf,
        hash: SendHash,
        size: u64,
        seen: Fingerprint,
    },
    /// Writes `meta` without bytes: a create, or with `target` an update of that node at that
    /// version (a folder restored, a rename or move, tags, a removal, an executable bit
    /// changed alone).
    Meta {
        meta: NodeMeta,
        target: Option<Target>,
        /// The folder the node is in on the drive, for an update ([`Remote::update_from`]).
        from: Option<NodeId>,
    },
}

/// The content hash an upload goes with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendHash {
    /// Of the bytes as the scan read them: the drive refuses others.
    Known(ContentHash),
    /// A new file hashed as it is sent, with this algorithm (sync semantics §3, Hash on send):
    /// the write's answer gives the hash of the bytes sent.
    OnSend(HashAlgorithm),
}

impl SendHash {
    pub fn known(self) -> Option<ContentHash> {
        match self {
            SendHash::Known(h) => Some(h),
            SendHash::OnSend(_) => None,
        }
    }
}

impl Job {
    pub fn node(&self) -> NodeId {
        match self {
            Job::Download(d) => d.node,
            Job::Upload { meta, .. } | Job::Meta { meta, .. } => meta.node,
        }
    }

    /// The file it reads or writes at a version it knows; `None` for a create.
    pub(crate) fn file_id(&self) -> Option<RemoteFileId> {
        match self {
            Job::Download(d) => Some(d.file_id),
            Job::Upload { target, .. } | Job::Meta { target, .. } => {
                target.as_ref().map(|t| t.at.file_id)
            }
        }
    }

    pub fn size(&self) -> u64 {
        match self {
            Job::Download(Download { size, .. }) | Job::Upload { size, .. } => *size,
            Job::Meta { .. } => 0,
        }
    }

    /// What a job that moves bytes shows as once done ([`crate::activity::kind_of`] of its
    /// operation).
    pub fn shows(&self) -> Option<SyncedKind> {
        match self {
            Job::Download(_) => Some(SyncedKind::Downloaded),
            Job::Upload { .. } => Some(SyncedKind::Uploaded),
            Job::Meta { .. } => None,
        }
    }

    /// The file a removal (to Recently deleted) removes, at the version it knows: a write of the
    /// removal alone (`prepare_remove` writes the node as the mirror has it), which goes with
    /// others in one request ([`Remote::set_removed`]).
    /// A node of the part of the drive a role folder's engine leaves out isn't one: its write
    /// goes to the remote's guard as an update ([`NodeId::OUTSIDE`]).
    fn removal(&self) -> Option<&Target> {
        match self {
            Job::Meta {
                meta,
                target: Some(target),
                ..
            } if meta.removed && ![meta.node, meta.parent].contains(&NodeId::OUTSIDE) => {
                Some(target)
            }
            _ => None,
        }
    }
}

/// What a worker takes on: a job, or removals sent together.
enum Task {
    One(Box<Job>),
    Removals(Vec<Job>),
}

/// What a job produced.
#[derive(Debug)]
pub enum JobResult {
    Downloaded {
        file: CompletedFile,
        local_hash: ContentHash,
    },
    /// An upload or a [`Job::Meta`] landed. Of an upload, the file's own change time at the
    /// look before its first byte was read, for the item's row ([`Sent::ctime_ns`]).
    ///
    /// [`Sent::ctime_ns`]: crate::settle::Sent::ctime_ns
    Written(Written, Option<i64>),
    Failed(JobError),
}

#[derive(Debug, thiserror::Error)]
pub enum JobError {
    #[error(transparent)]
    Remote(#[from] RemoteError),
    #[error(transparent)]
    File(#[from] FileIoError),
    #[error(transparent)]
    Io(#[from] io::Error),
    /// An upload's file changed since it was hashed: left for the scan its change brings.
    #[error("changed since it was hashed")]
    Changed,
}

impl JobError {
    /// What it means ([`ErrorClass`]).
    pub fn class(&self) -> ErrorClass {
        match self {
            JobError::Remote(e) => e.class(),
            JobError::File(e) => e.class(),
            JobError::Io(e) => ErrorClass::of_io(e),
            JobError::Changed => ErrorClass::Stale,
        }
    }
}

/// Runs `jobs` on a worker pool: removals together, then smaller jobs first. `commit` is called
/// on this thread for every finished job, in completion order. A small download's file isn't
/// durable yet: `hbsync_fileio::sync_completed` before putting it in place.
pub fn run_jobs(
    remote: &dyn Remote,
    cfg: TransferConfig,
    jobs: Vec<Job>,
    mut commit: impl FnMut(Job, JobResult),
) {
    run_jobs_while(remote, cfg, None, None, None, jobs, |ran| {
        for (job, result) in ran {
            commit(job, result);
        }
        true
    });
}

/// [`run_jobs`], until `commit` returns `false`, `halt` is set, or the remote is out (a job
/// failed for now, [`InRun::Backoff`]: the next would too). Jobs not
/// started by then are dropped; jobs already running finish and are committed. After the
/// drive said it is full ([`InRun::HoldUploads`]), the uploads not started are dropped. `commit` is given every job that
/// finished since the last call, each with its result (removals answered by one request
/// together, to record in one go); with none when nothing finished for `every`, for what the
/// caller does as time passes (one wake-up each time, while jobs run). A small download's
/// file may not be durable yet: the
/// caller makes it so before putting it in place (`hbsync_fileio::sync_completed`). The bytes
/// moved are added to `moved`.
pub(crate) fn run_jobs_while(
    remote: &dyn Remote,
    cfg: TransferConfig,
    moved: Option<&AtomicU64>,
    halt: Option<&AtomicBool>,
    every: Option<Duration>,
    jobs: Vec<Job>,
    mut commit: impl FnMut(Vec<(Job, JobResult)>) -> bool,
) {
    let (removals, mut jobs): (Vec<Job>, Vec<Job>) =
        jobs.into_iter().partition(|j| j.removal().is_some());
    jobs.sort_by_key(Job::size);
    // Removals first, a request for each batch Homebase takes ([`BATCH_FILES`]): they move
    // no bytes; a level of more goes in requests that run at once, on the workers.
    let mut tasks = VecDeque::new();
    let mut removals = removals.into_iter();
    loop {
        let batch: Vec<Job> = removals.by_ref().take(BATCH_FILES).collect();
        if batch.is_empty() {
            break;
        }
        tasks.push_back(Task::Removals(batch));
    }
    tasks.extend(jobs.into_iter().map(|j| Task::One(Box::new(j))));
    let workers = cfg.workers.min(tasks.len()).max(1);
    let queue = Mutex::new(Queue {
        jobs: tasks,
        large: 0,
        large_from: cfg.large_from,
        large_at_once: cfg.large_at_once.max(1),
        uploads_dropped: false,
    });
    let meter = Meter {
        throttle: cfg.max_bytes_per_sec.map(Throttle::new),
        moved,
    };
    let out = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<Vec<(Job, JobResult)>>();
    std::thread::scope(|scope| {
        for _ in 0..workers {
            let tx = tx.clone();
            let queue = &queue;
            let meter = &meter;
            let out = &out;
            scope.spawn(move || {
                // Workers take the next job without waiting for the commits: a halt or an
                // outage is seen here, or fast jobs would all have started before it counted.
                while !out.load(Ordering::Relaxed)
                    && !halt.is_some_and(|h| h.load(Ordering::Relaxed))
                    && let Some(task) = queue.lock().ok().and_then(|mut q| q.take())
                {
                    let results = match task {
                        Task::One(job) => {
                            let result = run_job(remote, &job, meter);
                            if let Ok(mut q) = queue.lock() {
                                q.finished(&job);
                            }
                            vec![(*job, result)]
                        }
                        Task::Removals(jobs) => remove(remote, jobs),
                    };
                    let failed = results.iter().filter_map(|(_, result)| match result {
                        JobResult::Failed(e) => Some(policy(e.class()).in_run),
                        _ => None,
                    });
                    for in_run in failed {
                        match in_run {
                            // The next would fail the same way. (A write on its way to
                            // another identity's drive ends its batch so too: what didn't
                            // start is looked at again, the writes against the hold of them
                            // after a few in a row, and what comes down starts anew. The
                            // workers are ahead of the commits: left to those, a whole
                            // batch of writes is sent before the hold is heard of.)
                            InRun::Backoff => out.store(true, Ordering::Relaxed),
                            // Out of storage: no other upload sends its bytes to hear so too
                            // (they go back to the caller, which holds them).
                            InRun::HoldUploads => {
                                if let Ok(mut q) = queue.lock() {
                                    q.drop_uploads();
                                }
                            }
                            _ => {}
                        }
                    }
                    if tx.send(results).is_err() {
                        break;
                    }
                }
            });
        }
        drop(tx);
        // Everything that finished meanwhile, committed together (downloads share one
        // barrier for their bytes).
        loop {
            let ran = match every {
                Some(every) => rx.recv_timeout(every),
                None => rx.recv().map_err(|_| mpsc::RecvTimeoutError::Disconnected),
            };
            let mut ran = match ran {
                Ok(ran) => ran,
                Err(mpsc::RecvTimeoutError::Timeout) => Vec::new(),
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            };
            ran.extend(rx.try_iter().flatten());
            if !commit(ran)
                && let Ok(mut q) = queue.lock()
            {
                q.jobs.clear();
            }
        }
    });
}

/// Jobs not started yet, and how many large ones are running. `jobs` are the removals, then
/// the rest smallest first, as [`run_jobs_while`] queues them; none are added later
/// ([`Queue::take`] relies on it).
struct Queue {
    jobs: VecDeque<Task>,
    large: usize,
    large_from: u64,
    large_at_once: usize,
    uploads_dropped: bool,
}

impl Queue {
    fn is_large(&self, job: &Job) -> bool {
        job.size() >= self.large_from
    }

    /// The next job, unless it is large and the large ones' slots are all taken. Jobs go
    /// smallest first, so then only large ones are left: the workers holding the slots take
    /// them on, so the one asking can end.
    fn take(&mut self) -> Option<Task> {
        if let Some(Task::One(job)) = self.jobs.front()
            && self.is_large(job)
        {
            if self.large >= self.large_at_once {
                return None;
            }
            self.large += 1;
        }
        self.jobs.pop_front()
    }

    /// Drops the uploads not started (once: none are added later).
    fn drop_uploads(&mut self) {
        if !std::mem::replace(&mut self.uploads_dropped, true) {
            self.jobs
                .retain(|t| !matches!(t, Task::One(job) if matches!(**job, Job::Upload { .. })));
        }
    }

    fn finished(&mut self, job: &Job) {
        self.large -= usize::from(self.is_large(job));
    }
}

/// Writes `meta` (and `upload`): a create, or with `target` an update at that version, of a
/// node the drive has in the folder `from`, where that is known.
fn write(
    remote: &dyn Remote,
    meta: &NodeMeta,
    target: Option<&Target>,
    from: Option<NodeId>,
    upload: Option<Upload<'_>>,
) -> Result<Written, RemoteError> {
    match (target, from) {
        (None, _) => remote.create(meta, upload),
        (Some(t), Some(from)) => remote.update_from(t, meta, upload, from),
        (Some(t), None) => remote.update(t, meta, upload),
    }
}

fn run_job(remote: &dyn Remote, job: &Job, meter: &Meter<'_>) -> JobResult {
    let result = match job {
        Job::Download(d) => download(remote, d, meter),
        Job::Upload {
            meta,
            target,
            from,
            path,
            hash,
            size,
            seen,
        } => (|| {
            let file = std::fs::File::open(path)?;
            // Changed since the scan saw it (it may have waited in the queue): no use sending
            // it to be refused. A file hashed before has its own fingerprint in its row: all
            // of it counts. One hashed as it is sent has the scan's, whose change time alone
            // is no change where that tells nothing (`Fingerprint::unchanged`).
            let before = hbsync_platform::stat(path).ok().filter(|m| match hash {
                SendHash::Known(_) => m.fingerprint() == *seen,
                SendHash::OnSend(_) => seen.unchanged(m),
            });
            let Some(before) = before else {
                return Err(JobError::Changed);
            };
            let mut reader = Watched {
                file,
                path,
                seen: *seen,
                since_look: 0,
                changed: false,
                unreadable: None,
            };
            // Hashed on send, the bytes sent are what the file held while it shows `seen` as
            // the looks on the way read it: asked once they are all read. (Its local row
            // takes their hash only if it still shows all of `seen`: `FolderTx::sent_hash`.)
            let moved = AtomicBool::new(false);
            let unchanged = || {
                let same = hbsync_platform::stat(path).is_ok_and(|m| seen.same_bytes(&m));
                moved.fetch_or(!same, Ordering::Relaxed);
                same
            };
            let hash = match *hash {
                SendHash::Known(h) => Planned::Known(h),
                SendHash::OnSend(algorithm) => Planned::OnSend {
                    algorithm,
                    unchanged: &unchanged,
                },
            };
            let sent = OneUpload {
                meter,
                sent: AtomicU64::new(0),
            };
            let upload = Some(Upload {
                hash,
                size: *size,
                reader: &mut reader,
                pace: Some(&sent),
            });
            let written = write(remote, meta, target.as_ref(), *from, upload);
            sent.ended_as(match &written {
                // The file's bytes are on the drive: by this try, or by an earlier one this
                // one found there. (One on its way to another identity's drive counts when
                // it has landed: asked again then, or settled, [`Counters::done_otherwise`].)
                Ok(_) | Err(RemoteError::AlreadyExists) => *size,
                Err(_) => 0,
            });
            match written {
                // Its change time from before the read: one that moved while it was read
                // (its bytes with it, maybe) differs from the row's at the next scan.
                Ok(written) => Ok(JobResult::Written(written, Some(before.ctime_ns))),
                // However the remote took the read that stopped.
                Err(_) if reader.changed || moved.load(Ordering::Relaxed) => Err(JobError::Changed),
                // The file, not the drive, failed.
                Err(_) if let Some(e) = reader.unreadable.take() => Err(JobError::Io(e)),
                Err(e) => Err(e.into()),
            }
        })(),
        Job::Meta { meta, target, from } => write(remote, meta, target.as_ref(), *from, None)
            .map(|written| JobResult::Written(written, None))
            .map_err(JobError::Remote),
    };
    result.unwrap_or_else(JobResult::Failed)
}

/// Bytes of an upload between two looks at its file: a change stops it there, not once all of
/// it is sent (and refused for its hash). A `stat` each 16 MiB.
const LOOK_EVERY: u64 = 16 << 20;

/// An upload's file as it is read, looked at again every [`LOOK_EVERY`] bytes: other bytes than
/// were hashed (its size, mtime or file id moved; a `stat` that fails) fail the read and set
/// `changed`. Not its change time: a tag or a preview's mark moves that, and the bytes sent are
/// checked against their hash anyway.
struct Watched<'a> {
    file: std::fs::File,
    path: &'a Path,
    seen: Fingerprint,
    /// Bytes read since the last look.
    since_look: u64,
    changed: bool,
    /// The read of the file that failed, if one did.
    unreadable: Option<io::Error>,
}

impl Read for Watched<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if self.since_look >= LOOK_EVERY {
            self.since_look = 0;
            let same = stat_open(&self.file, self.path).is_ok_and(|m| self.seen.same_bytes(&m));
            if !same {
                self.changed = true;
                return Err(io::Error::other("changed since it was hashed"));
            }
        }
        let n = self.file.read(buf).inspect_err(|e| {
            if e.kind() != io::ErrorKind::Interrupted {
                self.unreadable = Some(io::Error::new(e.kind(), e.to_string()));
            }
        })?;
        self.since_look += n as u64;
        Ok(n)
    }
}

/// The metadata of `file`, open at `path`: from the handle where that is one call (`fstat`),
/// else by the path.
fn stat_open(file: &std::fs::File, path: &Path) -> io::Result<hbsync_platform::LocalMeta> {
    #[cfg(unix)]
    {
        let _ = path;
        file.metadata()
            .map(|m| hbsync_platform::meta::from_metadata(&m))
    }
    #[cfg(not(unix))]
    {
        let _ = file;
        hbsync_platform::stat(path)
    }
}

/// Removes the files of `jobs` (removals, [`Job::removal`]) in one call: each job with its file's
/// answer. Those a stopped call left unanswered fail as it did: such a call may have written
/// them (an answer lost), so they are planned again, never sent again blind.
fn remove(remote: &dyn Remote, jobs: Vec<Job>) -> Vec<(Job, JobResult)> {
    let files: Vec<Target> = jobs.iter().filter_map(Job::removal).cloned().collect();
    let (answers, _) = remote
        .set_removed(&files, true)
        .unwrap_or_else(Answers::stopped)
        .padded(jobs.len());
    jobs.into_iter()
        .zip(answers)
        .map(|(job, answer)| {
            let result = match answer {
                Ok(written) => JobResult::Written(written, None),
                Err(e) => JobResult::Failed(e.into()),
            };
            (job, result)
        })
        .collect()
}

fn download(remote: &dyn Remote, d: &Download, meter: &Meter<'_>) -> Result<JobResult, JobError> {
    let file = fetch(remote, d, meter)?;
    let mtime_ns = d.mtime_ms.map(|ms| ms.saturating_mul(1_000_000));
    file.set_attributes(mtime_ns, d.executable)?;
    let local_hash = if d.expected.algorithm == d.local_algorithm {
        d.expected
    } else {
        hash_file(file.path(), d.local_algorithm)?.hash
    };
    Ok(JobResult::Downloaded { file, local_hash })
}

/// `d`'s bytes from the drive, into its partial file (resumed where an earlier try stopped).
fn fetch(remote: &dyn Remote, d: &Download, meter: &Meter<'_>) -> Result<CompletedFile, JobError> {
    let mut partial = PartialFile::open(&d.tmp_dir, &d.key, d.expected.algorithm)?;
    let offset = partial.offset();
    // The size is known, so always name the range: a remote needn't look it up first.
    if offset < d.size {
        let range = Some(offset..d.size);
        // A body comes a few KB per read (a TLS record or less): each piece written to the
        // file on its own was a system call and a change for the folder's watcher. Whatever
        // ends the read, what came reaches the file (on an error, as the buffer is dropped).
        let mut file = BufWriter::with_capacity(DOWNLOAD_BUFFER, &mut partial);
        let mut sink = MeteredWrite {
            inner: &mut file,
            meter,
        };
        remote.read(d.file_id, range, &mut sink)?;
        file.flush()?;
    }
    // Made durable with the others that finished meanwhile, before any is put in place
    // (`sync_completed`, in the commit).
    Ok(partial.finish_in_group(d.expected, d.size)?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_paces_bytes() {
        let throttle = Throttle::new(200_000);
        let start = Instant::now();
        for _ in 0..10 {
            throttle.take(10_000);
        }
        // 100 kB at 200 kB/s ≈ 0.5 s (the bucket starts empty).
        assert!(
            start.elapsed() >= Duration::from_millis(400),
            "{:?}",
            start.elapsed()
        );
    }
}
