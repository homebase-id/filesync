# The daemon, its config and its control socket

How the product runs on a computer: one daemon per OS user (`hbsyncd`), shown and controlled
by the tray app (crate `hbsync-tray`, program `homebase-filesync`) and the command line (`hbsync`). Code: `crates/hbsync-app`
(library), `crates/hbsync` (the daemon and the command line), `crates/hbsync-tray`.

## Scope

- One identity and one folder per OS user. The config file keeps a list, so more can come
  later without a migration; the daemon refuses more than one.
- The daemon runs as the user, never as a service: it needs the user's keychain and writes the
  user's files.

## Files

`HBSYNC_HOME` puts all of them in one folder (tests, a second instance while developing).
Otherwise:

| | Linux | macOS | Windows |
|---|---|---|---|
| config, credentials file | `$XDG_CONFIG_HOME/hbsync` (`~/.config/hbsync`) | `~/Library/Application Support/Homebase Filesync` | `%APPDATA%\Homebase Filesync` |
| locks, pids, pipe token, the stopped mark, the tray's icon files, the state DBs | `$XDG_STATE_HOME/hbsync` (`~/.local/state/hbsync`) | same as config | `%LOCALAPPDATA%\Homebase Filesync` |
| logs | `<state>/logs` | `~/Library/Logs/Homebase Filesync` | `<state>\logs` |
| control socket | `$XDG_RUNTIME_DIR/hbsync`, else `<state>` | same as config | a named pipe |

The daemon's log has a line when a sync starts (info, about 110 bytes: the folder and what
asked for it; a sync can take hours) and one when it ends, failed ones too (info, about 300 bytes: an idle
daemon writes them only when something asks for a sync; at most a pair every 5 min, about 118 kB a
day, while work stays unfinished): the folder, how long it took, what asked for it (a change here
or on the drive, a walk of the folder, asked, a wake-up, unfinished work, a file to read
again, …), a start-up's
catch-up (the folders the journal named, or a full walk and why), what it did (the drive's
changes that are new to this computer: its own writes coming back are left out, but for its
deletes for good, which a tombstone doesn't tell from another's; how many files
it couldn't read, if any; where work is left, that it goes on, is tried again later, or was
stopped; a full drive; deletes held; a failure is told on the next line, with its wait), and what the process read and wrote during it and in all (the
gap between two lines is what happened between syncs). Those are the OS's counters for the whole
process (`hbsync_platform::io`), so a folder's line counts what other folders did meanwhile: on
Linux every read and write call (files, sockets, cache hits), on Windows read and write
operations (files, network) and, apart, other I/O (directory listings, the change journal, device
control), on macOS the storage's reads and writes. The daemon's start says which. What an idle
sync costs, and why it ran, can be read there.

Each account has one state DB, `<state>/accounts/<identity>/state.db` (the identity in lower
case, a port's `:` as `_`), for every folder it syncs on this computer: the drive's side (its
mirror, Recently deleted) once, each folder's own rows (what it has, what was agreed) keyed by
the folder. It records its identity (`account.identity`). What another identity shares with
the account is that identity's drive, in a DB of its own beside it (a DB holds one drive):
`<state>/accounts/<identity>/shared/<sharer>/state.db` (`Paths::shared_db`), which records the
account's identity too. Logging out and unlinking leave it, as they leave the account's.

A sync folder keeps the rest in `<folder>/.hbsync` (temp files, and an item being deleted or
replaced for the moment it is checked, in `.hbsync/aside`, on the folder's disk for atomic
renames; the ignore rules; which folder at the top is the folder of shares, `.hbsync/shares`), hidden on Windows too (the hidden attribute, set at every start),
and its marker `.hbsync/folder`: the identity and
the folder's id in that DB.
A folder is synced only through its marker: without one it is gone (or not mounted), with
another identity's it is refused, and one the DB doesn't know is set up again by `hbsync setup`
(merging its files, `--existing`), or as the account starts after its DB was set aside (below).

An account's DB that can't be used at all is set aside as the account starts (the daemon's
start, or `hbsync setup` or `hbsync add` while no daemon runs): one from before 0.7, which isn't
upgraded, or one whose file is bad (not a database; a damaged page, which SQLite's `quick_check`
finds, on a connection that only reads, before anything is upgraded or written: it reads the
whole file at each start, ~0.3 s and a read of 226 MB for 300,000 files; a table, column, index
or trigger missing, also where its upgrade fails for one). A page that can't be read for now (an
I/O error) isn't damage. One found bad while the account runs (SQLite answers a folder's runner
that it is malformed, or not a database, as it takes changes, scans or syncs) is looked at then:
the runner ends, the account stops the rest of its folders and closes every part holding the DB
(its feed, Recently deleted's keeper, the answers' connection), and checks it as at a start,
its folders showing *starting* meanwhile; damaged, it is set aside and the account syncs on in
a new one. A check that finds nothing (a passing fault is not worth every folder set up again:
their files hashed, the whole drive read) lets the folders start again; found bad again, it is
set aside unchecked (a check of its pages doesn't see an index's damage). Once set aside, not
again in that run of the account: found bad again, its folders back off as after any failed
sync, until the daemon starts again and checks the file. An error setting it aside is shown
and tried again after a pause, checked (not the daemon started again and again). A folder
added meanwhile waits for it (one DB's turn in the daemon: its setting up, and the config read
for the folders to set up again). It is renamed beside the new one,
`state.db.too-old-<Unix time>`, `state.db.corrupt-<Unix time>` or `state.db.other-drive-<Unix
time>` (a drive made again, below), with its `-wal` and `-shm`
files named alike, never deleted: they are for a diagnosis, and old ones can be deleted by hand.
The account's folders that are there (their marker this identity's) are then set up again in the
new DB as folders with files, as `hbsync setup --existing` does: what they hold is adopted by
hash, nothing is copied twice, and a file that differs from the drive's becomes a conflict copy.
The tray and the log say so, once, and `hbsync setup` and `hbsync add` print it when they set
it aside (setup also when it then refuses the folder). The new DB records that it replaced one (`db.set_aside`) until it knows each of them:
a folder not there then (a disk not plugged in), or one that couldn't be set up, is set up again
at a later start of the account, once it is back. Meanwhile setup refuses it as it refuses any
folder synced here whose marker is gone (the empty mount point of a disk not plugged in), unless
asked to merge: the config lists it, though the new DB doesn't know it yet. Not set
aside: a DB of a newer version (a downgrade: setting it aside would throw a newer version's
records away; the account waits, saying why), and one that can't be read for now (busy or
locked, an I/O error, a full disk, access denied, a missing folder, a read-only file system:
told as an error, and tried again as the daemon starts again).

