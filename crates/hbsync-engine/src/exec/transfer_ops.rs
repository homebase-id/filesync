//! Transfers: their guards before the worker pool, placing and recording what it brought (and
//! what the remote writes of `remote.rs` did).

use super::*;
use crate::gone;
use crate::settle::Sent;
use crate::settle::rules::Acts;
use hbsync_types::ContentHash;

impl Executor<'_> {
    // ---- transfers: prepare (guards) and commit (placement, DB) around the worker pool ----

    /// A write to a file the drive has in a version this device can't read (a newer writer's,
    /// one that changed its kind: [`ReadTx::unreadable_files`]) would name the version this
    /// device knows, which the drive no longer has, again at every sync. New bytes fork: they
    /// go up as a new node, the drive's version stays as it is. A rename, tags, a removal or a
    /// download (of bytes that would never match) is refused (recorded, not tried again while
    /// it is the same): the drive's version stands.
    fn unless_unreadable(&mut self, op: &Op) -> Step<()> {
        let file_id = match op {
            Op::RemoteUpdate { file_id, .. }
            | Op::RemoteTags { file_id, .. }
            | Op::RemoteDelete { file_id, .. } => *file_id,
            // The bytes the drive gives are the newer version's: they would never match.
            Op::LocalDownload { drive: Some(d), .. } => d.at.file_id,
            _ => return Ok(()),
        };
        let unreadable = match &self.heard.unreadable {
            Some(unreadable) => unreadable,
            None => self
                .heard
                .unreadable
                .insert(self.db.read(|s| s.unreadable_files())?),
        };
        if !unreadable.contains(&file_id) {
            return Ok(());
        }
        Err(match op {
            Op::RemoteUpdate {
                node, upload: true, ..
            } => self.detach(*node, NodeId::new()).unwrap_or_else(|o| o),
            _ => Outcome::Skip(Skip::Refused(
                "the drive has a newer version this device can't read".into(),
            )),
        })
    }

    pub(super) fn prepare(&mut self, op: &Op) -> Step<(Job, Ctx)> {
        self.unless_unreadable(op)?;
        match op {
            Op::LocalDownload {
                node,
                parent,
                name,
                replace,
                keep_x,
                tags,
                drive,
            } => self.prepare_download(
                *node,
                *parent,
                name,
                *replace,
                *keep_x,
                tags,
                drive.as_deref(),
            ),
            Op::RemoteCreate {
                node,
                parent,
                name,
                kind: NodeKind::Folder,
                tags,
            } => self.prepare_folder(*node, *parent, name, tags),
            Op::RemoteCreate {
                node,
                parent,
                name,
                kind,
                tags,
            } => self.prepare_upload(*node, None, *parent, name, *kind, tags),
            Op::RemoteUpdate {
                node,
                file_id,
                expected,
                parent,
                name,
                upload: false,
                tags,
            } => self.prepare_rename(*node, *file_id, *expected, Some((*parent, name)), tags),
            Op::RemoteTags {
                node,
                file_id,
                expected,
                tags,
            } => self.prepare_rename(*node, *file_id, *expected, None, tags),
            Op::RemoteDelete {
                node,
                file_id,
                expected,
                ..
            } => self.prepare_remove(*node, *file_id, *expected),
            Op::RemoteUpdate {
                node,
                file_id,
                expected,
                parent,
                name,
                tags,
                ..
            } => self.prepare_upload(
                *node,
                Some((*file_id, *expected)),
                *parent,
                name,
                NodeKind::File,
                tags,
            ),
            _ => Err(Outcome::unsyncable(
                "not a transfer (a fault of this client)",
            )),
        }
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn prepare_download(
        &mut self,
        node: NodeId,
        parent: NodeId,
        name: &str,
        replace: bool,
        keep_x: bool,
        tags: &Tags,
        drive: Option<&DriveVersion>,
    ) -> Step<(Job, Ctx)> {
        let (mirror, mut current, base) = self.db.read(|s| {
            Ok((
                s.get_mirror(node)?,
                s.local_by_node(node)?,
                s.get_base(node)?,
            ))
        })?;
        let base_at = base.as_ref().map(|b| b.remote.version);
        let Some(mirror) = mirror else {
            return Err(Outcome::stale("gone remotely"));
        };
        if self.placing_earlier(node)? {
            return Err(Outcome::stale("an earlier placement isn't settled yet"));
        }
        let Some(file) = mirror.file else {
            return Err(Outcome::stale("not a file"));
        };
        let expected = file.hash;
        if replace != current.is_some() {
            return Err(Outcome::stale("local presence changed"));
        }
        if let Some(row) = &current
            && !self.on_disk_unchanged(row)
        {
            return Err(rescan(&mut self.report, &row.path));
        }
        // Whatever the plan says, a download replaces only the version its base records, or
        // a file that holds the drive's bytes already: one with no base, or changed since, is
        // the only copy of something, and whether it changed here is the planner's judgement
        // alone (what a delete here is held to, §7; filesync #541). For the next plan; a file
        // not hashed is read again first (§6.3).
        if let Some(row) = &current
            && row.hash != Some(expected)
            && let Some((_, why)) = self
                .db
                .read(|s| super::delete::unsynced(s, std::slice::from_ref(row)))?
        {
            tracing::warn!("{}: not replaced by the drive's version: {why}", row.path);
            if row.hash.is_none() && !row.send_hash {
                (self.report.rescan).push(row.path.parent().unwrap_or_default());
            }
            let why = format!("{} isn't synced ({why})", row.path);
            return Err(Outcome::stale(why));
        }
        let target = self.target_path(parent, name)?;
        let created_ms = mirror.created_ms();
        // What it acts on: the drive's version the plan saw, only while the mirror still holds
        // it, or the one this run's own write made of it since, the bytes the same (a tag
        // write, a move: the base is there). Where the drive moved on otherwise (another
        // folder's engine pulled the next version), the next plan decides on that. Its commit
        // settles against it; kept until then, its tags not known until written.
        let ours = self.settling.settled.get(&node).copied();
        let acts = DriveVersion::acted_by_download(
            drive,
            mirror.remote_ref(),
            Some(expected),
            ours,
            base_at,
        );
        let acted = match acts {
            Acts::Plan(d) => d.clone(),
            Acts::Stale => return Err(Outcome::stale("changed on the drive since the plan")),
            Acts::Mirror => {
                DriveVersion::of(&mirror, base_at).ok_or_else(|| Outcome::stale("not a file"))?
            }
        };
        // The item at its place holds the drive's bytes already, of the drive's time: the
        // executable bit is all there is to take, and it is set on the file as it is, nothing
        // fetched (#526). Not where the download does more: tags the version changed (the
        // base records what a download writes of them) or that the item lacks, a bit to keep,
        // a node without a base. Where the file doesn't take the bit so, the download runs,
        // over the item as that left it.
        if let (Some(row), Some(base)) = (&mut current, &base)
            && !keep_x
            && row.path == target
            && (row.hash, row.fingerprint.size) == (Some(expected), file.size)
            && Some(row.fingerprint.mtime_ns.div_euclid(1_000_000)) == file.mtime_ms
            && base.state.tags == acted.state.tags
            && match &row.tags {
                Some(on_item) => *on_item == tags.held_by(self.folder.os),
                None => !self.disk.tags_kept(),
            }
            && let Some(done) = self.bit_in_place(row, name, file.executable, &acted)?
        {
            return Err(done);
        }
        // It claims the tags it is to write (the empty set too), as they read back once
        // written: where the volume keeps none, not known.
        let kept = self.disk.tags_kept();
        let record = Placing {
            base: BaseRow::new(node, acted.state, acted.at),
            target,
            placed_tags: kept.then(|| tags.held_by(self.folder.os)),
            // What the file it replaces held; nothing where there was none.
            prior_tags: match &current {
                Some(row) => row.tags.clone(),
                None => Some(Tags::default()),
            },
            base_at: acted.base_at.into(),
            waiting_since_ms: None,
        };
        // The drive's bit, or the one the file has here where the plan keeps that (§1): as
        // this device holds each under the file's new name.
        let on_disk = |x: bool| executable_on_disk(self.folder.os, name, x);
        let here = current.as_ref().and_then(|row| row.executable);
        let x = on_disk(here.filter(|_| keep_x).unwrap_or(file.executable));
        let kept_x = x != on_disk(file.executable);
        let job = Job::Download(Download {
            node,
            file_id: mirror.file_id,
            expected,
            size: file.size,
            mtime_ms: file.mtime_ms,
            // Set either way: a partial kept for a retry may have been made for a name that held it.
            executable: Some(x),
            tmp_dir: layout::tmp_dir(&self.folder.root),
            key: download_key(node, &expected),
            local_algorithm: self.folder.algorithm,
        });
        Ok((
            job,
            Ctx::Download(Box::new(Placement {
                record,
                current,
                created_ms,
                tags: tags.clone(),
                kept_x,
            })),
        ))
    }

    pub(super) fn prepare_upload(
        &mut self,
        node: NodeId,
        existing: Option<(hbsync_types::RemoteFileId, hbsync_types::VersionTag)>,
        mut parent: NodeId,
        name: &str,
        kind: NodeKind,
        tags: &Tags,
    ) -> Step<(Job, Ctx)> {
        // Nothing more goes up once the drive is full; the run's other work goes on.
        if self.heard.full && kind == NodeKind::File {
            return Err(Outcome::waiting("the drive is out of storage"));
        }
        let os = self.folder.os;
        let (row, mirror, removed, base, file) = self.db.read(|s| {
            let (row, base, mirror) = (
                s.local_by_node(node)?,
                s.get_base(node)?,
                s.get_mirror(node)?,
            );
            // A restore writes over the version in Recently deleted: the drive's.
            let removed = match existing {
                None => s.removed_by_node(node)?,
                Some(_) => None,
            };
            let file = match (&row, s.local_parent(node)?) {
                (Some(row), Some(parent)) => {
                    let drive = mirror
                        .as_ref()
                        .or(removed.as_ref().map(|r| &r.row))
                        .and_then(|m| m.file.as_ref())
                        .map(|f| f.executable);
                    // By its name at its place, as the view reads it.
                    let place = view::place(s, row)?;
                    let name = place.name().unwrap_or_default();
                    let x = view::executable(row, name, os, drive, base.as_ref());
                    view::file_content(s, row, base.as_ref(), parent, x)?
                }
                _ => None,
            };
            Ok((row, mirror, removed, base, file))
        })?;
        let Some(row) = row else {
            return Err(Outcome::stale("gone locally"));
        };
        // As the transfer looks at it: a file to be hashed as it is sent has the scan's
        // fingerprint, whose change time alone is no change where that tells nothing.
        let unchanged = match row.send_hash {
            true => hbsync_platform::stat(&self.disk.abs(&row.path))
                .is_ok_and(|m| m.kind == EntryKind::File && row.fingerprint.unchanged(&m)),
            false => self.on_disk_unchanged(&row),
        };
        if !unchanged {
            return Err(rescan(&mut self.report, &row.path));
        }
        let Some(file) = file else {
            return Err(Outcome::stale("not hashed yet"));
        };
        let mut content = NodeContent::file(name, file.mtime_ms, file.size, file.executable);
        // A free file hashed on send (the view's marker) goes as a new file, hashed as it is
        // sent: nothing compares its hash before the write answers with it.
        let hash = match file.hash.is_on_send() {
            true => SendHash::OnSend(self.folder.algorithm),
            false => SendHash::Known(file.hash),
        };
        let size = file.size;
        let path = self.disk.abs(&row.path);
        // The version written over was edited elsewhere, then deleted (in Recently deleted, or
        // taken along by a folder's delete, node schema): it stays, and this version goes up
        // as a new item.
        let over = match existing {
            None => removed.as_ref().map(|r| &r.row),
            Some((file_id, _)) => mirror.as_ref().filter(|m| m.file_id == file_id),
        };
        let agreed = base.as_ref().and_then(|b| b.state.content);
        if let Some(r) = over
            && never_had(
                r.file.map(|f| (f.hash, f.executable)),
                agreed.map(|c| (c.hash, c.executable)),
                file.executable,
            )
        {
            return Err(self.detach(node, NodeId::new()).unwrap_or_else(|o| o));
        }
        let mut tags = tags.clone();
        // The drive's tags of the version written over, if one is.
        let mut had = None;
        let target = match existing {
            // In Recently deleted: restored with these bytes (an edit wins over the delete).
            None if let Some(r) = &removed => {
                content.unknown = r.row.carried_keys();
                let drive = r.row.tags();
                tags = self.merged_with_drive(base.as_ref(), &tags, &drive);
                had = Some(drive);
                Some(r.row.target())
            }
            // A new node: the file's own creation time, kept from then on.
            None => {
                content.set_created_ms(ops::created_ms(&path));
                None
            }
            Some((file_id, version)) => {
                let Some(mirror) = mirror.as_ref().filter(|m| m.file_id == file_id) else {
                    return Err(Outcome::stale("gone remotely"));
                };
                content.unknown = mirror.carried_keys();
                parent = self.sent_folder(mirror, parent)?;
                let drive = mirror.tags();
                tags = self.merged_with_drive(base.as_ref(), &tags, &drive);
                had = Some(drive);
                // A node from before creation times, or from a client that sends none.
                if content.created_ms().is_none() {
                    content.set_created_ms(ops::created_ms(&path));
                }
                Some(mirror.target_at(version))
            }
        };
        match &had {
            Some(had) => content.set_tags_over(&tags, had),
            None => content.set_tags(&tags),
        }
        let from = existing.and(mirror.as_ref().map(|m| m.parent));
        let meta = NodeMeta {
            node,
            parent,
            kind,
            content,
            removed: false,
        };
        // The drive's file holds these bytes already (the executable bit changed here): the
        // header alone goes, as a rename's, and the payload stays.
        if existing.is_some()
            && let Some(known) = hash.known()
            && (mirror.as_ref().and_then(|m| m.file))
                .is_some_and(|f| (f.hash, f.size) == (known, size))
        {
            let after = remote::After::Updated;
            return Ok(remote::meta_job(meta, target, Some(known), from, after));
        }
        let job = Job::Upload {
            meta,
            target,
            from,
            path,
            hash,
            size,
            seen: row.fingerprint,
        };
        Ok((job, Ctx::Upload))
    }

    /// Their server refused the new item of `node` though the share's rows say this identity
    /// adds there ([`RemoteError::NewRefused`], `why`): maybe for its id, which may be a node's
    /// of theirs this identity no longer reads (sync semantics §13, "A new item refused so";
    /// #550). It gets an id of its own, the picture is read again, and the next plan sends it
    /// once more, or moves it out where the folder turned read-only. Given one before, and
    /// refused again before a create of it was written ([`Executor::with_sent_again`]), it is
    /// refused as any write is.
    fn sent_under_an_id_of_its_own(&mut self, node: NodeId, why: String) -> Step {
        if !(self.sent_again.as_deref()).is_some_and(|given| !given.contains(&node)) {
            return Ok(remote_outcome(RemoteError::NewRefused(why)));
        }
        // (An item that can't be given one, parked and not to be named back, say, is refused
        // as it is: held back as any refused write, not sent again at every sync.)
        let own = NodeId::new();
        if !matches!(self.detach(node, own)?, Outcome::Settled) {
            return Ok(remote_outcome(RemoteError::NewRefused(why)));
        }
        if let Some(given) = self.sent_again.as_deref_mut() {
            given.insert(own);
        }
        self.report.news.behind = true;
        Ok(Outcome::stale(why))
    }

    /// Records what a job did: `job` is the one that ran, given back by the pool.
    pub(super) fn commit(&mut self, ctx: Ctx, job: Job, result: JobResult) -> Step {
        // Refused for the drive's state (a version moved on, a node id taken, a file gone), or
        // an earlier try that landed without its answer: the account's picture lacks a write
        // no announcement brings back (this device's own, or one not taken yet).
        if let JobResult::Failed(JobError::Remote(
            RemoteError::AlreadyExists
            | RemoteError::VersionMismatch
            | RemoteError::NotFound
            | RemoteError::Deleted
            | RemoteError::StaleRange(_),
        )) = &result
        {
            self.report.news.behind = true;
        }
        // A new item's write landed, now or earlier: what was said of it before is over (given
        // an id of its own once, it may be given one again: `sent_under_an_id_of_its_own`).
        if matches!(
            result,
            JobResult::Written(..)
                | JobResult::Failed(JobError::Remote(RemoteError::AlreadyExists))
        ) && let Some(given) = self.sent_again.as_deref_mut()
        {
            given.remove(&job.node());
        }
        match (ctx, job, result) {
            (
                Ctx::Meta { hash, after, .. },
                Job::Meta { meta, target, .. },
                JobResult::Written(w, _),
            ) => self.commit_meta(meta, hash, after, target.as_ref(), w),
            // An earlier try landed, with whatever the file held then: the bytes count as
            // agreed only where the drive's hash is the local one (an edit since goes up).
            (_, job, JobResult::Failed(JobError::Remote(RemoteError::AlreadyExists))) => {
                self.finish(&[Settle::node(job.node())], |_| Ok(()))
            }
            // Not found at a version this device knows: deleted for good meanwhile, maybe without
            // a trace in the feed, if its header says so too: a tombstone, or the identity's "not
            // there" a second time, a minute on at least (sync semantics §8b: once is a
            // suspicion, and the write stays to do). Then a removal is done (out of the tree all
            // the same), and anything else is forgotten, so the next plan sees it gone (and
            // creates the node anew where it is still wanted). If the header denies it, the
            // write stays to do, a removal too: the next plan sends it again. An answer that it
            // is a tombstone says what the header would: it isn't read.
            (
                ctx,
                job,
                JobResult::Failed(JobError::Remote(
                    e @ (RemoteError::NotFound | RemoteError::Deleted),
                )),
            ) if let Some(file_id) = job.file_id() => {
                let said = match gone::gone_after(self.remote, &e, file_id) {
                    Ok(said) => said,
                    Err(e) => return Ok(remote_outcome(e)),
                };
                // A removal is done once the file is gone (out of the tree all the same);
                // anything else is forgotten, in the write that judges it.
                let removal = matches!(
                    (&ctx, &job),
                    (
                        Ctx::Meta {
                            after: remote::After::Removed { .. },
                            ..
                        },
                        Job::Meta { .. }
                    )
                );
                let gone = self.db.write(|s| match removal {
                    true => gone::judged(s.account(), file_id, said),
                    false => gone::heard(s.account(), file_id, said),
                })?;
                match (ctx, job) {
                    (
                        Ctx::Meta {
                            after: remote::After::Removed { file_id },
                            ..
                        },
                        Job::Meta { meta, .. },
                    ) if gone => {
                        // Out of the tree all the same, the drive no longer having it.
                        let node = meta.node;
                        self.finish(&[Settle::node(node)], |s| {
                            s.account().forget_file(file_id, None)?;
                            s.folder().mark_dirty(node)
                        })
                    }
                    _ if gone => Ok(Outcome::stale("deleted for good remotely")),
                    _ if said == gone::Said::There => Ok(Outcome::stale("not found, but there")),
                    _ => Ok(Outcome::stale(
                        "the identity says it isn't there: asked again at the next sync",
                    )),
                }
            }
            // The bytes didn't match what the drive says they are (its partial file is gone):
            // read again, and refused if it happens again at this version. (Too few bytes is
            // a body cut short, as likely as not: tried again.)
            (
                Ctx::Download(_),
                _,
                JobResult::Failed(JobError::File(e @ FileIoError::HashMismatch { .. })),
            ) => Ok(Outcome::Mismatch(e.to_string())),
            // A change of a node the store says this identity may change, refused as
            // read-only (§13): the share's rows said more than the sharer's server allows (its
            // circle lost the right since), or the share was turned back to reading and the
            // feed hasn't told yet. Read-only after all: the store says so from here on, and
            // the node is planned again from the feed read now (the picture was behind), what
            // changed here moving out. (In a folder that doesn't write to what is shared, no
            // such write is sent.)
            (_, job, JobResult::Failed(JobError::Remote(RemoteError::ReadOnly(why))))
                if self.folder.writes
                    && let Some(file_id) = job.file_id() =>
            {
                self.db
                    .write(|s| s.account().set_writable(file_id, false))?;
                self.report.news.behind = true;
                Ok(Outcome::stale(why))
            }
            // A new item refused so: [`Executor::sent_under_an_id_of_its_own`], once.
            (_, job, JobResult::Failed(JobError::Remote(RemoteError::NewRefused(why)))) => {
                self.sent_under_an_id_of_its_own(job.node(), why)
            }
            (_, _, JobResult::Failed(JobError::Remote(e))) => Ok(remote_outcome(e)),
            // A file hashed on send that can't be read (locked, a bad sector): a file not
            // hashed yet from now on, which waits and is told as one (sync semantics §6.3).
            (
                _,
                Job::Upload {
                    meta,
                    hash: SendHash::OnSend(_),
                    ..
                },
                JobResult::Failed(e @ JobError::Io(_)),
            ) => {
                self.db.write(|s| s.folder().unsend(meta.node))?;
                Ok(Outcome::of(e.class(), e.to_string(), None))
            }
            (_, _, JobResult::Failed(e)) => Ok(Outcome::of(e.class(), e.to_string(), None)),
            (Ctx::Download(d), _, JobResult::Downloaded { file, local_hash }) => {
                self.place_download(*d, file, local_hash)
            }
            (
                Ctx::Upload,
                Job::Upload {
                    meta,
                    target,
                    hash,
                    seen,
                    ..
                },
                JobResult::Written(written, ctime_ns),
            ) => {
                // Hashed on send: the hash of the bytes sent, as the write's answer gives it.
                let Some(sent) = hash.known().or(written.content) else {
                    self.report.news.behind = true;
                    return Ok(Outcome::stale(
                        "the drive's answer gave no hash of the bytes sent",
                    ));
                };
                let answer = remote::answer(&meta, Some(sent), target.as_ref(), written, false);
                // The bytes were just sent: equal even if the hashes use other algorithms.
                let how = Settle {
                    same_bytes: true,
                    sent: matches!(hash, SendHash::OnSend(_)).then_some(Sent {
                        seen,
                        ctime_ns: ctime_ns.unwrap_or(seen.ctime_ns),
                        hash: sent,
                    }),
                    ..Settle::node(meta.node)
                };
                self.finish_answered(&[(how, answer)])
            }
            _ => Ok(Outcome::unsyncable(
                "a transfer result for another operation (a fault of this client)",
            )),
        }
    }

    /// Puts a verified download into place: over the old version (if it's still what the plan
    /// saw) or as a new file; an old version at another path goes aside first, and is unlinked
    /// once the new one is committed.
    fn place_download(
        &mut self,
        placement: Placement,
        done: hbsync_fileio::CompletedFile,
        local_hash: ContentHash,
    ) -> Step {
        let Placement {
            mut record,
            mut current,
            created_ms,
            tags: to_write,
            kept_x,
        } = placement;
        let (node, target) = (record.base.node, record.target.clone());
        let target = &target;
        // Its bytes durable before anything is moved for it (`sync_completed` in the commit).
        if !done.synced() {
            done.keep_for_retry();
            return Ok(Outcome::Retry("its bytes aren't on the disk yet".into()));
        }
        if let Some(row) = &current
            && self.db.read(|s| s.local_by_node(node))?.as_ref() != Some(row)
        {
            done.keep_for_retry();
            return Ok(Outcome::stale("local item changed during the transfer"));
        }
        // Nor into another folder that has its folder's place now.
        if let Err(not_there) = self.still_goes_into(target) {
            done.keep_for_retry();
            return Ok(not_there);
        }
        // The tags go on before the file is in place: a scan in between would read none, and
        // take that for the user removing them. Where they turn out other than its record
        // claims (the write failed, or the volume keeps none), the record says so before the
        // file can be seen there: only that costs a commit.
        // Only a volume that keeps no tags says so for the rest: a set that fails or reads
        // back as nothing to go by doesn't.
        let left = self.disk.write_tags(done.path(), &to_write);
        // Failed, it would lose a tag the item there holds and the drive doesn't, or forget
        // one removed here (the user's, not sent up yet): not put in place then, for a retry,
        // the plan sending the change up meanwhile. So too where the drive refused that for
        // good: nothing is lost by waiting for a write that lands (the item keeps the change,
        // the fetched bytes stay).
        if left.failed
            && let Some(on_item) = current.as_ref().and_then(|r| r.tags.as_ref())
            && let drive = &record.base.state.tags
            && (tags_lost(on_item, &to_write, drive, self.folder.os)
                || removal_forgotten(on_item, &to_write, drive))
        {
            done.keep_for_retry();
            return Ok(Outcome::Retry("its tags weren't written".into()));
        }
        if left.claimed != record.placed_tags {
            record.placed_tags = left.claimed.clone();
            self.disk
                .write_durable(self.db, |s| s.put_placing(&record))?;
        }
        // The record claims only what read back; the row holds what the file holds: where the
        // write failed and that can't be read, none, as a temp file made here holds (one an
        // earlier try left holds what it wrote then: claiming less only sends that up).
        let tags = self.disk.on_item_after(left, Tags::default());
        // In a read-only folder (§13) a file is placed read-only: a save over it, which
        // would only move out, is kept from happening by accident. Not one this identity
        // may change, where the folder writes.
        let writable = self.folder.writes
            && (self.db.read(|s| s.get_mirror(node))?).is_some_and(|row| row.writable);
        let done = done.read_only(self.folder.keeps_read_only(writable));
        // The old version a download replaces from another folder: aside till the commit.
        let mut old_aside = None;
        let placed = match &mut current {
            Some(row) if &row.path == target => self.disk.put(self.db, target, |at| {
                done.persist_over(at, &row.fingerprint, created_ms)
            })?,
            Some(row) => {
                if !self.on_disk_unchanged(row) || !self.free_target_for(target, row)? {
                    done.keep_for_retry();
                    return Ok(Outcome::Retry("old version changed or name taken".into()));
                }
                let Some(hash) = row.hash else {
                    done.keep_for_retry();
                    return Ok(rescan(&mut self.report, &row.path));
                };
                let entry = layout::AsideEntry::File(node, hash);
                let aside = match self.move_aside(row, entry)? {
                    Ok(aside) => aside,
                    Err(outcome) => {
                        done.keep_for_retry();
                        return Ok(outcome);
                    }
                };
                let placed = match self.fails(FailPoint::PlaceNew) {
                    true => Err(FileIoError::Io(io::Error::other(
                        "not put in place (a test)",
                    ))),
                    false => self
                        .disk
                        .put(self.db, target, |at| done.persist_new(at, created_ms))?,
                };
                // Not put in place: the old version comes back at once, which nothing can have
                // taken since (gone, the next plan takes its absence for the user deleting it,
                // against the drive's edit: a conflict, and the download again). Where that
                // fails it stays aside, for the next sync's recovery.
                if matches!(&placed, Err(e) if !matches!(e, FileIoError::PlacedUnread(_))) {
                    self.return_old(&aside, row)?;
                } else {
                    old_aside = Some(aside);
                }
                placed
            }
            None => {
                if !self.free_target(target, Some(node))? {
                    done.keep_for_retry();
                    return Ok(Outcome::Retry("name taken".into()));
                }
                self.disk
                    .put(self.db, target, |at| done.persist_new(at, created_ms))?
            }
        };
        let placed = match placed {
            Ok(_) if self.fails(FailPoint::PlacedRead) => Err(FileIoError::PlacedUnread(
                io::Error::other("its read failed (a test)"),
            )),
            placed => placed,
        };
        let meta = match placed {
            Ok(m) => m,
            Err(FileIoError::TargetChanged) => return Ok(rescan(&mut self.report, target)),
            // In place, its metadata unread: recovery's.
            Err(FileIoError::PlacedUnread(_)) => {
                self.placed(node);
                return self.placed_not_committed(node);
            }
            Err(FileIoError::Io(e)) => return Ok(io_outcome(e)),
            Err(e) => return Ok(Outcome::Retry(e.to_string())),
        };
        self.placed(node);
        if self.crash_here(CrashPoint::AfterPlaced) {
            return Ok(Outcome::Retry("crash point reached".into()));
        }
        let target = target.clone();
        let folder = self.folder;
        let fails = self.fails(FailPoint::Commit);
        let committed = self.db.write(|s| {
            if fails {
                return Err(StateError::Conflict("the commit failed (a test)".into()));
            }
            if let Some(row) = &current {
                s.folder().delete_local(row.node)?;
            }
            s.folder().delete_parked(node)?;
            s.folder().put_local(&LocalRow {
                path: target.clone(),
                node,
                kind: NodeKind::File,
                fingerprint: meta.fingerprint(),
                executable: meta.executable,
                hash: Some(local_hash),
                tags,
                send_hash: false,
            })?;
            // The bit kept here isn't the drive's, at whose version the base settles: planned
            // again, it goes up (§1), whatever brought the download (an operation may come
            // for a node that isn't marked).
            if kept_x {
                s.folder().mark_dirty(node)?;
            }
            // The bytes were just fetched: equal even if the hashes use other algorithms.
            settle_placement(s.folder(), &record, folder).map(Placed::at)
        });
        // The DB failing stops the run; the record is the next sync's recovery's.
        let at = match committed {
            Ok(at) => at,
            Err(e) => return Ok(Outcome::Fatal(e)),
        };
        self.note([(node, at)]);
        // The old version, replaced: unlinked, if still what was there (else it waits aside for
        // the next sync's recovery).
        if let (Some(aside), Some(old)) = (old_aside, &current) {
            self.unlink_old(&aside, old);
        }
        Ok(Outcome::Settled)
    }

    /// Puts the old version of `row` a download moved aside back to its place (a numbered one,
    /// or the top, where needed), where the test fault [`FailPoint::Return`] lets it; where
    /// that fails, it stays aside, for the next sync's recovery.
    fn return_old(&mut self, aside: &Path, row: &LocalRow) -> Result<(), StateError> {
        if self.fails(FailPoint::Return) {
            return Ok(());
        }
        let (db, disk, folder) = (&mut *self.db, &self.disk, self.folder);
        if let Some(to) =
            super::delete::return_to(db, disk, folder, aside, &row.path, Some(row.node), false)?
        {
            self.report.rescan.push(to.parent().unwrap_or_default());
        }
        Ok(())
    }
}

