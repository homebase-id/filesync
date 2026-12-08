# Filesync drive: browsing the files on demand

Homebase Filesync (homebase-id/filesync) syncs folders on desktop computers with the user's
Homebase. A mobile browser can list and open those files without syncing them: it shows one
folder at a time and downloads a file only when it's opened. Full details:
filesync `docs/spec/node-schema-v1.md` and `docs/spec/encryption.md`. The schema doc is kept
current: read its "Changes" list before touching the mini-app. This guide is kept in filesync
(`docs/spec/file-browser.md`, moved from chat-kmp's `docs/filesync-browser.md` on 2026-10-14) and
changes in the same pull request as the schema.

## The drive
- Find it by slug: `GET /api/v2/apps/filesync/drives/filesync` (the drive type GUID
  `5da48122-e946-487a-8b9d-589642f3c91d` is provisional, so don't hard-code it).
- The app needs a read grant on the drive (write too, for uploading).

## Nodes
Every file and folder is one Homebase file:

| Field | Folder | File |
|---|---|---|
| `fileType` | `7101` | `7102` (both provisional: keep them in one constant) |
| `uniqueId` | node id | node id |
| `groupId` | parent's node id | parent's node id |
| payload | none | one, key `sync_data` |

The drive also holds sync markers (`fileType` 7103, node schema "Sync markers"): not nodes; the
browser writes them, for "Sync to my computers", and leaves them out of every listing.

- **Root id:** `2a1c0d55-8ad3-417e-a5d7-42c3d0baba0e`, the same on every drive. The root is
  never stored. An item with `groupId` = root id is at the top level.
- **Encrypted content (`appData.content`):**
  `{"v":1, "name":"Report.pdf", "mtime":1759920000123, "size":52311, "x":true, "ct":1451606400123}`.
  - `mtime` and `ct` (creation time, optional, files and folders) are in Unix milliseconds;
    `size` is the plaintext size; `x` means executable and is left out when false. Folders have
    `v`, `name` and maybe `ct`.
  - `tags` holds Finder tags, `[{"n": "Red", "c": 6}]` (`c` 1 grey … 7 orange, optional). The mini-app shows them as dots and
    chips and filters on them, and writes them back as read.
  - Ignore keys you don't know. If `v` > 1, show the item but don't change it. The computers
    read such a node as one they can't read (node schema, `v`): they keep it as it is and don't
    download it, and what is in a folder with `v` > 1 waits there.

## Role folders
Five top-level folders have fixed node ids, the same on every drive: Documents
`0274575b-c2cf-4ac7-b39b-d56b2c121b75`, Pictures `c2c9af9b-4873-48d8-a8ff-4779802f038f`, Music
`0f4cd8f9-a914-476d-86d0-b1d1a5215a85`, Videos `b133291b-9309-46c5-9bfd-ac6c81669049`, Downloads
`5290e709-bc6d-4e12-827e-96d6dd006403` (node schema, "Role folders"). A computer syncs each one in
place, from its own Documents folder and so on, never inside the main folder.
- Recognise them by `uniqueId`, never by name: show the role's icon (the schema suggests Fluent UI
  System Icons), perhaps listed first at the top. A plain folder with the same name is listed too.
- Otherwise they are ordinary folders: list, open, upload into them and rename them as any other.
  Moving and deleting one follow "Special folders" below.
- Never create one with a new random id: if the role's id is in Recently deleted, restore it
  (Homebase refuses a second node with the same `uniqueId`). Creating them is the desktops' job.
- An empty one may be deleted (below). That doesn't last while a computer syncs it: the computer
  brings it back at its next sync. Say so before deleting one; don't upload into a deleted one.

## Desktops
A top-level folder with the fixed node id `475d49e0-c0b4-4cbc-8090-2f2cb1e9dc69`, named `Desktops`
when made (node schema, "Desktops"). Each folder in it is one computer's Desktop, synced with that
computer's own Desktop; the computers show the other computers' Desktops in their main folder.
- Recognise it by `uniqueId`, never by name: show it with a desktop icon (Fluent "Desktop"),
  perhaps beside the role folders. A plain folder with the same name is listed too (the
  computers name Desktops `Desktops (conflict 1)` beside one).
- Each folder in it is one computer's Desktop, known by where it is (its id is the computer's own):
  list, open, upload into it, edit, rename or delete what is in it, as any other; it reaches that
  computer's Desktop. Moving and deleting the folder itself follow "Special folders" below.
