# CLAUDE.md

# How we work

## Issues

Read [`ISSUES.md`](ISSUES.md) before working on an issue or filing one: how to read one, what to
write on screen, how to stay with the problem, and how its PR starts.

## The goal

Be mindful of resources and leave Dropbox in the dust. CPU, memory, disk
writes, network bytes and requests, and the cost of sitting idle all count. Sacrifices in features or
convenience are acceptable for it; data safety is not. Weigh every design and review finding by
its cost as well as its correctness, measure before and after a change that affects performance,
prefer the cheaper of two sound designs, and name a trade-off ("this costs X per file") rather
than accepting extra cost silently. Parked: grouping SQLite commits (`docs/grouped-commits.md`).

## Ground rules

- Never lose data. The reconciler is a pure function; all OS and network work sits behind traits.
- Build against a fake remote that models the real node schema before touching Homebase.
- When stating facts about the Homebase API, say whether they were verified in the sibling repos'
  code or inferred.
- A change to sync behavior gets a simulator property or regression test (`hbsync-sim`), not
  only an example test.
- A change to what a node carries updates `docs/spec/node-schema-v1.md` (with a line under
  Changes) and, where the file browser is affected, `docs/spec/file-browser.md`, in the same
  PR: other clients (chat-kmp's Filesync mini-app) follow them.

# The project

Homebase desktop file-sync client, written in Rust, targeting Windows, macOS and Linux
(licence: `LICENSE`, the Homebase.id License = AGPL-3.0, as chat-kmp; app ID `id.homebase.filesync`). It
syncs a local folder tree with a Homebase drive (server: `../odin-core`; mobile client
reference: `../chat-kmp`).

The product runs as a per-user daemon (`hbsyncd`) shown and controlled by the tray app
(`hbsync-tray`, program `homebase-filesync`: status, recently synced, Recently deleted, pause, logging in through the browser) and by `hbsync`
(`docs/spec/daemon.md`): `cargo run -p hbsync --bin hbsync -- setup <identity>`,
`cargo run -p hbsync-tray`; `HBSYNC_HOME` gives a private instance.

## Crates

| Crate | Role |
|---|---|
| `hbsync-platform` | OS differences: names and comparison keys, `RelPath`, file ids, no-clobber rename, bulk directory listing, USN/FSEvents journals, fs kind, Finder tags (macOS and KDE attributes); a hash stable across builds (FNV-1a) |
| `hbsync-fileio` | BLAKE3/SHA-256 streaming hashes, resumable verified partial files, guarded atomic swap |
| `hbsync-namemap` | local spelling of remote names (Windows SFM escapes) |
| `hbsync-types` | node ids, node state, content hash values, node-schema-v1 content JSON |
| `hbsync-state` | SQLite state DB: base, local observations, remote mirror, dirty set, parked items |
| `hbsync-local` | walker, scan merge, targeted rescans, journal catch-up, live watcher |
| `hbsync-remote` | blocking `Remote` trait and the fake server/remote with Homebase semantics |
| `hbsync-engine` | tree, pure reconciler, view builder, executor, transfer pool, adoption, sync loop |
| `hbsync-sim` | deterministic multi-client simulator with convergence/no-loss properties |
| `hbsync-homebase` | YouAuth app registration (P-384 ECDH, HKDF), the AES-CBC shared-secret envelope, a V2 API client, the Filesync app definition, the drive as a `Remote`, the notification WebSocket |
| `hbsync-app` | the product shell: paths, `config.toml`, credentials in the OS keychain (a 0600 file when there is none), setting the app up on an identity, the sync runner (the daemon's loop: pause, sync now, confirming held deletes, sleep, live rule changes), the daemon, its control socket and one-daemon lock, autostart (launchd agent, systemd user unit, the Windows `Run` key) |
| `hbsync` | the daemon `hbsyncd` and the CLI `hbsync` (`setup`, `add <role>`, `remove <role>`, `status`, `recent`, `sync`, `pause [--for]`, `resume`, `confirm-deletes`, `put-back`, `shared-folder`, `deleted`, `restore`, `empty-deleted`, `start`, `stop`, `autostart`, `login`, `approve`, `logout`, `unlink`, `log`) |
| `hbsync-tray` | the tray app: menu from the daemon's status (`model.rs`, pure), local pages for logging in and held deletes, notifications, the folder's icon and sidebar shortcut; Linux via StatusNotifierItem (no GTK), tao's event loop elsewhere |
| `hbsync-dev` | development tools: `hbsync-register`, `hbsync-sync` (a folder synced with a live identity), `hbsync-clean` (a test drive's tombstones), the live tests' run folders, the live end-to-end test |

# What to read first

- `docs/foundations.md`: the pinned decisions (client-computed stored + content hashes on
  `PayloadDescriptor`, id tree with `GroupId` = parent, start-up catch-up tiers, placeholder
  strategy, and the odin-core issues #1892, #1893 and #1895).
- `docs/roadmap.md`: the layered, step-by-step build plan.
- `docs/spec/sync-semantics.md`: what the reconciler and executor must do (the contract).
- `docs/spec/node-schema-v1.md`: how a node maps onto a Homebase file.
- `docs/spec/daemon.md`: the daemon, its files, config, credentials, control socket, autostart.
- `docs/spec/encryption.md`: how files are encrypted (Homebase's AES-CBC format, checked
  against odin-js), and what it does and doesn't protect.
- `docs/spec/file-browser.md`: the guide for the file browser (chat-kmp's Filesync mini-app),
  which lists and opens the drive's files on demand: how it reads and writes what we sync.
- `docs/other-programs.md`: what virus scanners and proxies on a user's computer were seen to
  do (ESET's HTTPS scanning holds short HTTP bodies back, on loopback too: a test's stalled
  body declares 128 KiB or more), and what an intercepted HTTPS connection would look like.

## Status and server versions

What is built so far, and which odin-core version each feature needs: [`docs/status.md`](docs/status.md). Read it before
a change that needs something of the server, and before a release: some features mustn't reach an identity before its
server has them.

Every odin-core issue the client waits on has a tracking issue here,
labelled `odin-core` (`gh issue list -R homebase-id/filesync --label odin-core`; how one is
filed: `ISSUES.md`). Check upstream state now and then and act on what's fixed.

## Building, testing and releasing

Before building or testing, read [`BUILD.md`](BUILD.md): the commands, the live tests, the development tools and CI.
Before a release, read [`RELEASING.md`](RELEASING.md).
