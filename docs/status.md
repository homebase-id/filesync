# Status, and what each part needs of the server

What is built, and which odin-core version each feature needs. Kept up to date with the change that alters it.

## What is built

Roadmap Layers 0–4 are built and tested against the in-memory fake remote (two-client
sync on real folders, green on all three OSes in CI). Layer 5 syncs with Homebase:
`hbsync-homebase` registers the Filesync app (YouAuth, its drive and circle), implements
`Remote` on the drive's V2 API (`drive::HomebaseRemote`, every node encrypted:
`docs/spec/encryption.md`) and listens on the notification
WebSocket; two folders converge through a live identity. Facts and server bugs:
`docs/spec/homebase-api-notes.md`. 

Layer 6 has started with filters (`hbsync-local/src/filter.rs`,
sync semantics §10): built-in junk, and per-device ignore rules in `.hbsync/ignore` (gitignore
syntax, picked up a second after an edit, within a minute without a watcher); an ignored item
is kept on its device only.
Finder tags and colours sync too (sync semantics §11: macOS, KDE on Linux; Windows keeps them).
What other identities share with the account syncs into the folder of shares (`Shared/<sharer>`,
sync semantics §13): read-only, or both ways where it is shared for editing and the app may
send to other identities. 

## What the client needs of odin-core

Large files need odin-core with PR #1921 (merged 2026-10-11: streamed,
64-bit payload ranges): a server without it holds each read in memory and can't read past 2 GiB
(**[verified]**, odin-core #1892, #1893). Files over 4 GiB need odin-core with PR #1932 (merged
2026-10-14, v0.1.960; #1893), as the server counted upload bytes in 32 bits (**[verified]**); the client caps one
file at 50 GiB itself (`MAX_FILE`: an upload has no resume). Uploads need odin-core v0.1.954 or newer (PR #1936, the deferred
payload hash, #1935): the client sends a payload's hashes after it, reading the source once. Deletes
are guarded by their version from odin-core v0.1.960 (PR #1931, #1903; **[verified]**). The feed
needs odin-core v0.1.962 or newer (PRs #1967, minimal `query-batch`, and #1968, `hard-delete-batch`); the notification socket's
minimal events need odin-core v0.1.963 or newer (PR #1970), as does leaving out this client's own
writes (`excludeOwnWrites`, with the write's time in every write answer; PR #1971; a client
registration per computer, so two computers sharing one token don't hear each other).
The feed needs odin-core v0.1.963 or newer for PR #1973 too (#1909): a server
without it can keep an answer from before a write and hide that write for up to 2 h. Connecting
needs the drive answer's `created` (when the drive was made: a drive deleted and made again is
told apart by it), from odin-core v0.1.973 (PR #2042, #2038): a server without it can't be connected to.
Signing in is on the V2 API's YouAuth routes, which need odin-core v0.1.996 or newer (PR #2066)
and an owner console that posts its consent to the route the sign-in started on (odin-js #1020):
an older console fails the sign-in at the consent page (**[verified]** live; logins made before
work on). A released v0.1.996 most likely has that console (inferred: the release builds it from
odin-js main); one built by hand can lag, as the dev server's did. A deleted file's
read says so itself (`fileDeleted`) from odin-core v0.1.992 (PR #2141): a
server without it costs one header read to learn the same. When a node was written or removed
is read from the header's `versionUpdated` (a share change moves `updated`, not it) from odin-core
v0.1.993 (PR #2143; filesync #385): a server without it tells no
such time, so nothing there is purged, and a removed folder takes along all that is live below
it, what was written after its removal too (**[verified]** `along::by_removal`): don't release
the client to an identity before its server has it. What another identity shares is heard
on a socket to their server, which needs odin-core v0.1.995 or newer there (PR #2132;
**[verified]** live): a server without it subscribes a token once an hour only, and the
share is read every 5 min meanwhile. That the app lacks the permission to read (or change) what
others share is told by the server's `missingPermissionKey`, which needs odin-core v0.1.997
or newer (PR #2164): a server without it answers a 403 without a
code, which this client takes for the sharer's refusal (wrong words, nothing lost): don't
release the client to an identity before its server has it. A member's change to a shared
file sends the key header the owner's server says the file has (`storedKeyHeaderSealed` in
the header a member reads), which needs odin-core v0.1.1005 or newer there (PR #2255, in
production since 2026-12-04; filesync #558): a server without it says nothing, and a
change to a file the member added is refused every time (**[verified]** live for the
refusal, on 0.51.0's first try): don't release the client before the servers have it.