- Never create Desktops or a computer's folder in it: the computers make them. So directly in
  Desktops the file browser offers no new folder and takes no folder moved in; files may go there.
  Restore one that is in Recently deleted.
- Deleting an empty Desktops, or an empty computer's folder in it (below), lasts only while no
  computer syncs that Desktop: one that does brings it back at its next sync. Say so before
  deleting one (a computer no longer used can go for good). A computer's folder moved out of
  Desktops is still synced by that computer, which knows it by its id; but the purge keeps only
  folders in Desktops (below), so the file browser doesn't move one out.

## Special folders
The role folders, Desktops and each computer's folder in Desktops are synced in place by
computers, so the file browser holds them where they are and deletes them only when empty. These
are rules of the file browser alone (chat-kmp, from 2026-12-07): the computers sync as before, and
a computer still deletes what its user deletes.
- **Not moved.** A role folder and Desktops stay at the top, a computer's folder stays in Desktops:
  don't offer Move for one, and skip one in a moved selection. A role folder or Desktops found below
  the top (moved before these rules, or by another client) may go back to the top, and nowhere else.
- **Deleted only when empty.** Before the confirmation, look for every special folder the delete
  would take: the selected ones, and a role folder or Desktops anywhere below a selected folder
  (find them by their fixed ids and walk up their `groupId`s). One that holds a live node is kept:
  name it, and say how to let it go (stop syncing it on each computer, then delete what is in it;
  for Desktops, empty and delete each computer's folder first). Then ask about the rest of the
  selection, without a folder a kept one is in. Removed nodes in it don't count: a folder emptied
  first can be deleted.
- **Checked again as the delete runs.** A file can sync in during the confirmation, so ask again
  about each special folder as it is reached, after the server's query hold-back, and keep one that
  now holds a live node, with what is in it.
- **A computer's folder is known only by where it is,** so any folder directly in Desktops counts as
  one, also one a user put there before these rules.
- **Deleting for good.** "Delete forever" and emptying Recently deleted leave an item holding a
  special folder that was deleted with something in it (what was deleted from it earlier doesn't
  count), and every chosen item around it; they delete the rest, and say to restore it and empty
  it. The 30-day purge is unchanged (below): it is every client's rule, and a browser that purged
  differently would change nothing.

## Recovered files
A top-level folder with the fixed node id `fa4646cb-2df0-4f18-a3c6-1fc2b2f6ac4b`, named
`Recovered files` when made (node schema, "Recovered files"). The desktop computers move into it
what lost its folder for good: a live node whose `groupId` is no node on the drive (another
device wrote into a folder as it was deleted for good, another app deleted a folder outright, or
a restore brought back something whose folder went for good).
- Recognise it by `uniqueId`, never by name: the user may rename it, and a plain folder may be
  called `Recovered files` too (both are listed).
- Hide it while it is empty, or show it dimmed (slightly transparent); show it as any folder
  once it holds something. The desktops can't dim a folder: there it exists only once an orphan
  appears, and stays until the user deletes it (nothing removes it when empty: that would only
  add to Recently deleted).
- Otherwise it is an ordinary folder: list, open, move things out, rename or delete it.
- Leave the adopting to the desktops, as the purge's first step: don't move orphans into it,
  and don't create it. An item with no folder is simply not listed by the mini-app (no listing
  reaches it) until a computer moves it in (one at a place every computer ignores, by its name,
  stays where it is).