/// Whether an upload writing over version `over` (its bytes and executable bit) would lose what
/// this device never had: bytes other than the agreed ones (`base`), or a bit changed elsewhere
/// (not the agreed one) that the upload doesn't send (`sent`). The simulator's uploads ask this
/// too.
pub fn never_had(
    over: Option<(ContentHash, bool)>,
    base: Option<(ContentHash, bool)>,
    sent: bool,
) -> bool {
    match (over, base) {
        (Some((oh, ox)), Some((bh, bx))) => oh != bh || (ox != bx && ox != sent),
        (over, base) => over.is_some() != base.is_some(),
    }
}

/// Whether a download whose tag write failed loses a tag: one the item there holds (`on_item`) as
/// the download was to write it, that the drive doesn't hold so (a colour changed here too):
/// each held alike ([`get_alike`](hbsync_platform::tags::Tags::get_alike): on Linux, by name).
pub fn tags_lost(on_item: &Tags, to_write: &Tags, drive: &Tags, os: hbsync_platform::Os) -> bool {
    on_item
        .iter()
        .any(|t| to_write.get_alike(t, os).is_some() && drive.get_alike(t, os).is_none())
}

/// Whether a download whose tag write failed forgets a tag removed here: one the drive holds
/// that the item there doesn't (`on_item`), and the download wasn't to write (the plan's merge
/// leaves out only what a side removed). Its base's tags start afresh: the drive's tag would
/// read as added there, and the next plan put it back on the item.
pub fn removal_forgotten(on_item: &Tags, to_write: &Tags, drive: &Tags) -> bool {
    drive
        .iter()
        .any(|t| on_item.get(&t.name).is_none() && to_write.get(&t.name).is_none())
}