A DB of a drive made again is set aside too. A drive deleted and made again has the same alias
and slugs, nothing of the old one on it: read against it, what the DB knows would look deleted
there and be deleted here, one file at a time as each is found gone for good (sync semantics
§8b), which the mass-delete guard doesn't hold (it holds removals from elsewhere only when they
would take every synced file at once, §7). So when the drive was made (`created` in the drive
answer, which the account reads once as it connects: no request more) is kept in the DB
(`remote.drive_made`); the account's DB is bound to the drive where it
opens with it (its `Drive`, after any setting aside too), and one that knows another time is set
aside before anything syncs, whatever was set aside before in that run, as
`state.db.other-drive-<Unix time>`, and its folders set up again as above: their files go up to
the new drive, told once. A DB that knows no drive yet (new, set up again, or from an earlier version)
takes the one it finds, unless it read its drive before that one was made (`remote.read_at`, the
server's clock): another drive. A drive made again while the account stays connected is found at
its next connect (a login, or the daemon's start).

The recovery rule (data safety): setting a DB aside never deletes a file, here or on the drive:
the new DB has no base, and without one nothing is deleted. What is lost is the old DB's
pending state, and each part errs on the side of keeping: deletes held for review come back
from the drive; Recently deleted's bookkeeping is read from the drive again (a removal's time
is the server's: none goes for good sooner); a download placed but not recorded is adopted by
its hash; what a delete or a download left in `.hbsync/aside` goes only where its bytes are the
synced version its name says, else it goes back to its place, or stays there and is told; an
item parked under `.hbsync-move-<node>` keeps that name; an edit not sent yet becomes a
conflict copy beside the drive's version.

## `config.toml`

```toml
device_name = "Anna's laptop"   # optional; the computer's name otherwise
paused = false                  # hbsync pause / resume

[mass_delete]                   # sync semantics, the mass-delete guard
min_files = 50
fraction = 0.25

[[roots]]
identity = "anna.example.com"
folder = "/home/anna/Homebase"
# role = "documents"            # a role folder (sync semantics §12); none for the main folder
# desktop = "<uuid>"             # or this computer's Desktop: its own folder in Desktops
```

Unknown keys are an error. An identity is read as the client keeps it, here and on the
control socket: in lower case, without a trailing `/` (`Anna.Example.com/` is
`anna.example.com`). Writes replace the file in one step. While the daemon runs, it alone
writes it: as it adds and removes folders, and to keep a pause. The CLI, setup and the tray ask
it; when none runs, they write it themselves. Every change reads, changes and writes the file
holding `config.lock` beside it (one writer at a time, in any process). A program that finds no
daemon running keeps that lock from looking until it has written, and a daemon starting takes it
before its own lock, and reads the config and binds its socket under it: it starts after such a
change and reads it, and a program that finds it running can ask it.

Recently deleted keeps removed items 30 days, then deletes them for good: not a setting (the
purge is the account's, so every client keeps 30). A `keep_deleted_days` an older version
wrote is no longer used: the file loads, with a warning (once a run), and the next write
leaves it out.

A hand edit while the daemon runs isn't watched for; each setting takes effect as follows:

| Setting | Takes effect |
|---|---|
| `device_name`, `mass_delete`, a root's `role` | when the folder's sync (re)starts: the daemon's next start, a login, or a restart after a failure |
| `paused`, `paused_until` | at the daemon's next start (it holds the pause meanwhile); while it runs, `hbsync pause`/`resume` and the tray set them |
| `[[roots]]` added or removed | at the daemon's next start; while it runs, `hbsync add`/`remove` and the tray do it |

While the file doesn't read (being written, a typo), a folder's sync waits to (re)start, and the
daemon's own writes (a pause, a folder) are refused.

## Credentials

In the OS keychain, service `Homebase Filesync`, account = identity, value = the credentials
JSON (identity, client auth token, shared secret, and the app's zero-knowledge key: it opens the
drive's key once the drive is private, `encryption.md`; a login from before this client asked
for it has none, and the tray and `hbsync status` ask it to log in again):

- macOS: Keychain Services, the login keychain, which Migration Assistant carries to a new Mac
  (keeping the item on this Mac, `AfterFirstUnlockThisDeviceOnly`, needs the data protection
  keychain, and that a provisioning profile and keychain-access-groups entitlement the app
  doesn't have). The login keychain lets only the program that made an entry read it without
  asking, so the entry is made again with an access list naming the tray, `hbsyncd` and
  `hbsync` (by their code signatures, which an update keeps; `mac_keychain.rs`): after each
  save, and by the tray as it starts, before it starts the daemon, for one an earlier version
  saved (up to 0.10.9 the daemon asked for the login password at every logon). A list can't be
  changed in place without the keychain's password. Never asking, the tray leaves an entry it
  may not read and delete so (one `hbsync setup` made); one that can't be added again is put
  back as it was, or, failing that too, the credentials go to the file (and back into the
  keychain at the next read). Made again, the entry is gone for a moment: a daemon reading it
  just then finds none (once per entry);
- Windows: Credential Manager, with `CRED_PERSIST_LOCAL_MACHINE` persistence: a roaming
  profile doesn't carry it to another computer (an entry written before, roaming, is written
  again so when read);
- Linux: the Secret Service (GNOME Keyring, KWallet) over D-Bus, which has no notion of
  keeping an item on one computer: a copied keyring carries it.

When no keychain answers (a Linux without a Secret Service, say), the credentials go to
`<config>/credentials/<identity>.json` (named as the state DB's folder: a port's `:` as `_`,
which Windows refuses; a file of an earlier version named with the `:` is read and moved),
mode 0600 in a 0700 folder (on Windows the profile
folder is the user's only), and `hbsync status` says so. Credentials found in the file while the
keychain works are moved into it. `HBSYNC_CREDENTIALS=file` uses the file only. The file is
replaced in one step (a crash leaves the old one or the new one).

A keychain that is there but can't be read (locked at logon, before the session unlocks it) is
not "not set up": the daemon waits for it (status `failing`, with the reason). `hbsync logout`
says so when it couldn't reach the keychain to remove the credentials there.

## The daemon

1. Takes the lock (`<state>/hbsyncd.lock`, an exclusive lock the OS drops when the process
   ends, with the pid in `hbsyncd.pid`): a second daemon says which process runs and exits.
2. Reads the config. Not set up: it says so and exits.
3. Answers on the control socket from now on.
4. Starts each account (identity) of the config on a thread of its own
   (`hbsync-app/src/daemon/account/`), which:
   1. opens its state DB, before any request: one only the user can set right (corrupt, from
      another version, another identity's) is shown on its folders (`failing`, with why) and
      looked at again hourly, at a wake-up or at Sync now, asking nothing; the other accounts
      sync on;
   2. reads the credentials, waiting (backoff 5 s doubling to 5 min, ended by a wake-up or
      Sync now) while the keychain can't be read. None: it says so and the account ends;
   3. connects to the identity, retrying with the same backoff while it can't be reached
      (`offline`, at least as long as its `Retry-After` says); a refusal (the device revoked)
      shows as `denied` and is asked again hourly (new credentials start it over at once), as
      does a private drive this login holds no key for (`encryption.md`; the folders' status
      says which, `lacks_key`). Meanwhile `pause` and `resume` work (kept in the config);
      other requests are refused. Sync now is refused too ("Trying again to connect to
      <identity>…" once a try failed, else why it doesn't run), and has the account try at
      once, as a folder's Sync now does;
   4. opens the account's `Drive` and the notification socket, and runs a sync loop
      (`Runner`) for each of its folders until a stop request, SIGTERM or SIGINT. It passes the
      notifications on to every folder's loop, reconnects the socket after a sleep, and has
      Recently deleted's requests and its daily purge (not while paused) run on a thread of
      their own, one at a time: the account's loop never waits for them (a purge waits on the
      state DB while the folders' first syncs hold it). What a purge found not there once (a
      delete for good this device missed) that thread asks again a minute on, once (sync
      semantics §8b).

   Sync now ends each wait of 1 to 3 (the DB, the keychain, connecting) and the wait before a
   DB of another drive is set aside again, one try a click: one asked during a try brings
   another right after it, one asked before it began adds nothing.

   One folder's loop failing is started again after a pause (from 5 s, doubling up to 5 min,
   reset after an hour without failing), the folder showing `failing` with its error
   meanwhile; the account's other folders sync on. A loop that can't start stops its account.

   **Refused (401, 403).** Once the identity refuses this computer (a sync, a read of the
   feed, or the notifications' upgrade; its own answer, with `X-Odin-Version`: a hotel's or a
   proxy's 401 or 403 is offline), the account is latched (`Drive::deny`): its folders
   show `denied` and ask nothing but one sync an hour each (a 403 for one write needn't hold
   the account for good), its puller reads nothing and wakes no folder, the daily purge waits. The notifications ask again
   after 5 min, doubling up to an hour: once they connect (the credentials work again), or the
   user asks (Sync now, resume), or new credentials start the account over, it syncs as before.
   The notifications' refusal latches the account as any refusal does, but leaves a refusal for
   want of the drive's key shown as it is.

   **A refusal stays shown** (`denied`, why, `lacks_key`) through failures that would show
   offline (no answer, a 5xx, a 503 or 429 with `Retry-After`): they don't change the
   identity's last word on the login. The `Drive` keeps it beside its latch: Sync now lifts
   the latch, not what is shown. A sync in the account that began after it and went well ends
   it (the folder shows idle then: never refused at once); a pull that asked, or the
   notifications connecting, end one of the login (not one for want of the key: the login
   says nothing of it). A folder says it lacks the key only while it shows refused. While the
   account connects, it keeps its own, until it connects. A paused folder shows a refusal too
   (`refused_paused`, with `lacks_key`), one from before the pause or since (the
   notifications'): still `paused`, so it can be resumed, but told as refused.

An account stopped by what only the user can fix ends alone; one failing otherwise stops the
daemon (it is restarted whole).

**Stopping** (a stop request, SIGTERM, SIGINT, an account failing) ends every account's work
between operations and waits for the requests in flight (a transfer, a batch of deletes for
good, a read of the feed) at most 15 s (`daemon::STOP_WITHIN`: under launchd's 20 s before it
kills a job; a batch of deletes for good takes about 18 s on a slow Homebase, a large transfer
minutes, a server that hangs up to a request's timeout). Past it, the daemon ends without them,
as a crash would, but with its state DBs whole (`hbsync_state::hold_for_exit`): it waits for
the write in progress, however long it takes (no transaction is left open), makes every
commit durable, holds every later write, and exits; the threads still waiting for an answer
end with the process. `hbsync stop` waits for the daemon to be gone, a minute at most (a daemon
of an earlier version, stopped by an update, waits for every request in flight).

What those threads did is found again at the next start, as after a crash (sync semantics
§8a, §8b): a transfer cut short goes again, a delete for good the server carried out without
its answer being written is found not there by the next emptying or purge and confirmed by its
header, an upload it took is found again (a re-create answers 4105). As at a crash, a hard
delete announced and not taken yet is lost (its file's row is stale until it is next written),
and a thread that did something on disk without committing it yet is cut there (each
operation's write-ahead records and guards take it from there, §8a).

Exit status: 0 when stopped, when there is nothing to do (not set up, already running), and on
an error only the user can fix (a state DB that is corrupt or from another version, a config
that doesn't parse, credentials that don't parse): a service manager starting it again every
few seconds can't help; 1 on any other failure, a full disk or a volume not mounted yet
included (service managers restart it then).

### The sync loop

- **No live watcher** (it couldn't start: inotify's instances, 128 a user, all taken by other
  programs, or its watches on a very large tree; or it stopped): the folder's changes are found
  by its look, a whole walk once a minute. The user is told in a note, once a run (and `hbsync
  status` says why while it lasts). A watcher is asked for again at the next look, then
  less often while it fails (doubling, up to 32 looks: a tree over the watch limit fails each
  time, and each try walks it); once one starts, the look's walk catches up on what changed
  meanwhile (again at each look till it has), and the status and the note say no more of it.
- Syncs when the folder changes (live watcher; not its own writes coming back), when another
  folder's sync changed this one's part of the drive, when the identity announces a change on
  the drive (notification socket; once its announcements have stopped for 1 s, at most 10 s
  after the first, so a burst of deletes from another device reaches the mass-delete guard
  whole), when the socket connects (again), and on request. A sync that left work unfinished
  (the round limit, or operations skipped or failed; never deletes held for a confirmation)
  is tried again after 5 s, doubling to 5 min while the tries do nothing and starting over
  after one that did some, without holding back other syncs; no sooner than the wait of what
  it left, where that has one (a write on its way to another identity's drive, a download's
  second look: sync semantics §8a). A sync that tried to read a file and couldn't (locked,
  unreadable: sync semantics §6.3) is followed by another on a clock of its own, as nothing
  tells when such a file can be read: 5 s after a file is first among them, then twice as
  long after each such try, up to an hour. A sync for another reason meanwhile reads them
  too, and leaves that clock as it is. One that left a large file unread as written a moment
  ago is followed by another within 5 s, whatever that clock says. After a failure it waits 5 s,
  doubling to 5 min. When the socket connects again, a folder waiting for either goes at
  once.
- **Announced changes** name their file (a minimal row, odin-core #1970): a file deleted for
  good is gone from the account's picture within a second (a hard delete leaves no row in the
  feed), and versions the account has already are taken as a slim feed page's rows; the feed
  is read only when something announced isn't known, or an event didn't say which file. One
  ref per file counts (a delete for good ends it; else the newest), so a write made twice, or
  made then deleted, needs no read. A hard delete announced is taken within a second (what is
  announced within a second of it, up to 500 changes, is taken in one write, hard deletes
  before the rest), also while paused (it is in no feed; it writes only the account's DB, the
  folders sync it at the resume), kept and tried again with a growing pause when that fails,
  and its file id is never let back in by a later row. When the daemon stops, what was
  gathered is taken first; only a crash in that second loses a hard delete, and then the file's
  row is stale until it is next written (a file deleted for good answers not found). A read
  of the feed asked for (connecting, the timer while not connected) doesn't wait. Live changes
  beyond 2,000 are read from the feed instead.
  Announced changes are taken one at a time with the pulls, on the account's pull thread
  (started again if it ended), never on the account's loop. A timed pause runs out for the
  account as for its folders.
- **Own writes aren't announced** (`excludeOwnWrites`, odin-core #1971): the socket leaves
  out the writes made with this computer's own token (its client registration), so what is
  announced is another computer's (or the phone's) doing. Nothing waits for an echo, and no
  feed is read for them: the executor records each write from its answer (version, token,
  and `versionUpdated`, the server's time of that version, as its header and its row in the
  feed show it: an own removal's for Recently deleted and the purge). An answer without
  `versionUpdated` (null: only
  for a peer-only update, which this client never makes) leaves that time unknown, a
  removal's shown as just now and never purged, until a feed read the client makes anyway
  passes that row; it never asks for a read. The rows of its own writes stay in the feed
  ahead of the cursor and are read slim (versions it has) at its next read. The account's
  other folders hear of the writes through the account's drive, which they share, not the
  socket.
- **Known limitation: one login per computer.** The notifications leave out every write made
  with the computer's own login (its client registration), so two computers using the same
  login don't hear each other's changes: each gets the other's only when its notifications
  reconnect, at its start, or with a change from a third computer it doesn't know, which can
  be hours. Windows keeps the key on the computer; macOS Migration Assistant carries the
  login keychain to a new Mac; a Linux keyring copied to another computer carries it. So a
  migrated Mac, a copied keyring or a credentials file copied by hand can cause it. Nothing
  detects it: log in again on the second computer (`hbsync login`), which registers it as a
  computer of its own.
- **When the feed is read**, and only then:
  - at a folder's start (and once more if its local catch-up, a walk, took long);
  - when the notifications connect (again): the account pulls, as changes made meanwhile
    weren't announced (connected while paused: at the resume). Only once that read worked
    are the drive's changes taken as announced (the account's picture *current*);
  - when an announced version isn't known, or an event didn't say which file. That one read
    brings it: the server announces a write once it is committed and its cached answers are
    cleared, and a row it holds back for a moment comes with more rows to follow, which the
    read reads on (`homebase-api-notes.md`, the change feed). Nothing is read for again;
  - every 5 min while the notifications aren't connected;
  - by a sync while the account's picture isn't current: the notifications aren't connected
    or their read after connecting hasn't worked, or the account is behind. It is behind
    when it can't be sure its picture is complete: a pull failed, the notifications were
    lost or refused, a write's answer was lost (it may have landed), or the drive refused a
    write for its state (a version moved on, a node id taken, a file gone: a change it
    wasn't told of, or an earlier try of its own write that landed unanswered). After a lost
    answer or such a refused write the sync reads at once; a read that works ends it;
  - by a sync the user asked for (sync now, a resume, answering held deletes) or the
    machine waking up; asked until a sync ended, so a failed one asks again;
  - before Recently deleted's restore, emptying and the daily purge, while not current;
  - when this device makes a role folder that another device made meanwhile.
  A sync woken by a local change or by the account's drive reads nothing while current,
  and none reads after its own writes. A read starts with a page of 500 rows; slim pages grow
  to 2,000 in a run of them (a slim page with something new is read again whole, as far as 500
  rows go, after its rows before the new one, read slim, when 500 wouldn't reach it).
- **One whole re-read after the upgrade** that reads a version's time from the server's
  `versionUpdated` (the state DB's migration 28 asks for it, as a device does by itself after
  29 days away): a client from before kept a share change's time for a version it first read
  after it (filesync #385), and a row read again takes the server's time where it decides
  something (a removal's, and a node's in a removed folder). Once per state DB: a page of 500
  whole rows, the rest slim (about 0.5 KB a file on the wire, as measured for minimal rows:
  API notes, "Change feed"), a read per row, and a write only for a row whose time was
  another.
- **One whole re-read of each share after the upgrade** that keeps whether a shared item
  may be changed (the state DB's migration 29, a share's DB only: an identity's own drive
  isn't read again for it): what the store holds was read before the headers' word was
  kept, and each row read again takes it (sync semantics §13, "What may be changed is told
  per item"). Once per share's state DB, in whole pages as a share is always read (a share
  of 10,000 files: 20 requests, about 25 MB), and a write only for a row shared for
  editing.
- **No poll:** nothing syncs on a timer while the notification socket is connected. The
  drive is read from the feed's cursor, so what wasn't announced (the socket was down, a
  notification got lost) arrives at the next (re)connect, when the account pulls as at start
  (which wakes only the folders it concerns), or with the next change announced that the
  account doesn't know. One read more is made while connected: after a read of the feed from
  its beginning (this computer back after long) that is left open, the drive is read on,
  5 minutes later each time, until the files the feed no longer shows are all answered
  (sync semantics §8b: one said "not there" goes at the second saying, a minute to an hour
  on; where the asking gets nowhere the pause doubles, up to about a week). While the
  socket isn't connected (not yet, not any more, or never: a proxy blocking it, a refusal,
  its thread not starting), the account reads the drive every 5 min instead. Nothing is
  pulled while paused; the account's pulls run on a thread of their own. A dead socket is
  noticed within 75 s (no frame, not even a pong to the ping every 30 s) and reconnected
  (backoff 1 s, doubling to 30 s); a refused subscription the same way, but not sooner than
  every 5 min.
- **No wake-up while idle:** the daemon's threads block until something happens or the next
  thing is due. A folder's loop waits on one channel (requests, the watcher, the drive's
  wakes) until a backoff, a retry, a pause's end or the look of a folder without a watcher
  (and 10 min at most); the watcher rings it, and the journal position is taken once per
  batch, not on a timer (on Windows, where the journal is the whole volume's and turns over
  as others write, a quiet folder's stored position is read on from once the journal says it
  is getting old, as a start-up would, and the position read up to stored: asked at one of
  those wake-ups, a quarter of an hour apart at least, so the next start-up reads the journal
  instead of walking the folder). An account's loop waits on one channel (requests, its
  notifications, its folders' ends) until the announcements quiet down, the read while not
  connected, a restart or the purge's look (10 min). The daemon's own loop waits for an
  account to end or a stop. The notification socket's thread blocks until a frame comes or the
  keep-alive is due (a stop or reconnect shuts the socket down). The tray is sent the status
  when it changes (`watch`, below). Left on a timer: the notification socket's ping (every
  30 s), the sleep poll below off Linux, the 10 min bounds on a lost wake-up, and the tray's
  minute (relative times).
- **Idle connections:** an account's HTTPS connections stay open for reuse while calls come;
  15 s after the last call ends (when they could no longer be reused anyway) they are closed,
  with their buffers, by a thread that waits without a timeout while nothing is open or calls
  run. The TLS sessions are kept: the next call resumes one instead of a full handshake
  (measured on frodo: ~1.3 KB on the wire against ~4 KB).
- **Pause** stops a running sync between operations and before the next transfer (transfers
  in flight finish); nothing syncs until resume. The watcher keeps recording changes. A pause
  survives a restart (`paused` in the config).
- **Sleep:** the daemon notices it on a thread of its own: on Linux the kernel tells it (a
  timer cancelled when the wall clock is set, as a resume does); elsewhere a 30 s wait that
  took over a minute by the wall clock means the machine slept (the OS's power notifications
  are a follow-up). Every account then reconnects its notification socket, and every folder
  syncs at once and forgets its backoff.
- **Network changes:** the reconnect backoff (at most 30 s); no OS hooks yet.
- **Ignore rules:** `.hbsync/ignore` is read again a second after the watcher saw it change
  (once a minute in a folder without a watcher) and on a sync request; an edit restarts the
  engine with the new rules (sync semantics §10). A line that isn't a valid rule is skipped,
  and the folder's notes say so once a version of the rules: ".hbsync/ignore line 3 isn't a
  valid rule and is skipped: …" (several: "lines 3, 5 and 9 aren't valid rules and are
  skipped (line 3: …)"); the note goes once the lines are fixed. A bad line that starts with
  `!` (a negation, indented or not: skipped, it would ignore what it keeps synced) stops the
  folder's sync, failing, till fixed, with one note naming every such line: ".hbsync/ignore
  line 2 isn't a valid rule (…), and keeps things synced: syncing stops till it is fixed (fix
  it to resume)"; it goes once fixed. A file that can't be read stops it too, failing, till
  it can.
- **The folder of shares:** the folder at the top of the account's folder that is on record
  in `.hbsync/shares` (by its file id and its marker's token) and holds that marker,
  `.hbsync-shared` (what other identities share with the account is synced into it) is left alone by the account's
  folder, whatever its name: nothing in it is sent, and an item of its name at the top of
  the drive isn't brought here while it holds the name (sync semantics §10, "The folder of
  shares"). A marker in any other folder does nothing. It is looked for with the ignore
  rules, and at once when the watcher sees an entry at the top made, removed or renamed or
  a marker in a folder there; a change restarts the engine as an edit of the rules does. As
  the folder opens, a folder of shares the record no longer finds (the sync folder restored
  from a backup, the folder moved to another volume and back) is taken again, if it is the
  only folder at the top that isn't synced and holds the record's marker; the log says so.
  While the folder on record isn't at the top, a folder there that comes to hold its marker
  opens the folder again for that (sync semantics §10); one that isn't taken (it is synced
  as the account's own, or more than one holds the marker) is said in the log, once an
  open. A record that can't be read stops the folder's sync, failing, till it can; so does
  a volume whose kind can't be told as the folder is put on record (a record without the
  file id would let any folder holding the marker pass for it).

  As the folder opens too, before the rules are read (`shares::place`): where the account
  has shares and no folder of shares is on record, one is made, named `Shared`, or the first
  of `Shared-2`, `Shared-3`, … (up to 99) that nothing has (the main folder's runner makes
  it, for an account other identities share with: which those are comes with the share
  markers, so until then none is made). Never where one is on record,
  at the top or not: one moved into another folder, or whose marker can't be read for a
  moment, would be a plain folder for good once another took its place on record, and
  what it holds would be sent. The log says that none is made. (One on record that never
  got to the top, its making stopped before the rename into place, is put into place as it
  is.) A folder of shares that can't be made (no name free, something in the way in
  `.hbsync/tmp`) stops nothing: there is none, the log says why, the account's own items
  sync on, and it is tried again after a minute the first three times, then every ten
  minutes (the making alone: the folder is opened anew only once that made it), and whenever
  the folder opens. Not while the folder is paused: nothing in it is made or renamed then, and
  no timer wakes it; it is asked as it syncs again.

  While the folder of shares on record isn't at the top, **shares are off**: nothing of
  what others share syncs (their runners stop: there is no folder to sync into), and the
  main folder's status says so (`shares`: `gone`; `hbsync status`, the tray's menu). There
  are three ways back, all the user's: move the folder back to the top (it is known by its
  record, under any name); `hbsync shared-folder --make` (`make_shares`), which makes a new
  one under the usual name, or its next free number, with the record's token and file ids
  kept beside the new folder's, so the one that was on record is the folder of shares
  wherever it still is in the sync folder, and never sent; or
  `hbsync shared-folder --take <folder>` (`take_shares`), which names a folder at the top
  as it: its marker is written and it goes on record, the same way. A folder taken that was
  synced as the account's own is left out from then on, so what was sent of it leaves the
  drive (sync semantics §10, rules 1 and 2: held over the mass-delete limit, and in
  Recently deleted) and all of it stays on disk; that is the way out for a folder of shares
  that was sent before it could be taken back (§10, "Back as a copy"). Both are refused
  while a folder of shares is at the top, while the folder is paused, and for an account
  nothing is shared with; to take, also for anything but a folder at the top: the one
  the top lists under that name, or else the only one whose name compares as it (another
  case, another form of an accented letter). The runner does them between syncs, in the
  order asked, and opens the folder again; one that fails is told as a note, and so is one
  taken and not done because syncing stopped first. A folder says where its folder of
  shares is once its sync has opened it: before that (starting, paused from the start)
  `shares` is left out, as for an account nothing is shared with.

  And the folder of shares gives way: when an item at the top of the folder's part of the
  drive (as the account's DB has it; not a role folder, whose name is free in the main
  folder) or another item at the top of the folder has its name, as names compare there, it
  is renamed to its next free number (`Shared` to `Shared-2`, `Shared-2` to `Shared-3`; a
  name ending in a number from 2 to 98 after a `-` counts as numbered, the user's own too),
  its marker and its file id with it, so it stays the one on record; the log says so. A new
  name is another filter (sync semantics §10, rule 4: the folder is walked whole once).
  Not to an item of the drive this device synced and is taking off it, whose name is about
  to be free: one deleted here, and the very folder that was named as the folder of shares
  (`take_shares`), which keeps the name the user gave it (the item is deleted on the drive
  though its name is filtered: §10 rule 2; once it isn't going after all, put back or
  changed on the drive meanwhile, its base is gone, and the folder of shares gives way).

  It gives way to the drive's item whenever that one comes: a sync that finds one under its
  name, after reading the drive and before planning anything (one lookup by name, only where
  a folder of shares is there), plans nothing and isn't shown as a sync (an answer to held
  deletes given for it is kept for the next); the engine restarts, and gives way as it
  opens. So an item this device has synced that takes the name on the drive (renamed on
  another device) is renamed here as anywhere, never taken from here as masked. Where the
  rename fails (a file in it in use on Windows, no number free) the drive's item is masked
  meanwhile, which loses nothing, the log says why, and it is tried again every ten minutes
  (the rename alone, also on a folder with nothing else to sync, never on a paused one: the
  folder is opened anew only once it gave way) and when the folder opens for another reason. Where it fails for an item
  beside it in the folder (which would leave the drive, left out with it) the folder's sync
  stops, failing, till it works.
- **The folder gone** (moved, deleted, a disk not mounted: its marker missing): nothing
  syncs, the status says why, and the loop waits for it to come back. It never creates a
  marker: only `hbsync setup` does. A folder that goes while a sync runs isn't made again by
  it either: the client makes its own folders in it (`.hbsync`, the downloads' `tmp` there)
  only where the folder they are in is there (`make_dir_in_place`), so a download begun then
  fails instead of landing in a new folder at the old place (engine
  `a_folder_that_is_gone_isnt_made_again_by_a_sync`).
- **Held deletes:** the status shows how many (deleted here, to go from the drive; removed
  elsewhere, every synced file), some paths, and a token naming exactly these deletes and
  which way each goes, until they are answered (nothing expires; a held removal of every file
  lasts across restarts). An answer carries the token back: `confirm_deletes` lets exactly
  them through, `put_back` puts exactly them back (sync semantics §7). The folder's runner
  checks it when it comes, against what it holds: when the held deletes changed since, or the
  folder is gone (nothing is held there meanwhile), it is refused; otherwise it is taken, and
  only then is the reply Done. One answer each time they are shown: another is refused until a
  sync shows them again. A taken answer goes with the next sync (after one in progress;
  while paused, once syncing resumes), for the deletes it named: any held since stay held,
  shown again. One dropped after it was taken (the folder went, or was set up again) is told
  in a note. A put back that fails runs once more a minute on, while the same deletes are held
  and nothing else answered them (what the identity said once isn't there is gone for good
  then, sync semantics §8b); the note says so. The tray says "812 items in Homebase were deleted on this computer (or newly
  ignored). Delete removes them from Homebase and your other devices too: Recently deleted
  keeps them. Put them back keeps them on Homebase and brings them back here. …" (or,
  everything removed elsewhere, "Everything here was removed on another device: 1,200 items.
  Delete removes them here too. Put them back keeps them here and restores them on Homebase,
  for every device."; or, a removal elsewhere not finished on the drive, sync semantics §7,
  "1 item was removed on another device, and removing it from Homebase didn't finish. Delete
  finishes that and removes it here too: Recently deleted keeps it. Put them back keeps it here
  and restores it on Homebase, for every device."), with **Delete** and **Put them back**;
  each button names its answer, and a form without one does nothing. The CLI says the same
  with its commands in place of the buttons, and asks one question. The reply says when they go: "with the next sync", or
  "once you resume syncing".
- **A read-only folder** (sync semantics §13; what another identity shares with the account
  is one, its status naming that identity as its `sharer`): the runner is given the folder
  that what changes here moves out to, outside the folder and on its volume, and tells each
  move in a note ("report.txt: moved to …, as this folder is read-only (what changes here
  isn't synced)"). Its files are read-only on disk as they are placed (sync semantics §13,
  "Read-only on disk"), so most saves there don't happen at all. Held deletes there are
  only confirmed or left held: a put back is refused
  as it is asked ("This folder is read-only: what it holds back can't be put back on
  Homebase, only deleted here or left held"), and nothing is asked of the drive. They are
  said as the sharer's doing ("Everything here was removed by tom.example, or is no longer
  shared with you: 80 items. Delete removes them from this computer too. They can't be put
  back: only tom.example can change what they share with you. To keep any of them, copy
  them to another folder first."), with **Delete** alone on the tray's page, and
  `hbsync put-back` saying so and asking nothing. A runner says whose drive it syncs when
  another identity's, and only then: one that doesn't isn't started (a share never passes
  for the account's own folder; `hbsync status` shows a share with `->`, and it is never
  the folder shown first).
  **A share is written to where the app may send to other identities** (Homebase: it holds
  the permission `UseTransitWrite`, `homebase-api-notes.md`, "The permission"; asked for at
  registration, and by `hbsync approve` for an install from before that). Its runner asks its drive (`Remote::writes`) as the
  folder opens and as each sync is due, and opens the folder again where the answer changed:
  - **Given the permission**, what is shared for editing is written to from the next sync
    on, and files that may be changed become writable on disk. (**[verified]** live
    2026-11-25: an install from before the app asked synced its share read-only and said
    so; its running daemon opened the share again, writing, 0.14 s after the owner's Allow.)
  - **Taken away**, the folder is read-only as a whole again, and a change waiting there
    moves out. Homebase tells this by refusing a send: that write is told as refused (as are
    the others of that sync, before they send anything), and the sync after it opens the
    folder read-only. (**[verified]** live 2026-11-25: with the permission taken away in
    the owner console, an edit's send was refused, 5 s later the running daemon opened
    the share read-only, moved the edited file out to the top of the sync folder and
    wrote the sharer's version back; `hbsync status` said so and named `hbsync approve`,
    and after that approval the same daemon wrote to the share again.)
  - **A drive that can't say** (its own server doesn't answer) leaves the folder as it is;
    one opened meanwhile is opened as it last synced (the engine's record of it), so a
    folder that wrote isn't made read-only, its waiting changes moved out, for want of an
    answer.

  The cost: no request while the app may. While it may not, one read of the security
  context at most once an hour, and only as a share's folder opens or its sync is due; two
  seconds after the last where the user asked for the sync (an approval given just now is
  found by the sync that follows it), and for nothing as the identity's notifications
  connect again (the context is read anew then). One asks at a time and the rest go by its
  answer, so the shares of an account, all due at once, make one request. One opening of
  the folder (its watcher, its catch-up scan) for each change.
  **An install that may not is told when approving would give it something.** A share that
  isn't written to says with each sync whether anything in it is shared for editing (the
  engine's `SyncReport::editable`: one query of the share's mirror at its engine's first
  sync and after each sync that planned something; measured 0.6 ms on a mirror of 10,000
  items none of which may be changed, 11 ms on 100,000; it stops at the first that may).
  The folder's status says so (`needs_edit_approval`), and the account's with it. Nothing
  waits or fails for it, so the tray's icon and status line stay as they are: its menu has
  a line ("Shared files are read-only until you approve editing") and **Approve editing
  shared files…**, and `hbsync status` a line under the account ("sharing: files shared
  with you for editing are read-only here until you approve: `hbsync approve …` asks your
  Homebase to let … change them"). Both lead to the one approval (below), which asks for
  what the app lacks. Where it may not read what is shared either, that is what is said
  and asked (its page asks for both). An owner who doesn't want to approve keeps the line
  and loses nothing: what is shared stays read-only.
  A share that writes (the status's `writes`; sync semantics §13, "What may be changed is
  told per item") is read-only for the rest of what it holds, and says so differently:
  `hbsync status` shows it with `<->`; what moves out is told as that item's ("report.txt:
  moved to …, as it can't be synced to tom.example from where it is"); and it holds its
  own deletes too, which are removals at the sharer's ("2 items
  that tom.example shares with you were deleted on this computer. Delete removes them for
  tom.example too: their Recently deleted keeps them, and only tom.example can restore them
  from there. Put them back brings them back to this computer.", then "The rest was removed
  by tom.example, …" for what the sharer removed). Its own are put back when asked (they
  come down again; nothing is written there), with **Put them back** on the tray's page
  where any are held; with none of its own held, a put back is refused as before ("These
  were removed by their owner, or are no longer shared with you: they can't be put back on
  Homebase, only deleted here or left held").
- **What another identity shares** (the account's `shares`, `AccountParts`: none in the
  product until the identity's share markers are read) is synced by a runner of its own on
  the account's thread, read-only, on that identity's drive and its DB
  (`Paths::shared_db`), into `<the main folder>/<the folder of shares>/<the sharer>` (the
  sharer's identity spelled as a folder's name here). What changes there moves out to the
  main folder's top, where it is the account's own. The main folder's runner tells the
  account where the folder of shares is each time it opens the folder; the account makes
  the share's folder there (never where its place isn't in the folder of shares any more,
  by the record; never where something else has its place, a link to a folder neither) and
  starts its runner, which sets the folder up in the share's DB as it opens it, while it
  holds no marker (what it holds that the sharer's drive doesn't moves out then, as any
  change there). A folder there that holds a marker the share's DB doesn't know (another
  folder renamed into its place; the share's DB lost) is never taken over: the share's sync
  fails, saying so, until the folder is moved away or deleted (it is made again then). Each
  sharer is synced once, under a name of its own: one more of a sharer, or of a name
  another has, is left out, told in the log. When the folder of shares has another name (the
  user's, or one it gave way to), is gone, or the main folder is removed, the runner stops,
  and starts in the new place once it has ended (the folder is found again by its marker).

  **Whose shares are synced** follows the identity's share markers (node schema, "Sync
  markers"). They are read:
  - whenever one changed: the notification socket tells a marker's event as its own
    (`Event::Markers`, **[inferred]** from a node's event: it carries the file's type);
  - whenever the drive is read for what wasn't announced (a marker's change isn't then
    either): as the notifications connect, at the resume where they connected while
    paused, and on the timer while not connected (5 minutes);
  - at the account's start where it has no notifications, and 10 s after it where they
    haven't connected by then (a connect reads them: read before it, they would be read
    twice at every start).

  One request a read; no timer of their own but the second read before a share is off
  (below). Never while the account is paused, and never
  on the account's thread: a thread of its own reads them and opens shares, asked for one
  thing at a time (so a pause, or the account's end, holds back all but what is under
  way), and the account takes its answers as messages. A read or an opening that fails is
  tried again after a pause: 5 s doubling to 5 minutes; 5 minutes at once where only the
  user can mend it; an hour where the identity refused the login; never sooner than the
  server asked. A share waiting so is tried at once at Sync now, as the machine wakes, and
  whenever the markers are read. The drive's timer doesn't ask for a read while the login
  is refused. What they say:
  - A share a marker turns on is opened and synced. The main folder's runner makes no folder
    of shares while nothing is shared: it is told to as the account's first share comes
    (made at once, and the folder opened again with it; where one is on record already,
    nothing is opened again).
  - A share a marker turns off has its runner stopped, and its copy is taken off this
    computer (below), once two reads at least a minute apart say so: a share synced here,
    and one with records here that isn't (turned off while the daemon didn't run). After
    the first the share stays as it is (synced on; one not synced is neither opened nor
    ended) and the markers are read again a minute later (the one timer of theirs); a read
    between that says it is on, or whose marker for it doesn't read, starts the minute
    anew; a read that fails changes nothing. One answer that left a marker out (a listing
    from before it was written) would take the whole copy off only to download it again;
    it costs one request each time a share is turned off.
  - A share whose marker doesn't read stays as it is (synced, being opened, or ending), and
    so does every share while the markers can't be read at all: never taken for turned
    off, nor for turned on again.
  - A share that can't be opened is left out, said once in a note, and tried again by itself
    (the pauses above); the account's own folders and its other shares sync on. One that
    can't be synced here at all (no folder can have its sharer's name, or another share's
    folder has it) isn't opened: said in the log.

  **How a share is opened** (`account/sharers.rs`, `hbsync-homebase` `drive/shared.rs`):
  - A sharer is who a marker of the owner's names: a domain name and nothing else, which
    the marker's reading sees to (node schema, "Sync markers": a marker naming anything
    else doesn't read, nor does the owner's marker for itself sync anything). The name
    becomes a host, and a folder's: that of the share's records
    (`<state>/accounts/<identity>/shared/<sharer>/`).
  - Their drive is read on their server with a token it made for this identity's connection,
    asked for through the identity's own server (one request; homebase-api-notes, "Shared
    with you"). Each token asked for stays a row on their server, so it is **kept**: in the
    file `token` beside the share's state DB, sealed under this login's shared secret (the
    keychain's; the file opens nothing by itself), and it goes with those records when the
    share ends. Logging out removes it too (it opens nothing once the credentials are
    forgotten; one that can't be removed stays, as useless; where the keychain couldn't be
    reached and the credentials may remain, it goes all the same, and a start on them asks
    for a new one); unlinking keeps it with the credentials, so setting up again asks for
    none. A token kept under another login (signed in again since) or a damaged file is
    none: a new one is asked for. A file that can't be read fails the opening instead,
    tried again: asking then would leave a row at every try. A token that makes no client
    (their server gave a secret that isn't a key) is kept too, and fails the opening for an
    hour after it was asked for (the file's time); then a new one is asked for.
  - A token their server refuses (401) is replaced: a new one is asked for, kept, and the
    request repeated with it, by whichever reader met the refusal (two at once ask for
    one). Not again within an hour of the last one asked for in this run, the one the
    opening asked for too: a server that refuses every token it makes gets one an hour
    (and one a start of the daemon), the share refused meanwhile. An ask that this
    identity's own server refused (this login, the app's permission) made no token and
    doesn't count, and is what the share then says (the owner can lift it); one that
    failed any other way, their server giving none too, may have left a row there, and
    counts, the share still saying that they refuse the token.
  - The shares with records on this computer are those folders holding a state DB: one of
    them no marker turns on has its copy removed (below), opened for that without its
    sharer, of whom nothing is asked.

  **A share that isn't synced any more has its copy removed**, once its runner has ended
  and the folder of shares is known (it waits where not), on a thread of its own, one
  share at a time (`account/ending.rs`; sync semantics §13, "A share that isn't synced here
  any more"). Checked before anything is touched:
  - the share's drive is another identity's, and its state DB is where this account keeps
    that sharer's: nothing else is ever removed as its records;
  - its folder is in the folder of shares on the main folder's record, itself a folder and
    not a link to it (one renamed since is neither emptied nor taken for gone; a share is
    started under the same check);
  - it is a folder, and so is its state folder (`.hbsync`): a link at the place of either
    is never followed, whatever it leads to;
  - it is set up for this share's own state DB, by its marker: a folder with another's
    (renamed into its place) is left as it is, with all in it.

  Then:
  - What is there as it was synced is deleted; what was changed or put there, what is never
    synced (a link is moved as a link, never followed), what the user's rules keep on this
    device, and the rules themselves (`.hbsync/ignore`) move out to the top of the main
    folder, never over anything.
  - Where nothing is left, junk files at the folder's top and in its state folder are
    deleted (there also a probe of the volume a crash left), then the client's own state
    in it, piece by piece (what a transfer left, the place it sets aside in, which must be
    empty, and last its marker: cut short before, the folder is still proven this share's,
    and the next try finishes it), then the folder, and after it the share's state DB. Left, and keeping the folder: whatever the client had
    set aside there (§8a), and whatever else is in its state folder (the ignore rules where
    they couldn't move out, a backup an editor left beside them). Junk is only deleted once
    nothing else is left (should the folder then not go, for something put there in that
    moment, it stays without it); a folder on the junk list moves out with the rest that
    is the user's.
  - Where something couldn't go, or it failed part of the way, the folder and the DB stay,
    and it isn't tried again until the daemon starts again (or the share is turned on). A
    folder without a marker at the share's place (its own went with the last step of an
    ending cut short there, or its runner never set it up) isn't proven this share's:
    nothing in it is deleted, junk neither, and only an empty one goes, the share's state
    DB with it.
  - Said in a note: that the share isn't synced here any more; that its folder was
    removed, or why not, or how many items stay; and how many moved out, and where to
    (also where it failed after some had).
  - A pause holds it as it holds syncing (none starts, one under way stops between two
    operations and before its walk), and so does the daemon's stop: it is taken up again,
    found by its state DB here. What had moved out by then is said then (the removal that
    goes on later has none of it to tell).
  - A share turned off while the daemon didn't run is known the same way, as the markers
    are first read. One whose marker doesn't read then keeps its copy: the source says
    "unsure" for those it finds kept too. One turned on again while its copy is being
    removed is opened anew once that is done (one opened only to remove its copy is never
    synced as it is: it was opened without its sharer). One turned on again while its copy
    still waits its turn is synced on, as it is.
  - The source opens such a share without its sharer (`Sharers::open(.., to_end)`): one
    that ended gives no access any more, and nothing is asked of it.

  A share's runner whose folder is gone (deleted, renamed) doesn't wait for it as the
  account's own do: it ends, and the account starts it again after a pause, the folder made
  again and synced anew; one renamed stays where it is, unsynced. It never counts as one of
  the account's folders: not its main folder, not in the config, not set up again with the
  account's DB, not removed by `hbsync remove`; the status lists it after the account's
  own, pause and Sync now reach it, and Recently deleted is the account's drive's alone. A
  share's runner that can't start is tried again after a pause (5 s, doubling to 5
  minutes), and one whose DB can't be used backs off, the account's folders syncing on
  (its DB isn't set aside for it yet).

  A share has its sharer's notifications (`PeerRemote::notifier`: a socket to their
  server, with the token the files are read with; API notes, "Their notification socket"),
  taken as the account's own are ("No poll", above): a change is in the share's folder a
  second or two after it was made, and nothing is read on a timer while the socket is
  connected. Two things differ:
  - Their server announces nothing when a share's end passes, nor that a week is over
    (sync semantics §13: both are read for from the feed's beginning). So a connected
    share is read once more when the time kept for that is over, by this computer's clock
    as the last read left it (`Drive::reread_at`); where that read leaves the time as it
    was (it failed), again 5 minutes later. Such a read may be left open: the files the
    feed no longer shows are asked about a hundred a read, and one said "not there" goes
    only when that is said a second time, a minute to an hour later (sync semantics §8b).
    So the share is read on, 5 minutes later each time, until nothing is left open:
    without that, a file the sharer deleted for good would never leave this device. Where
    the asking gets nowhere (none of the files it asks about can be answered for now: a
    broken connection, a key not there yet), the pause doubles each time, up to about a
    week, so such files don't bring the read every 5 minutes back for good.
  - A refusal there is of the token their server gave, never of this login: nothing of
    the account's is held back, and the share is read on its timer all the same, as a
    read is what asks for a new token (the socket never does). A connection their server
    ends before subscribing it is made again once, a second later, and taken for refused
    the second time running; then asked again after 5 minutes, doubling to an hour.
  While not connected (not yet, a refusal, their server down, a proxy) the share is read
  every 5 minutes, and at Sync now; only while a runner syncs it. The socket is started
  as the account takes the share in, so that its first event finds someone to take it. A
  share no longer synced
  ends its socket as its copy starts to be taken off this device (one turned on again
  while it waited its turn goes on listening). It costs one socket per sharer, pinged
  every 30 s, on a thread that blocks, in place of 288 reads a day. It needs odin-core #2132 (a token subscribes more than once an hour).
  Not done: a token replaced by a read isn't told to the socket, which then connects at its
  next try (within its refused pause: some minutes of reading on the timer meanwhile).

  A share's folder is watched by the main folder's watcher, which is recursive and has its
  events anyway: the share's runner holds no watcher of its own, and takes what lies in its
  folder from that one (`hbsync_local::Feeds`; filesync #414). So nothing is held open
  below the folder of shares, which Windows wouldn't let be renamed otherwise (by hand, or
  to give way), and a folder there costs one inotify watch on Linux, not two (measured, a
  share of 101 folders: 205 watches on two inotify instances before, 104 on one).

  What that costs: a share is watched only while the main folder is.
  - Each time the main folder is opened again (its rules changed, the folder of shares came
    or went) its watcher is another: each share is told that events were lost, and walks its
    folder once. It isn't walked as the old watcher goes (a share's watcher away for less
    than half a look is taken to be back in a moment).
  - While the main folder has no watcher (it couldn't start one), or isn't open (its rules
    can't be read, its runner failed and is started again after a pause), a share is walked
    at each look, as any folder without a watcher. Its own status says nothing of it: the
    main folder's says what is wrong there.
  - Events lost by the main folder's watcher (a burst anywhere in the main folder, ignored
    folders too, that overflows the system's queue) are lost for each share: each walks its
    folder. A share's events also wait behind the main folder's on the one watcher thread:
    a share stores its journal position (what a start reads on from, macOS and Windows) only
    after a quiet period in which that thread handled nothing, so none while the main folder
    is busy (an older position only reads more at the next start).
  - Known limits: a share's folder renamed only in the case of its letters (Windows, macOS)
    isn't watched under its new spelling until the daemon starts again (#426); folders made
    once inotify's watches are used up aren't watched, for a share as for any folder (#425).

  A watcher follows no link (Linux: inotify names a folder by the path it was reached by
  last, so a folder also reached through a link in the tree had its events told under the
  link, where nothing is synced: they were lost, for the main folder's own folders too).

  Known limit, until the engine never makes a folder again that is gone: a share's runner
  that is downloading when the folder of shares is renamed keeps its old path until it is
  stopped (a second with a watcher, up to a minute without), and a download begun then
  makes `<old name>/<sharer>` again as plain folders, which the main folder would send.

- **Notes:** each conflict and failure is noted once; one that comes back sync after sync (a
  file that can't be read) isn't noted again until it has gone away. An operation left for the
  next plan is noted only when this device can't do it (a name or path it can't hold, access
  denied, the drive refusing it); one that went stale since the plan (the item changed or went)
  is planned again quietly, and told only when it keeps being skipped for ten minutes
  (something holds it back that the plan can't see: a file written all the time, one that can't
  be read). One waiting for another operation (a folder's base for its children's) isn't told:
  that one says why. A file another program holds locked, or one that can't be downloaded
  because the disk is full, is left for a later sync (no retry within the run) and is told
  like a stale one, when it keeps coming back for ten minutes. A full drive (Homebase's 507)
  is one note, "Homebase is out of storage": the uploads already queued in the run don't send
  their bytes, and every folder of the account holds its uploads for the time the 507's
  `Retry-After` says (between 30 s and a day; ten minutes without one), or until Sync now, and
  does the rest (downloads, moves, deletes); then one upload tries again.
- **Errors** are judged by one table (`hbsync_engine::policy`): the network or the server out
  of reach shows `offline`; that includes an answer that isn't the identity's (a captive
  portal's login page or a proxy's: no `X-Odin-Version`) and a redirect. A server that says
  when to ask again (429 or 503 with `Retry-After`: a paused identity says 10 min) stops the
  sync, and the folder or the account doesn't ask before then (up to an hour). A state DB
  error ends the sync, as a crash would: busy, the folder backs off; one only the user can fix
  (corrupt, from another version) is tried again every 5 min; the disk full, read-only or
  failing, after a pause from 5 s doubling to 5 min. A row on the drive the
  client can't read (not encrypted, another key, no content hash) is noted too. So is what a
  scan of the folder skips that the user may want to know: a folder it can't read (what is in
  it isn't synced), a name Homebase can't hold, a device or socket; one note a reason
  with a few of its paths, each item once a run of the daemon (again once a whole scan found it
  fixed). A link isn't a problem: links aren't synced by design (as junk and ignored items
  aren't), so they are only logged, each named, once a run. A
  sync that stops (refused, the drive out of reach) still tells the conflicts and failures it
  had come to. What is the account's is noted on the account (its status's `recent`), not on a
  folder: a restore or an emptying of Recently deleted that fails (it was answered before it
  ran), with what to do; a file on the drive this client can't read (another key, not a sync
  node), each version once while the daemon runs (a row that doesn't name its file, once a
  reason), and more than three new at once as one note. An operation the
  drive refused for good is noted once, and not sent again while it is the same (sync semantics
  §8a, refused): a change of the item, Sync now, or an hour sends it once more.
- **Progress** while a sync runs: its files (transfers, moves and deletes) and the bytes of its
  transfers, done and to do.
- **Pause for a while:** a pause can carry its end (Unix seconds), kept in the config with the
  pause. The daemon holds the pause and its one timer: at the end every account and folder
  syncs again (also one still connecting, and after a restart), as before the pause (unlike
  `hbsync resume`, what the identity refused isn't asked again); the accounts and folders hold
  it without a timer of their own.
- **Recently synced:** each upload, download, move and delete, with its path, size and time;
  more than 10 of one kind in one folder in one round of a sync (up to 20,000 items) become
  one entry for the folder. The newest 500 are kept in the folder's state DB (table `synced`;
  up to 50 more while a round runs, and after one whose entries stayed as they were), so the
  list survives a restart. While a round runs, what it has done is on the list each by
  itself, the round's newest 50, above what the list held before: written every two seconds
  at most, and not in a round's first two (about 11 kB to the state DB each time, measured;
  a sync over sooner writes the list once, at its end, as before), and `synced_added` moves
  with it. At the round's end its entries are put in their place, taken together as above. A
  round that fails leaves the single ones. A write of the list that fails is logged and
  fails no sync, unless it shows the state DB is damaged (then the account sets the file
  aside, as after any write that shows it). The tray asks for the list each time
  `synced_added` moves in a status it is sent, so once a second at most (the daemon's pace
  of telling a watcher while a folder syncs; the two seconds bound a round's own writes as it
  goes, not the one at its end, nor several folders'): one request on the daemon's socket
  and a read of each folder's newest entries (measured as a whole `hbsync recent`, the
  program's start included: under 16 ms).

- **Recently deleted:** the account's removed nodes (node schema, "Recently deleted"), kept in
  its state DB (table `removed`), listed newest first with their path and the folder each comes
  back to. Restore and Empty are the account's: run on its Recently deleted thread when asked
  (once connected), in turn with the purge. A restore the identity answers "not there" for
  (its first word on it, sync semantics §8b) is noted as such ("Restoring from Recently
  deleted: Homebase says one item isn't there; asking again in a minute") and run once more a
  minute on, with what of it is still there (while the daemon runs; one a second restore
  meets too joins it); what it then finds deleted for good, or another path found so meanwhile,
  is noted ("… was deleted for good meanwhile and can't come back"). Rows a restore leaves in
  Recently deleted with no error (a name taken where they go, a folder that didn't come back)
  get one note naming the first five ("… stayed there (…): try again, or rename what holds the
  name"); one the drive had changed meanwhile (another device's restore, likely) isn't named.
  Empty takes what the user was shown: the items named, each with what was in it when it was
  listed (a `deleted` or `find_deleted` answer carries its listing: a removal recorded in it
  since stays), or everything removed until the newest one listed, and the device's own removals shown "just now" (their time still open: not back
  from the server yet) by name. Once a day (the time is kept in the state DB) the account deletes for good what
  was removed more than
  30 days ago (a folder's delete as a whole, never a live node: a removed folder
  still holding one stays, restorable). Nothing is kept on the computers: Recently deleted on
  the drive is the only copy of what was deleted (a `.hbsync/trash` an older version left is
  no longer touched: the user deletes it by hand). What goes, and how: node schema, "The purge".

  Emptying and the purge run in the background (the CLI and the tray say so when asked) and
  delete in batches (250 files a request, a quarter of what Homebase takes, so a stop waits
  less), two at once, each batch written as it is answered: Recently deleted shrinks as it goes, and
  a crash or a kill loses nothing done (a SQLite commit a batch). The log says when one starts (how many items) and ends (how many
  went, or how far it got when it stopped); the account's status carries `emptying` while it
  runs, which `hbsync status` and the tray's menu show. Once the account ends (`hbsync stop`,
  Quit, SIGTERM, its last folder removed), it stops after the batches in flight, their answers
  written, and runs no later pass (what is in a folder goes before it): what it didn't reach
  stays in Recently deleted, for the next emptying or purge. An emptying asked but not started
  by then doesn't start; a purge stopped so isn't recorded as done, and runs again at the next
  start. On a Homebase that answers slowly (about 70 s for 1,000 files, so about 18 s for a
  batch), a daemon's stop doesn't wait for the batches in flight past its 15 s (Stopping,
  above): what such a batch deleted stays in Recently deleted here until the next emptying or
  purge finds it not there, confirmed by its header a minute on (sync semantics §8b). Two
  batches of a pass go at once (`FOR_GOOD_AT_ONCE`: two requests on the server, so its storage
  work overlaps, inferred: not shown on a local server on SQLite, where they take as long as one
  after the other), and a pass starts once the one before is answered.

### States

`starting` (catching up: the folder's walk or journal, and the drive's feed), `syncing` (start-up's
first sync too, once it has files to move: a first upload takes hours), `idle`, `paused`, `offline` (can't
reach the identity), `failing` (another failure, or the folder gone), `denied` (the identity
refused this device: log in again, `hbsync setup`; `lacks_key` when the drive is private and
this login holds no key that opens it), `waiting` (what another identity shares, below),
`stopped`. A `paused` folder the identity refuses
meanwhile has `refused_paused`. The status line of a `denied` folder (the tray's, `hbsync
status`'s) says what to do: "Not syncing: log in again to get your private drive's key"
(`lacks_key`), else "Not syncing: log in again to authorize this computer"; a paused one says
"Paused · log in again to …". The tray shows either with its warning dot, Log in again… and
the notification (a paused one keeps Resume syncing).

What another identity shares is `waiting` where this computer's login isn't what stands in
the way, `error` saying who is waited for and for what (the status line is those words,
with a capital):
- its sharer put it off: a device of theirs opens the share to this identity when next online,
  or they haven't reviewed the connection (asked again after 15 minutes);
- this identity isn't connected to them (its own server says so; asked again after an hour:
  connecting is people's doing, and no token is asked of theirs for it);
- their server refuses the token it gave (the connection ended there, say): "Access denied:
  refused by their server…"; a new token is asked for as "How a share is opened" says, and
  the share is looked at again hourly;
- the app lacks the owner's approval to read what others share (`needs_approval`: an install
  from before it asked for that): "Access denied: your Homebase cloud hasn't given Filesync
  the permission…"; looked at again hourly, and at Sync now. **The approval is asked for**
  by `hbsync approve` and the tray's Approve reading shared files…, offered while a share
  waits for it. The account's status says so (`needs_approval`), whichever share met it:
  one that can't be opened (it has no folder in the status) or one that is synced. The
  tray shows the warning dot, and a line saying why where no share's line does. Both ask
  through one function (`setup::approve`): the owner's app-update page for the permissions
  the app lacks, of the two it asks for (`/owner/appupdate?p=305,210`: to read what others
  share, and to change what they share for editing; `p=210` alone for an install that reads
  already, which `hbsync approve` asks for though nothing waits: its shares are read-only
  until then), and says what was given in those words ("… may now change what others share
  with you for editing on anna.example.com."), or what a no leaves as it is ("… wasn't
  given the permission to change what others share with you for editing. What others
  share with you stays read-only."). The page comes back to this computer as the page
  that gives the drive back does (`--paste` and `--browser` as `hbsync login`; in the tray,
  the page that follows along, which can start over); given, Sync now tries what waited at
  once (a daemon that isn't running reads the permission as it starts). Where the app may
  already (approved in the owner console since: one read of the login's context says),
  nothing is asked and only the sync is: the page would add the permission a second time.
  Where this computer's login is what is refused, it says to log in again first. While
  the account is paused nothing is asked of the identity, so what waited is tried, and the
  status stops saying the approval is wanted, once it syncs again.

The first two are the remote's `RemoteError::Waiting` (the engine's `Stopped::Waiting`): no
failure, and not a busy server (`Later`, which shows `offline` for a share as for the
account). Someone waited for is the newest word, shown before a refusal kept from earlier.
While a share is put off (waiting, or its sharer's server busy), nothing reads its drive on
the timer either (`Drive::put_off`): the same answer would come, a request or two each
time. Its folder's sync asks when the wait is over, and Sync now, waking and coming back
online at once.

Logging in again lifts none of them, so nothing says to: no `refused_paused` while paused,
no Log in again… in the tray, no notification for the folder. Waiting for a sharer says
nothing of this computer's own files: the tray's icon and status line stay the main
folder's, and the menu names each share that waits; one that needs the owner's approval
shows the warning dot, and its line is the status line. `hbsync status` lists it with the
same line. Its login refused (the credentials, the drive's key) shows `denied`, as the
account's own folders do. A share that can't be opened yet has no folder in the status:
the account's note says why, once, in the same words (the tray tells a new note).

A
request of Recently deleted (a restore, emptying, the purge) the identity refused says the
same in its note.

## Control socket

One request line, one reply line (JSON), then the connection closes; but `watch`, answered with
the status now and again each time it changes (at most once a second while a folder syncs: its
progress changes without telling), on the open connection until either side closes it (what
the tray shows). Requests carry the protocol version (now 13); a daemon refuses another one
with the reason (after an update: restart it). The
wire types are `hbsync-app/src/protocol.rs`. A control goes to the daemon (every folder), to an
account (its Recently deleted) or to one folder (its held deletes):

```json
{"protocol":13,"ask":"status"}
{"protocol":13,"ask":"watch"}                                        // a status line now, then one per change
{"protocol":13,"ask":"stop"}                                         // taken whatever the protocol
{"protocol":13,"ask":{"control":{"daemon":"sync_now"}}}            // resume
{"protocol":13,"ask":{"control":{"daemon":{"pause":{"until":1800000000}}}}}   // "until":null: until resumed
{"protocol":13,"ask":{"control":{"folder":{"path":"/home/anna/Homebase","control":{"confirm_deletes":{"token":"<held_deletes.token>"}}}}}}
{"protocol":13,"ask":{"control":{"folder":{"path":"/home/anna/Homebase","control":{"put_back":{"token":"<held_deletes.token>"}}}}}}
{"protocol":13,"ask":{"control":{"folder":{"path":"/home/anna/Homebase","control":"make_shares"}}}}  // the folder of shares, gone, made again
{"protocol":13,"ask":{"control":{"folder":{"path":"/home/anna/Homebase","control":{"take_shares":{"name":"Theirs"}}}}}}  // that folder at its top is it
{"protocol":13,"ask":{"control":{"account":{"identity":"anna.example.com","control":{"restore":{"nodes":["<node id>"]}}}}}}
{"protocol":13,"ask":{"control":{"account":{"identity":"anna.example.com","control":{"empty_deleted":{"nodes":["<node id>"],"db":"<db id>","seq":4711}}}}}}  // the items as listed
{"protocol":13,"ask":{"control":{"account":{"identity":"anna.example.com","control":{"empty_listed":{"db":"<db id>","seq":4711}}}}}}  // all it held when listed
{"protocol":13,"ask":{"recent":{"limit":10}}}
{"protocol":13,"ask":{"deleted":{"limit":100}}}                    // the newest 100 deletes
{"protocol":13,"ask":{"find_deleted":{"items":["Photos/2024","<node id>"]}}}
{"protocol":13,"ask":{"add_folder":{"root":{"identity":"anna.example.com","folder":"/home/anna/Homebase"}}}}  // a [[roots]] entry (role, or desktop); a Desktop also takes "name"
{"protocol":13,"ask":{"remove_folder":{"path":"/home/anna/Homebase"}}}
{"protocol":13,"ask":{"start_over":{"identity":"anna.example.com"}}}  // new credentials
```

A request of another protocol is refused (`this daemon speaks protocol N, …`), except `stop`,
which every daemon takes whatever protocol it speaks: an update stops the daemon of the build
before it. `start_over` has an account stop its folders and start again with its credentials
read anew (`hbsync setup` after logging in again).

`add_folder` sets the folder up in its account's state DB (its marker written; kept as it was if
it is already), adds it to the config and starts syncing it, in its account (a new one for an
identity not synced yet), without a restart: `hbsync setup` checks what the user wants first.
`remove_folder` stops syncing it and takes it off the config; its files and state stay.

Replies:
- `{"status":{"version":…,"accounts":[…],"folders":[…]}}`. An account has its `identity`, the
  notification connection (`hints`), a `credentials_warning`, its own notes (`recent`, with
  `notes_added`, as a folder's), and `emptying` while Recently deleted is being deleted for
  good (`done` of `total` items, `purge` when it is the daily purge; left out otherwise). A folder has its `identity`,
  `path`, `kind` (`"main"`, `{"role":"documents"}`, or this computer's Desktop,
  `{"desktop":"<uuid>"}`), `sharer` where it holds what another identity shares with the
  account (that identity; left out otherwise: such a folder is read-only, sync semantics
  §13, and never the main folder, whatever its `kind`), `state`, `progress` (while `syncing`,
  once the sync has a plan: each file and its bytes once, however many rounds plan it, its
  bytes as the last plan saw them, and those of an upload that broke off taken back; its
  totals grow as each batch of up to 20,000 items is planned, and a sync that goes on where
  the last one was cut short, by its round limit, a pause or a failure, keeps that one's
  counts), `paused_until`, `held_deletes`, and `notes_added` and `synced_added`, which tell
  a client that there is something new: `notes_added` counts the notes, `synced_added` moves
  whenever the recently synced list changes (while a sync runs too; it counts nothing). The
  main folder of an account other identities share with
  has `shares`, where its folder of shares is: `{"at":{"name":"Shared"}}`, `"gone"` (on
  record and not at its top: shares are off), or `{"unmade":{"why":"…"}}` (it couldn't be
  made, tried again); left out for an account nothing is shared with.
- `{"recent":[…]}` (each entry with its `folder`, and `main` when that is the main folder),
  newest first.
- `{"deleted":{"items":[…],"accounts":[…]}}`: the newest `limit` deletes, newest first, each an
  item deleted on its own with its account's `identity`, its `place` (where it was, as people
  name it and `hbsync restore` takes it: the folder's path before its path in another folder
  than the main one, `(on the drive) ` before it in a part of the drive no folder here syncs;
  left out in the main folder, where it is its `path`), `along`, how many items are in it:
  all of Recently deleted below it, through removed folders, what was deleted with it (which
  restoring it restores) and what was deleted from it before (listed on its own too), which
  emptying it takes with it (not those items: a deleted folder of thousands of files is one
  entry), and `stays` (left out when false) when emptying leaves it: it holds a live node, and
  only what else is in it goes (clients say so, never "deleting" alone); and, for
  each account holding anything, its `deletes`, its `items` (what emptying all of it deletes
  for good: removed nodes only, the deletes and what was deleted with them, but a folder holding a
  live node or a removal that stays: 0 when nothing can be emptied yet, which clients say
  instead of offering to empty), its `stays` (the items deleted on their own that emptying
  leaves: they hold a live node), and what the listing saw:
  `db`, the account's state DB (a random id made with it, so one made again is another), and
  `seq`, the counter of this device's order of recording removals (each version of a node
  removed gets the next when first recorded; recorded again, its server time confirmed, it keeps
  it; another version, after a restore or an edit, gets a new one). `empty_listed` with them
  deletes for good exactly the removals recorded up to `seq`, an open one too: nothing recorded
  since, whatever its server time, and nothing live; a listed folder holding either stays,
  emptied of what was listed in it. A listing of another DB, or a `seq` the account never gave,
  is refused in the reply (and again by the drive as it empties).
- `{"found":[…]}`: for `find_deleted`, the items named (a node id, or the place `hbsync deleted`
  shows: a delete there before an item deleted with one, then the newest; a name shaped like a node id that isn't one is tried as a place),
  deleted on their own or along with a folder; refused naming the first one that isn't there.
  Restore and empty pick through it, so no client reads Recently deleted whole.
- `"done"`, `{"refused":"why"}`.

Only the user can connect:

- Unix: `hbsyncd.sock` in a 0700 folder. A path too long for a socket address (over 100 bytes,
  a deep `HBSYNC_HOME`) moves to `<temp>/hbsync-<hash of the folder>/`, which both sides check
  is a 0700 folder of this user.
- Windows: the named pipe `hbsync-<token>`, with a protected DACL granting only its owner and
  SYSTEM. The token is random, kept in `<state>/hbsyncd.pipe`, so another user can't squat the
  name. Named pipes have no read timeout.

## The tray app

`homebase-filesync` (the tray) is what people see, and what starts at logon when it is installed beside the
command line. It keeps the daemon running while a folder is set up (starting it when it
doesn't answer, at most every 30 s after a failed start, and once more when the daemon runs
another version), unless syncing was stopped on purpose. One tray per user (`homebase-filesync.lock`).
It watches the daemon's status (`watch` on the control socket: sent when it changes, read on a
thread of its own), asks once more after an action, shows the status again once a minute (the
menu's relative times; and looks whether its program was replaced on disk), and while the daemon
isn't running looks every second (every ten while nothing is set up or syncing is stopped).

**Starting and stopping.** *Quit Homebase Drive* asks, as a submenu, whether to **keep
syncing in the background** (the daemon goes on without the tray) or **stop syncing too**; with
nothing running (not set up, stopped, failing to start) it just quits. Stopping syncing (that
choice, or `hbsync stop`) leaves a mark, `<state>/stopped`, before it asks the daemon to stop
(a request that doesn't reach it takes the mark off again). Starting it on purpose ends the
stop (`hbsync start`, *Start syncing*, `setup`: `control::start` takes the mark off, and
starts the daemon unless it runs);
a daemon started otherwise while the mark is there (by the service manager at logon) ends at
once, as with nothing to sync. While stopped, the tray shows *Syncing stopped* (the grey dot)
with **Start syncing**, and looks once a minute (`hbsync start` shows within a minute). A tray
started while syncing is stopped says so once, in a notification: that is its question whether
to start. It asks nothing otherwise, as nothing was stopped on purpose:
- at login, the tray starts the daemon as before (it isn't running yet then);
- after an update, or a crash, the daemon was stopped without the mark, and is started again;
- a tray restarting into its update (by itself, or *Restart Homebase Drive to finish the
  update*; `--restarted`) leaves the daemon as it was and doesn't tell a stop again.
- on Windows, the package's background update closes the tray and the daemon; each asked Windows
  to start it again after an update (`install::restart_after_update`), the tray with
  `--restarted`: it starts the daemon as after a crash, and doesn't tell a stop again. Quitting
  the tray takes its request back.

A stop is this computer's, for this user (the mark is in the local state folder): other
computers, and another user's Filesync on this one, keep syncing. It lasts until syncing is
started again, also across logins, as *Pause until I resume* does: starting at login starts the
tray, which then shows that syncing is stopped.

A quit runs on the thread that starts the daemon (the watcher's): after a start in flight (at
most its 15 s; after an update, the restart of a daemon of another version, its stop included),
and with none after it. The daemon that start brings up is the one stopped, or left running. Before, a quit could find
no daemon to stop yet and leave the one just started running, or watch the tray start the
daemon again as the stopped one went (the stop then gave up after a minute, "still finishing a
transfer"). On Linux a daemon left running moves out of the tray's autostart service into a
scope of its own (`unit::outlive_service`): systemd before 250 stops a service, and all in it,
when its main process ends.

How the tray asks is its menu, not a dialog: it has no window, and a native message box on
Linux (rfd's, without GTK) needs `zenity`, which KDE doesn't install.

- **Linux:** a StatusNotifierItem over D-Bus (pure Rust, no GTK), as KDE, Xfce, Cinnamon and
  most panels show them; GNOME needs the AppIndicator extension. Windows and macOS: tao's event
  loop on the main thread; on macOS a menu bar item without a Dock icon, the cloud as a
  template image.
- **Icon:** the Filesync cloud on the Homebase tile, its dot in the state's colour: green up to
  date, cyan syncing, grey paused or offline or not set up, magenta when something needs the
  user (a failure, held deletes, a refused login). On macOS the cloud in one colour; a problem
  shows the tile with its magenta dot. The files: `crates/hbsync-tray/assets/README.md`.
- **Menu:** version, identity, a status line (of the folder that most needs the user; of what another identity shares, with its sharer's name before it, unless it waits and says for whom itself; with progress while syncing, the first sync after
  starting included), how far emptying Recently deleted (or the daily purge) has got while it
  runs ("Emptying Recently deleted: 3,000 of 22,367"), Open Homebase folder, Browse files online (chat's web app on the
  identity, opened on its Filesync mini-app: `https://<identity>/apps/chat/#filesync`),
  Recently synced (the last 10; clicking one shows it
  in the file manager), Problems (the main folder's notes, its account's and those of what others share with it, newest first: what moved out of a read-only folder is among them), a line when shares are off (their folder gone or not made; setting one up again is the command line's, `hbsync shared-folder`), Review N deletions…, Recently deleted…, Set up this computer…, Log
  in again… (refused), Pause syncing (1 h, 8 h, 24 h, until resumed) or Resume, Sync now, Start
  at login, Open logs, Log out, Quit (keep syncing in the background, or stop syncing too).
  Syncing stopped: Start syncing, Open Homebase folder, Start at login, Open logs, Quit.
- **Pages:** logging in (the Homebase address, the folder, `~/Homebase` unless chosen with the
  OS's picker, merging a folder with files only when ticked; while the picker is open the page
  says a window opened, and on Windows, where the tray can't take the foreground from the
  browser, a hidden topmost window owns the picker to keep it in front), reviewing held deletes and
  Recently deleted (the topmost items: path, size, date, how many items their restore brings
  back, Restore; Empty now, after a confirmation), and the folders (each role where this
  computer keeps it, how many files and bytes it holds, counted for 2 s at most; Sync, or why
  it can't be: another app syncs it, a synced folder holds it; Stop syncing; Downloads marked
  not recommended; on macOS the folder is read once on Sync, so the system asks for access
  while the user is there; the Desktop likewise: synced here before (the account's DB has a
  Desktop at its path), it syncs with its folder again; else a new folder in Desktops named as
  typed (the computer's name to start with), or one of the folders there to join, meant for
  this computer's from before, which keeps its name; synced, its folder's name on the drive is
  shown and renamed from the page as `hbsync add desktop --name` renames it, a rename made
  elsewhere included; just added, its folder not on the drive yet, the name its first sync
  gives it is shown, and with none known the page says the name shows once it has synced. The page reads the account's DB read-only for this, with or without the
  daemon, and nothing in the Desktop before Sync) are
  pages the tray serves on `127.0.0.1`, on a random port, under a random path, and opens in the
  browser; the identity's approval returns there.
- **Notifications:** a new problem note, deletions to review (held deletes), a refused login
  (once per folder and reason until it syncs again, also when the tray starts with it
  refused; again when the reason changes, the private drive's key or the login; in the status
  line's words, the private drive's key named when it is what's missing); each kind
  at most once a minute. Sync now that the daemon refuses shows its reply ("Trying again to
  connect to <identity>…" while the account waits to connect).
- **The folder:** the tray gives the main folder (not a role folder: it is the user's own) the
  Filesync icon (`desktop.ini` on Windows, Finder's custom
  icon on macOS, `.directory` and GIO metadata on Linux) and a shortcut (GTK bookmarks and
  KDE places on Linux; on macOS the end of Finder's favourites in the sidebar, through Launch
  Services' shared file list, which Apple deprecated without a replacement: there is no other
  interface to the sidebar, and it works outside the sandbox only; Windows: below). The shortcut once per
  folder, so one the user removed stays removed (on macOS a note of its own,
  `finder-sidebar-<hash of the folder's path>`, so a folder decorated before it reached macOS
  gets it too, once; it says whether Drive put the folder there, and unlinking takes out only
  one it put there, not one the user had); the icon again when a new version brings
  another (the note `folder-decorated` holds the folder and a hash of its icon; an icon that
  failed is tried again at the next start). On Windows and Linux the icon is a file in the state
  folder named after its content (`homebase-<hash>.ico`, `.png`), so file managers that cache
  icons by path show a new one; Explorer is told the folder changed. Unlinking
  (also the tray's Log out, which unlinks) takes them off again; `hbsync logout` keeps them.
- **The folder of shares** in it (what other identities share, sync semantics §13) gets an
  icon of its own while it is there: the Filesync cloud with a second, smaller dot (another
  identity's beside yours; `shares-<hash>.ico`, `.png` in the state folder). The icon alone,
  the same way, and no shortcut: its place is in the main folder. Only that folder, not each
  sharer's folder in it; only the folder on the main folder's record as the icon is given
  (never another folder that took its name, nor what a link of its name leads to). Given
  once, again when a new version brings another, and again when the folder has none (the
  user removed the folder and it was made anew: the note says done, the file that carries
  the icon isn't in it). The tray looks when the daemon's status tells of the folder of
  shares at another place than before (at its start; renamed; gone and back): it gets the
  icon under its new name, and what is left by the path it left is forgotten once it isn't
  the folder of shares there (its note; on Linux the GIO metadata, which is kept by the path
  and would show on whatever folder comes there next, as the drive's own folder of that name
  where the folder of shares gave way to it). Best effort (**[inferred]**, GNOME not at hand
  to check): GIO is thought to clear nothing while no folder is at the path, so a folder of
  shares renamed by the user leaves its icon for a folder made under the old name later,
  in GNOME's Files only. Unlinking takes it off with the main folder's.
- **Explorer's navigation pane (Windows):** at every start the tray puts "Homebase" at the top
  of the pane, as OneDrive's and Dropbox's are, as a plain shell folder: a class in the user's
  `Software\Classes\CLSID`, and in `Wow6432Node\CLSID` for 32-bit programs' dialogs (an
  instance of the shell's folder class, `TargetFolderPath` the folder, the Filesync icon,
  pinned to the pane and hidden from the desktop) and its entry in
  `Explorer\Desktop\NameSpace` (`hbsync_platform::nav_pane`). Its class id is a GUID made
  from the folder, so each folder has its own, and a folder set up again with another
  identity (its state lost, never unlinked) takes its entry over rather than getting a
  second one. Not a Cloud Files sync root, which versions up to 0.51 registered:
  inside a root Explorer shows a status on every item, and these ordinary files all showed
  "Sync pending" for good (filesync #573). Our roots are unregistered, all of this user's
  (every folder's and every private instance's), by the tray once its entry is there (read
  back after `reg.exe`, whose exit code alone proves nothing), and that noted in the state
  folder (`sync-roots-retired`, `sync-roots-retired-msix` for the MSIX's tray, as the zip's
  may not see the roots the package registered), so it is done once: a folder whose entry
  can't be written keeps its root, and its place in the pane (where another instance's was
  written, that one retires it all the same). Unlinking leaves them to the tray: `hbsync
  unlink` runs outside the package. Not again: a version up to 0.51 installed afterwards
  registers its root anew, and it stays after updating back (the note is there).
  - It is written by `reg.exe import` of a `.reg` file in the state folder (a name of its
    own per import, as a start's and an unlinking's may run at once; removed after),
    run outside the MSIX package: the tray starts `cmd.exe` with the desktop app policy that
    lets what it starts break away, and `cmd.exe` starts `reg.exe`. What the package writes
    under `HKCU` itself, `Software\Classes` too, goes to its private hive, where Explorer
    doesn't look (**[verified]** on Windows 11, #573). Cost: one `cmd.exe` and one
    `reg.exe` when the entry is written or removed; none at a start that finds it as it
    should be (three registry reads), nor at unlinking where it isn't there (two); three more
    after a write, to read it back.
  - A Quick access pin (older versions made one) comes off once the entry is written.
    Where it can't be written, the folder is pinned to Quick access instead, the first time.
  - Unlinking removes it (a `.reg` file that deletes the class, the entry and the desktop
    value). Uninstalling without unlinking leaves it, for the MSIX too (its uninstall runs
    nothing of ours, and the keys are outside the package): it still opens the folder, which
    stays too, and names nothing of the package's. A folder moved by hand leaves its old
    entry, opening nothing, till the folder is unlinked at the old place or the user
    removes it.

## Autostart

What starts at logon is the tray when `homebase-filesync` is installed with the command line (beside it; in a Mac app the tray is in `Contents/MacOS` and `hbsyncd` and `hbsync` in `Contents/Helpers`, `hbsync_app::install`) (it starts the
daemon), else the daemon:

| | how | restarts |
|---|---|---|
| macOS | launchd agent `~/Library/LaunchAgents/id.homebase.filesync.plist` (the tray's: `id.homebase.filesync.tray.plist`), `launchctl bootstrap gui/<uid>` | after a crash (`KeepAlive`/`SuccessfulExit` = false) |
| Linux | the daemon: systemd user unit `~/.config/systemd/user/hbsync.service`, enabled; the tray: `~/.config/autostart/id.homebase.filesync.desktop` (a GUI needs the session) | the unit: `Restart=on-failure` |
| Windows | `HKCU\Software\Microsoft\Windows\CurrentVersion\Run`, value `Homebase Filesync` | no |
| Windows, MSIX package | the package's startup task `HomebaseFilesync.StartupTask` (Conveyor's `start-on-login`); the user can also turn it off in Task Manager | no |

Windows uses the `Run` key rather than a logon task: creating an `ONLOGON` task needs an
administrator **[inferred, not tried]**. `hbsyncd.exe` has no console window.
A stop takes 15 s at most, and a write in progress (Stopping, above): within launchd's default
of 20 s before it kills a job, and systemd's 90 s (`DefaultTimeoutStopSec`). The daemon's
launchd agent still sets `ExitTimeOut` to 60 s, room for a long write (a kill then is as a
crash). The tray's agent needs none: the tray quits at once, and the daemon it starts runs in
its own process group (so the daemon's agent is only there without the tray, as with the
command line alone).
`HBSYNC_HOME`, `HBSYNC_CREDENTIALS`, `XDG_CONFIG_HOME` and `XDG_STATE_HOME` are passed on in
the plist and the unit (not on Windows), so the daemon uses the same files as the command line
that set it up. The unit goes where the user's systemd looks by default, whatever the shell's
`XDG_CONFIG_HOME`. An install the service manager refuses leaves no file behind.

How it was installed (`hbsync_app::install`) changes three things: an MSIX package uses its
startup task (the `Run` key would be virtualized there, and the package's folder changes with
each version) and names its notifications by its AppUserModelID; a Mac app run from its disk
image or App Translocation doesn't turn on starting at logon (the path wouldn't last) and says
to move it to Applications; under a Linux package (`/usr`) the tray writes no launcher of its
own. On Linux a tray whose program was replaced on disk (`apt upgrade`, `cargo install`)
offers "Restart Homebase Drive to finish the update", which runs the new program in the old
one's place when picked (`exec`; the instance lock's file closes with it; not while a login
waits), and that one restarts a daemon of another build. A package's tray (`/usr`: the
daemon's program is replaced with it) also does so by itself (`model::restarts_itself`): once
the update has had a minute to settle, while the daemon is at rest as its last status tells
(no folder catching up, syncing or paused, as a pause is told while its transfers still
finish; no emptying of Recently deleted: the new tray's restart of the daemon ends what is
under way), the daemon answers and isn't being started, no login waits for the browser, no
notification is on its way, and the tray wasn't used in the last ten minutes (a pick in its
menu, one of its pages asked for: a restart ends the server the pages' forms post to and what
a pick started). A tray restarted so doesn't tell a stop again, and tells a folder refused
then once more (as any tray that starts). With no tray running, the daemon runs the old program until it is
started again (#553). A package's programs are started by their links in `/usr/bin`, which
last across package versions.

On Linux the tray also lists itself among the desktop's applications each time it starts
(unless `HBSYNC_HOME` is set): the same entry in `~/.local/share/applications/` and its icon in
`~/.local/share/icons/hicolor/256x256/apps/homebase-filesync.png`, rewritten only when they
changed; an autostart entry is brought up to date with it. Started from there or at logon, the
session gives it a systemd unit of its own (System Monitor shows Homebase Drive, the daemon
below it). Started from a terminal on a desktop, the tray, and the daemon a terminal starts
(`hbsync setup`, `start`), move into a scope of the app's as the desktop's launchers do: the
user's service manager makes `app-id.homebase.filesync-<random>.scope` for the running process
(`StartTransientUnit` over D-Bus). The app is then listed as itself, not as the terminal. A
tray started that way still ends with its terminal (`setsid` keeps it). Not away from a desktop
(`XDG_SESSION_TYPE` neither `wayland` nor `x11`: over SSH a scope would end with the user's
service manager at logout), nor with `HBSYNC_HOME` set; a move that fails leaves the process
where it was. The launcher stays after Log out, as
the way to log in again. Elsewhere the installer will do this (not built yet).

What starts at logon is the tray where it is installed (it starts the daemon), else the daemon
(`autostart::logon_program`). On Linux the tray only when autostart is turned on from a
graphical session (`XDG_SESSION_TYPE` `wayland` or `x11`): the packages install the tray on a
server too, where nobody logs in to a desktop and nothing reads its entry, so from a terminal
without one (SSH) the daemon's systemd unit is installed instead. A user's units start when
the user first logs in, over SSH too, not with the computer, unless lingering is on for the
user: setup and `hbsync autostart on` say so where it is off (`loginctl enable-linger` turns it
on; they don't, it is the system's setting for all the user's services). Turning autostart on
from the tray later replaces the unit with the tray's entry.

`hbsync setup` turns autostart on, `logout` and `unlink` turn it off, `hbsync autostart on|off`
by hand. With the daemon starting at logon, `hbsync start` goes through launchd or systemd so
that they supervise it. With `HBSYNC_HOME` set, only `hbsync autostart` touches the user's logon entry.

## Command line

| | |
|---|---|
| `hbsync setup <identity> [--folder P] [--existing] [--browser CMD] [--paste] [--no-start] [--no-autostart]` | authorizes this computer (the owner approves in the browser; from a browser on another computer with `--paste`, see below) unless it already is and the identity still accepts it (credentials it refuses are authorized again once; a login just made, or the new one, without the private drive's key fails saying so), saving the credentials at once, prepares the folder (default: the identity's main folder already set up, wherever it is, so logging in again needs no `--folder`; else `~/Homebase`; it must be new, empty, already this identity's, or `--existing` to merge its files with the drive), turns autostart on, and has the daemon add the folder (starting it when it isn't running; restarting it when it logged in again, so the new credentials are used). When the app is registered but its drive is gone (deleted in the owner app), the owner is asked in the browser to give it back, only on a computer that never synced with the identity |
| `hbsync add <role> [--identity I] [--folder P]` | syncs one of the user's own folders (`documents`, `pictures`, `music`, `videos`, `downloads`) where the OS keeps it (Windows Known Folders, macOS home folders, XDG `user-dirs.dirs`), or at `--folder`, with the drive's role folder: joined if another device syncs it (identical files adopted), back from Recently deleted, or made. Refused where `setup` refuses a folder, inside or around another synced folder, when one of that role is synced already, and when OneDrive or iCloud syncs the folder. Without a running daemon it is set up for the next start |
| `hbsync add desktop [--identity I] [--folder P] [--name N]` | syncs this computer's Desktop (where the OS keeps it, or at `--folder`) with a folder of its own in Desktops on the drive (sync semantics §12), named `N` there (default: the device name, made one the drive takes, else `Computer`; a name the drive won't take is refused); every other computer shows it in its main folder's `Desktops`. A Desktop synced here before (its marker known to the account's DB) keeps its folder on the drive. Refused as `add <role>` is, and when a Desktop is synced already at another folder. For the Desktop synced already (without `--folder`), `--name` renames its folder on the drive where it is, also back over a rename made elsewhere: a running daemon gives it the new name at once, by a sync of that folder; without `--name` it keeps the name it has. Its kind is kept with it in the config (`desktop = "<uuid>"`) and in the account's DB; its name in the account's DB alone |
| `hbsync remove <role>`, `remove desktop` `[--identity I]` | stops syncing that role folder or the Desktop; its files and state stay (the Desktop's folder on the drive too), so adding it again resumes |
| `hbsync status [--json]` | what the daemon does; exit status 3 when it isn't running |
| `hbsync status --counts [--json]` | each folder's files and folders counted here, in sync and in the Homebase cloud, and whether they match ("Counts", below); exit status 0 only when every folder's does |
| `hbsync sync`, `pause [--for 1h]`, `resume` | a pause with `--for` ends by itself |
| `hbsync recent [-n N]` | what was synced lately, newest first |
| `hbsync confirm-deletes [--yes]` | shows the deletions to review (held deletes) and lets them through |
| `hbsync put-back [--yes]` | shows the deletions to review and puts them back (sync semantics §7) |
| `hbsync shared-folder [--make [<Homebase folder>] \| --take <folder>] [--yes]` | shows the folder what others share is synced into; where it is gone (shares are off), `--make` makes a new one and `--take` names the folder at the top of the Homebase folder that is it (what was synced of that folder leaves the Homebase cloud, and stays on this computer; asked first, unless `--yes`). With more than one identity whose folder is gone, the Homebase folder is given: to `--make`, or as the path of the folder to take |
| `hbsync start`, `stop` | `stop` stops syncing on this computer until `start` (or the tray's Start syncing), also across logins: neither the tray nor the service manager starts the daemon meanwhile |
| `hbsync autostart [on\|off]` | |
| `hbsync login [IDENTITY] [--browser CMD] [--paste]` | signs this computer in again in the browser (also the tray's Log in again, for a login from before private drives); the daemon's account starts over with the new login; the folders, the drive and autostart stay as they are; the old login isn't revoked |
| `hbsync approve [IDENTITY] [--browser CMD] [--paste]` | asks the owner, in the browser, to let Filesync read what others share with them (also the tray's Approve reading shared files…): for an install from before the app asked for that; nothing is asked where it may already; then Sync now, so what waited for it syncs |
| `hbsync logout` | stops the daemon, forgets the credentials (and the sharers' tokens sealed under them), autostart off; the folder stays |
| `hbsync unlink` | stops the daemon, removes the folder from the config, autostart off; its files, `.hbsync` and the account's DB stay, so setting it up again resumes |
| `hbsync deleted [-n N]` | Recently deleted, newest first, with node ids |
| `hbsync restore <path or node id>…` | restores removed items (a folder with what was deleted with it) |
| `hbsync empty-deleted [<path or node id>…] [--yes]` | deletes everything in Recently deleted for good, or the items named as it shows them (nothing removed in them since), after asking |
| `hbsync log` | the log folder (a daily file, a week kept) |

**Counts** (`hbsync status --counts`). A check that what is on this computer is what is in
the Homebase cloud, by counting, for each folder the daemon syncs:

- **on this computer**: the folder as it is now, walked once by the command itself with the
  rules its runner syncs it with (the built-in junk list, `.hbsync/ignore`, the folder of
  shares left out): one listing per folder, no file opened. What the rules leave out is
  said beside it ("not counted here"), a folder with what is in it as one; so is what
  can't sync (links, special files, names the drive doesn't take) and folders that couldn't
  be listed;
- **in your Homebase cloud** (**shared by** the sharer, for what another identity shares):
  what is live in the folder's part of the drive (sync semantics §12: the main folder's is
  the drive without the role folders and this computer's own Desktop; §13: of another
  identity's drive, what lies in a folder that isn't shared is at the top) in the client's
  own copy of the drive, as the feed last brought it. Nothing is asked of the server. What
  this computer's rules leave on the drive (an item another computer synced that is ignored
  here) is counted there, so such a folder's counts differ; so is a file the client can't
  read. On the account's own drive a node whose folder is gone is in no folder's count;
- **in sync**: what both sides last agreed on.

The last two are read from the account's state DB (`base`, and the mirror) in one snapshot,
through a connection that only reads (the daemon keeps writing meanwhile), after the walk: a
folder that changes while it is counted may differ by what changed. Where the folder now
doesn't count as what is in sync does, the last scan's count (`local`) is read too, and
shown where it differs from the walk's: whether the scan has seen the change yet (its rows
are read whole for it, so it is left out while the counts agree). The last line says:

- **The counts match**: the folder here, in sync and the cloud count the same files and
  folders, and nothing waits;
- **The counts match, with N items not synced yet**: they count the same, but something
  still waits (a file changed in place, a delete to review);
- **The counts differ**, with how many items aren't synced yet, where any;
- **The counts can't be compared**: a count is missing (the ignore rules or the state DB
  couldn't be read, e.g. a daemon of the version before still runs after an update) or
  short (a folder couldn't be listed).

After the folders, each account's Recently deleted is counted (files). The exit status is 0
only when every folder's verdict is `match` (nothing waiting either), 4 otherwise, also
where no folder is synced (3 without a daemon, as `status`). `--json`
gives the same as numbers: `folders[]`, each with `what` (its part of the drive, as the
status names it), `verdict` (`match`, `waiting`, `differ`, `unknown`), `here` (`syncs`,
`ignored`, `unsyncable`, `unreadable`), `recorded` (`synced`, `cloud`, `waiting`, and
`scanned` where it was read) and `problems`; and `recently_deleted[]` (`files`: `null`
where the account's DB couldn't be read).

It costs a walk of every folder and a few counting queries, of which the cloud's reads the
mirror's rows of the folder's part (no index holds a node's kind; some hundred bytes a
node) and keeps their ids in memory meanwhile, and it writes nothing: the daemon
does nothing for it but answer its status, which tells for each folder whether names that
differ by case alone are one name there (`case_insensitive`, as its engine probed its
volume when it opened the folder: the rules go by it). A folder that hasn't opened yet, or
a daemon from before the status told it, is counted as the OS' usual volumes are. It tells
that the counts agree, not that the client's copy of the drive is the drive: only the
server can say that.

**A browser on another computer** (`--paste`; filesync #409). The owner's answer comes back
to a page on `localhost` of the computer that runs `hbsync setup`, `hbsync login` or
`hbsync approve`, where
the command waits for it. A computer set up over SSH has no browser to come back to: the
link is printed, opened on any other computer and approved there, and that browser then
goes to `http://localhost:<port>/…`, which is the other computer and doesn't load. Its
address holds the answer all the same. Pasted into the terminal it is taken as the browser's
request would be: the whole address, or from its path on. A line that isn't this trip's
answer is said (once for what was typed at one go) and waited on: another address, another
try's (a login's is told by its state), or this one with a part lost; the browser coming
back by itself still works meanwhile (an SSH port forward). So is the answer to giving the
app its drive back, told by the random part of its path.

- **When no browser is opened here:** with `--paste`; and where one opened here wouldn't be
  one the owner sees: on Linux without `DISPLAY`, `WAYLAND_DISPLAY` and `BROWSER` (X
  forwarded over SSH has a display, and its browser asks this computer's localhost), on
  macOS and Windows when used over SSH (`SSH_CONNECTION`, `SSH_TTY`). `--browser` names one
  to open whatever the case.
- **When the terminal is read for an address:** with `--paste` (from a pipe too), and where
  no browser is opened here and standard input is a terminal. Never from a terminal the
  command is in the background of (reading it would stop the job; with `--paste` the link
  comes with a line saying so), and `--paste` and `--browser` exclude each other (a browser
  in the terminal reads it itself). Where it isn't read, the link comes with a line saying
  that `--paste` has it read: a guess that goes wrong (a tmux pane from a graphical
  session, used over SSH) costs running the command again.
- The reading starts with the first link shown and goes on till the command ends: what
  was typed at a terminal before it is passed over (it comes within a moment of the start;
  a line is an answer only to a link shown before it; a pipe's lines are all taken), and a line typed ahead for the shell after the
  answer was taken is lost with it. A line is read up to 8 KiB, and from a pipe no faster
  than it is taken.

Nothing on the server changes; a code typed into the owner app instead of a pasted address
would need odin-core.

## Not yet

- several folders or identities;
- packaging, signing, auto-update;
- OS network-change notifications;
- revoking the device on the identity at logout (no endpoint known yet);
- structured per-item status and a diagnostics bundle (Observability).