## Listing a folder
- One `query-batch` with `groupId: [<folder's node id>]`, `fileType: [7101, 7102]`,
  `fileState: [active]` and `archivalStatus: [0, 1, 3]`, in pages (the server takes any of the
  list, **[verified]** odin-core `QueryBatch.cs`). A deleted node is only removed:
  `archivalStatus` 2, still in its folder (filesync's "Recently deleted"); any other status is
  live, and the computers sync it (another app's `1` or `3`). A status no app is known to use
  isn't listed so; to list it too, leave `archivalStatus` out and skip the rows with `2` on the
  device (that reads the folder's removed rows as well).
- Every row is encrypted: names, sizes and times. Decrypt each one, then sort on the device.
- Skip any row that won't decrypt, isn't encrypted or has a different file type; a name that
  breaks the name rules under "Uploading"; a file without `size` or without a hashed
  `sync_data` payload; and one whose payload's `bytesWritten` isn't `(size / 16 + 1) · 16`.
  Read a fractional `mtime` (round it) and `x` as `1` or `0`.
- A file never holds anything: a node whose `groupId` is a file is an orphan, which the
  computers move into Recovered files (not one that every computer filters: it stays, unseen
  by them; don't list it). Never change a node's file type, and never move a node into a
  file.
- odin-core has no index on `groupId` yet, so on a big drive each listing scans the whole drive
  (to fix in odin-core).

## What the list shows
Everything comes from the node's HomebaseFile; nothing is stored beside it.
- Kind and icon come from the name's extension: the payload's `contentType` is always `application/octet-stream`.
- Size is `content.size`; modified is `mtime` (files only); created is `ct` when set; `x` shows a "runs" badge.
- "On Homebase since" is the header's `created`; "Last uploaded" is `sync_data`'s `lastModified`; the info pane names the
  payload's hash algorithm.
- There are no thumbnails, and folders have no size or item count.

## A private drive (zero knowledge)
A new Filesync drive is made private (`selectiveShare`): installing the app asks for it with
`sm: "selectiveShare"` in the drive request, which an install from Chat must send the same as
the desktop (filesync `app.rs`, `drive_request`). One made before can be made private, as Vault
(odin-core `docs/zero-knowledge-drive-api-plan.md`, steps 3 and 4). Read which it is from the
drive (`isZeroKnowledge` on the app's grant in the security context, which also carries the
key), never from the request. A private drive whose grant has no
`zkAppKeyEncryptedStorageKey` means its key isn't locked
for the app yet (another app's install made the drive): ask to sign in again, which fills it in;
never show it as shared or empty (odin-core plan, 4.2; **[verified]** in odin-core's and
odin-js's code, on main in both since). The nodes stay the same;
only the file key's lock changes (`encryption.md`, "A private drive"):
- Every key header is `type: "zkDrive"` (13): the same 48 bytes as an `aes` one, under the
  drive's key instead of the shared secret. Open it with the drive's key (from the security
  context, opened with the app's zero-knowledge key).
- Payload answers carry no key header: decrypt with the file's key and the payload's own IV
  (`payloads[].iv`).
- A write locks the new key header with the drive's key and sends it as `zkDrive`, the header
  IV as its `iv`; the server refuses `aes` there (`driveIsZeroKnowledge`).
- A device without the key sees none of the drive's files and can't write: treat that as "can't
  read", never as the files being gone.

## Another identity's share
What another identity shares with this one is read from their drive, file by file (node
schema, "Identity and tombstones"; sync semantics §13, "Another identity's drive"). A mini-app that
lists it follows the desktops:
- A node whose `groupId` names a folder you weren't shared, or one you can't read, is
  listed at the top of the share, and inside the folder once you read the folder. It isn't
  an orphan: never left out for it, and never moved into Recovered files (that is the
  owner's).
- A tombstone without a version (all zeros, no `groupId`) says the share was withdrawn or
  expired, not that the file is gone: drop it from the list and record nothing as deleted,
  as the share given again brings it back.
- A share may end at a time: each row of a shared file's `shares` has `expiresAt` (Unix
  ms; `null` where it has no end), and the file is yours to read until the last of them.
  The server writes nothing when that passes: no change in the feed, no notification. A
  read of the file is refused from then on, and a listing made anew leaves it out (a
  query from the beginning shows the tombstone above). A list you keep goes stale
  silently, so drop the file at that time yourself, by the server's clock (`queryTime`),
  or list again then. The desktops keep the times and read the feed from its beginning
  when one passes (sync semantics §13, "A share that ends").
- Write nothing there, the purge included: Recently deleted and the tombstones are the
  owner's devices' to delete for good.

## What you share, and the computers
A share is a row on each file, and the computers write rows in one case: what a computer
adds to a shared folder goes up with that folder's shares (the same circles, permissions
and ends), in the upload itself, so it is shared at once (sync semantics §13, "What the
owner's computer adds"). Such a file has a `globalTransitId` the computer picked, and its
rows' keys are in format 3, bound to that id: open a row's key by its format byte, as for a
file a member added (encryption spec, "Files shared with you"). A node a computer moves
into a shared folder gets that folder's rows too, with all that is in it (keys in format 2,
by file id), and one it moves out of a shared folder has the rows of that folder's circles
withdrawn. A circle both folders are shared with keeps its row, rewritten to the entered
folder's permissions and end where they differ. As when you move one: a share you gave a
single file counts as its folder's where the folder it leaves is shared with the same
circle. And what a member added to a folder you share with several circles comes with
the rows of the circles that member is in: a computer of yours gives it the others', once
it is online (the app could, holding the same keys: it doesn't yet). Until then members of
those circles don't see it.

A row that says Edit lets a member write only where one of their circles grants the drive
`Write`, as the server checks both (API notes, "Whether it may"). Shared with one person,
that is the "Filesync editors" circle, which they join; shared with a group, it is the
group's own circle, granted `Write` before the first Edit row is written and kept while
any row of the group on the drive says Edit. Taking Edit back: the rows first, then the
circle's `Write` once no Edit row of the group is left. A group's members never join the
editors circle. The computers copy rows as they are and change no circle, so their
uploads into a folder a group may edit stay editable for that group.

Stopping everything shared with a person or a group: withdraw every row of that circle (one
`DELETE` per file, the files in Recently deleted too) and **keep the circle**. Never delete
a circle that had rows. A member's computer takes its copy of a file off on the "no longer
shared" tombstone, and the server makes that tombstone only while a row still names the
member (**[verified]** odin-core `DriveStorageServiceBase.NoLongerSharedViewOf`). A
withdrawn row does, so the tombstone comes whenever that computer next syncs, however long
it was off. With the circle gone no row names its former members (inferred: read in
odin-core for chat-kmp #3117, not tried): to them the file is only missing, and a desktop
keeps such a copy. It asks for the file once a week, and removes its copy on a "not there"
(404) said twice, never on a 403 (sync semantics §13, "Deleted for good by the sharer";
`hbsync-engine` `feed::ask`). A computer that was online is no safer: it reads the feed
after a withdrawal's notice, and finds no tombstone where the circle went meanwhile. So an
audience without a live row is left out of the list of those you share with, and its
circle stays on the identity (chat-kmp #3117). Known gap, not tried: a person taken out of
a group is named by no row of it either, so their computers would keep their copies of
what the group is shared.

## Downloading
- Fetch payload `sync_data` and decrypt it with the file's key (AES-CBC, the same as other
  encrypted payloads; on a private drive with the payload's IV, above).
- Range reads work: start one block before the range, for videos and resuming.
- Check the hash: the payload descriptor's `hash.contentHash` is the plaintext hash, encrypted
  with the file key and IV = payload IV XOR `0xAA…AA`. `hash.algorithm` is `blake3` (written by
  Filesync) or `sha256`: verify with the one it names. Refuse a file with an unknown algorithm,
  no hash, or a hash that doesn't match.

## Uploading (new file or folder)
- `uniqueId` = a new random GUID, `groupId` = the parent folder's node id, and always
  `isEncrypted: true` with a new random key (on a private drive locked with the drive's key,
  above).
- Files need a `sync_data` payload (`application/octet-stream`) with a random IV and both hashes:
  - `storedHash` over the ciphertext;
  - `contentHash` over the plaintext, encrypted as above;
  - Write BLAKE3. SHA-256 is accepted, but it costs Filesync an extra pass per download and can
    cause needless conflict copies. A file without both hashes is ignored by Filesync.
- Content: `v`, `name`, and for a file `mtime` and `size`, whole numbers (`x` a boolean). Send `ct`
  only when the platform knows the real creation time (a photo's capture date), never the upload
  time.
- Names: Unicode NFC, at most 255 UTF-8 bytes, no `/` or NUL, not `.` or `..`.
- `.hbsync`, in any case (`.HBSYNC`, `.HbSync`), is reserved in every folder: the computers never
  sync an item of that name, with all in it. At the top, directly in a role folder (Documents,
  Pictures, Music, Videos, Downloads) and directly in a computer's folder in Desktops it is each
  computer's own state folder; in any other folder, another sync folder's state, moved in.
  Don't create, rename, upload or restore anything to it, in any folder: number around it
  (`.hbsync (1)`, `.hbsync (restored)`). One that already exists (another writer's) is listed
  with a note that it won't sync to computers. What is in it doesn't either, at any depth: show
  the note on its screen and on the screen of a folder below it too, from the path the user came
  by (no extra read to find out for a search result or a row of Recently deleted). Uploading
  and making folders there stay allowed: the item is on the drive, the browser opens it, and
  nothing leaves a computer by it. A move there is not: don't offer one, or a folder below one,
  as where a move goes. Every computer that synced the moved item would delete its copy (it
  went to a place they all leave out: sync semantics §10). Moving something out of one is fine:
  the computers download it.
  - Unique within the folder, ignoring case and Unicode form (as on macOS and Windows): add
    `(1)`, `(2)` and so on if needed.
- Rename or move: a header-only update of `content.name` and/or `groupId`, guarded by the
  `versionTag`. Any update decodes the content it read as a JSON object, changes only its own
  keys and writes the rest back, unknown keys included: rebuilding it from `FilesyncNodeContent`
  would drop `ct`, `x` and later keys for every device.
- Delete: remove (`archivalStatus` 2, content as read), a folder first (node schema, "Recently
  deleted"). `update-archival-status-batch` with `archivalStatus` 2 does it without reading or
  rewriting the content: up to 1,000 files a request, each with its `versionTag`, answered per
  file (`versionTagMismatch`: changed since, leave it). The folder in one request, then what is
  in it.
  Desktop clients delete their local copies of what the phone deletes, and keep nothing:
  Recently deleted on the drive is the only copy, for 30 days. Two exceptions, held there until
  its user answers: a delete of every file a computer syncs at once (more than 50, by default);
  and a folder delete that computer sees half done (the folder removed, files in it not yet)
  where it would remove more files from the drive itself than its limit lets it (by default
  more than 50 and more than a quarter of what it syncs, counted with what else it removes
  then): it holds the folder's delete with them. Finish the delete (the folder first, then
  what is in it) and the computer follows it unasked.
- A retry keeps the node id, including one the user asks for after a failure, so a retry that gets 4105
  (`ExistingFileWithUniqueId`) means an earlier attempt already succeeded.

## Recently deleted
filesync's own rules are in its node schema ("Recently deleted") and the engine's `deleted/` module (its pure rules in `deleted/rules.rs`); the mini-app follows them exactly.
- **Removed:** `archivalStatus` 2, at the header's `versionUpdated` (the server's time of the removal:
  when the file got its `versionTag`; V2 API only, odin-core PR #2143). Read every "when" here from
  `versionUpdated`, never from `updated`: a share given or withdrawn moves `updated` and keeps the
  `versionTag` and `versionUpdated`. Reading on demand you get the same time as a computer that keeps
  what it read (node schema, Recently deleted, "A version's time is its `versionUpdated`"). Any other
  status is live. An `rm` in the content (from before 2026-10-15) means nothing; leave it out when writing.
- **Deleted with its folder:** a removed node whose folder is removed too, removed no earlier than the folder.
  One removed before it was deleted on its own. A live node in a removed folder (its delete still under way)
  written no later than the folder's removal is deleted with it too: it doesn't show anywhere, and comes back
  with the folder; one written after it keeps the folder alive (node schema, "Recently deleted").
- **Lists:** the whole drive with `archivalStatus: [2]`. The items are the ones not deleted with their folder;
  each counts what is below it in Recently deleted (filesync's `along`): what was deleted with it, which
  restoring it restores, and what was deleted from it before, listed on its own too.
- **Emptying an item** takes everything removed below it, through removed folders: what was deleted with it and
  what was deleted from it before (a sub-folder deleted first). Taking only what was deleted with it leaves the
  folder holding the earlier delete, so it stays. Take it as you listed it: a removal that arrived below it
  after the user looked stays, and so does its folder (the desktop does the same since 2026-10-20).
- **Emptying leaves special folders deleted with something in them** ("Special folders", "Deleting for
  good"); the 30-day purge doesn't.
- **Deleting for good** (emptying, or the 30-day purge) takes removed nodes only, never a live node: a folder
  holding a live node, or a removed node that isn't going, stays with the folders it is in, emptied of the
  rest. So a removed folder still holding a live node stays in Recently deleted, restorable; it never goes for
  good while it holds one. What a delete that stopped half way left live, the purge removes first (below), so
  the folder goes later; a node written after the removal, or one no client reads, keeps it there until it is
  restored. Files go first, then each folder after what is in it.
- **Never write to a removed node** except to restore it: no rename, no sharing or sending to another
  identity, no reactions or comments, no local app data (local tags, local content, read time). odin-core
  counts each as a change of the file. (Its removal time, `versionUpdated`, stays; the rule does too.)
- **Restore** is a metadata-only update by fileId:
  - Back under its own name in its own folder: `update-archival-status-batch` with `archivalStatus` 0,
    each item at its `versionTag`, a level at a time (each folder's request before what is in it).
  - Under a new name: an update with the node's own key with a new IV, its `versionTag`, an
    empty manifest (the payload stays) and `archivalStatus` 0.
  - The content is written back as read, unknown keys included, without an `rm` (the batch leaves the
    content, an old `rm` too: it means nothing).
  - Order: the removed folders above the item first, outermost first, then the item, then what was deleted
    with it (not what was deleted from it before).
  - Removed folders in a loop (each in the other, read up through their `groupId`s) wait for each other.
    Its fixed folders (role folders, Desktops, Recovered files) break it: each back at the top under its
    own name.
    Else break it where you meet it, at the item if it is one of the loop, else at the loop's folder the
    item is in. That folder comes back into Recovered files under its own name (an update with `groupId` Recovered
    files' id and `archivalStatus` 0; a name taken there gets ` (restored)`), then the rest of the loop
    into it. Where no node has Recovered files' id, make it first (its fixed `uniqueId`, at the top); one in
    Recently deleted the computers bring back. At the top instead where Recovered files is in a loop
    (walking up its `groupId`s, removed ones too) or its create is refused (the id taken).
  - An item whose folder is gone for good comes back as it was, in the same batch (its `groupId` names no
    node: an orphan, which the computers move into Recovered files; don't move it yourself). Until a
    computer is on, no listing shows it: say where it will appear ("in Recovered files, once one of
    your computers syncs"). One whose folder didn't come back stays removed.
  - A name a live sibling took meanwhile gets ` (restored)`, then ` (restored 2)` up to 99, before the
    extension. So does `.hbsync`, in any case, in every folder ("Uploading"), one gone for good too (an
    update there, not the batch): under its own name no computer would sync it.
  - A `VersionTagMismatch` skips the item: another device changed it. A not-found is a first "not
    there" only (node schema, "The purge", 5.): read the file's header; a tombstone means it went
    for good, but a header not found means so only when it is not found again a minute to an hour
    later, at the same version (one wrong 404 never makes a file gone). Until then, stop: restore
    nothing into a folder above that was not found, and tell the user to try again in a minute.
    A folder above that went for good: what was to come back into it comes back as it was, as
    above.
- **Delete forever:** only what the user saw.
  - Use `soft-delete-batch` (odin-core #1977), up to 1,000 files a request, each with its
    `versionTag` and no recipients: an item changed since isn't deleted, and the rest of the
    batch goes ahead. Read the answer per file: `errorCode` null is deleted (an item already a
    tombstone too), `versionTagMismatch` was written since and stays (with the folders above
    it), `fileNotFound` is done once its header is not found too (or a tombstone), any other
    code stays. A request that fails leaves the files it didn't answer as they were.
  - Delete files before folders, a folder only once what is in it went: soft, leaving
    tombstones (node schema, "The purge", 3.).
  - Not `delete-batch/by-file-id`: one stale tag refuses its whole batch.
- **The purge:** the mini-app purges too (when it opens, say), as every client does, by the
  one rule in node schema, "The purge": all of it (what goes, never a live node, asking the
  server 1.1 s into a pass before its folders go). All it takes was removed more than 30 days
  ago, so it goes without a trace. On the wire: `hard-delete-batch` (odin-core #1968), each
  file with its `versionTag`; read the
  answer per file: `versionTagMismatch` was written since and stays (with the folders above
  it), `fileNotFound` is done once the file's header is not found too (or a tombstone), any
  other code stays and makes the purge fail (it runs again later). A request that fails
  leaves all its files for the next purge. A
  folder's contents on the server: a `groupId` query (homebase-api-notes, Change feed). Before a
  pass of folders goes, any active row in one (live or `archivalStatus` 2, of any type; minimal
  rows carry `archivalStatus` and `versionTag`, **[verified]** homebase-api-notes) keeps it, but
  the rows of your later passes at their `versionTag` (a cycle of removed folders): a removed file
  you didn't know of keeps its folder too.
  - **First, what a delete left** (node schema, "The purge", 2.): for each item the purge would delete
    (removed more than 30 days ago), the live nodes below its removed folders (directly or through live
    folders) that the delete took along: written no later than the removal of the nearest removed folder
    above (its `versionUpdated` against the folder's). Skip a node whose `versionUpdated` you don't
    know, one written after, a role folder and a folder directly in Desktops (a computer's Desktop),
    the live folders above them, and everything in those
    folders: remove a node only where the folder it is in is removed already or by you (node schema,
    "The purge", 2.: "what is in a folder one of them keeps"; filesync's `along::taken_levels`). Read the
    header of each
    removed folder that directly holds one first: go on only if it is still removed at the version you
    have. Then remove them top-down, a level at a time, with `update-archival-status-batch`
    (`archivalStatus` 2, each at its `versionTag`): one answered `versionTagMismatch` or not found stays
    live, and so does everything in it. Then, 1.1 s after the last of those requests, ask the server (a
    `groupId` query) whether any live folder you removed still holds a live node (one you didn't know of
    would count as taken along by your removal), and put those back (`archivalStatus` 0, at the version you
    wrote), with the folders above them you removed, top-down. Don't delete them for good in the same
    purge: each has its own 30 days from this removal. A mini-app that doesn't do this leaves it to the desktop clients' purge; it
    must never delete a live node for good instead.
- **An item with `v` > 1** is listed, but restore, delete forever and the purge (both its steps)
  leave it as it is: as a node you don't read, it keeps its folders in Recently deleted.
- **Every write sends `archivalStatus`:** the server replaces the whole header and takes a missing one for 0.
- **Only the header fields of the node schema last:** a computer's next write of the node resets the rest
  (an ACL that shares it, `appData.tags`, `userDate`, a preview, an `archivalStatus` other than 0 or 2).
  Don't build on them.
