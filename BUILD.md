# Build and test

```sh
cargo fmt --all
cargo clippy --workspace --all-targets -- -D warnings
cargo clippy -p hbsync -p hbsync-tray -- -D warnings   # as released: no tests' `testkit`
cargo test --workspace
# Deeper runs (release mode):
PROPTEST_CASES=150000 cargo test --release -p hbsync-sim --test props
MILESTONE_SEEDS=3000 cargo test --release -p hbsync-engine --test milestone randomized
# Against a live identity registered with hbsync-register (the local dev host is frodo):
HBSYNC_LIVE=frodo.dotyou.cloud cargo test -p hbsync-dev --test live -- --ignored
HBSYNC_LIVE=frodo.dotyou.cloud cargo test --release -p hbsync-dev --test live_e2e -- --ignored
HBSYNC_LIVE=frodo.dotyou.cloud cargo test -p hbsync --test live_daemon -- --ignored
# A file over 4 GiB up and down (4 GiB each way; run it when large-file handling changes):
HBSYNC_LIVE=frodo.dotyou.cloud cargo test --release -p hbsync-dev --test live_big -- --ignored
```

Every `Remote` must pass `hbsync_remote::contract` (the fake in CI, Homebase live).

The toolchain is pinned in `rust-toolchain.toml`. CI (`.github/workflows/ci.yml`) runs fmt,
clippy and tests on Ubuntu, Windows and macOS, and cargo-deny (`deny.toml`): licences that fit
the AGPL-3.0, wildcards and sources block; duplicate crates are shown; known advisories block
a change to `Cargo.lock` or `deny.toml` and a daily run on main (its failure mails whoever
last changed the cron line). Crates without SQLite can also be checked for the other OSes
locally: `cargo clippy -p hbsync-platform --target x86_64-pc-windows-msvc` (set
`CARGO_FEATURE_PURE=1` so blake3 doesn't need a cross assembler).

## Development tools

Dev tools (`hbsync-dev`), credentials in
`~/.config/hbsync/dev/<identity>.json`:
- `cargo run -p hbsync-dev --bin hbsync-register -- <identity> [--browser firefox]`
- `cargo run --release -p hbsync-dev --bin hbsync-sync -- <identity> <folder> [--once]
  [--allow-mass-delete]`
- `cargo run -p hbsync-dev --bin hbsync-clean -- <identity> --tombstones [--yes]`: counts the
  drive's tombstones, and with `--yes` deletes them for good (a test identity's: the live tests
  clear their own; for a benchmark harness outside the repo, after its run)

## How releases are built

Releases (`RELEASING.md`, `.github/workflows/release.yml`, `docs/spec/packaging.md`): installers
made with Conveyor (`packaging/conveyor.conf`) for Intel and ARM: an MSIX for Windows, a Mac app per architecture
(also as a `.dmg`), a `.deb` with its apt repository, an `.rpm` (Fedora's `rpmbuild`), a static
Linux tarball and a Windows zip, all with `hbsync`, `hbsyncd` and the tray `homebase-filesync`
(built with the `dist` profile, smoke-tested, installed and removed on fresh runners). Build
jobs hold no secrets; a tag `vX.Y.Z` equal to the workspace version makes a draft GitHub
release from the `release-signing` environment (`v*` tags only), to publish by hand; running the
workflow by hand only builds and tests. A tag's Mac app and `.dmg` are signed with the Developer
ID and notarized, its Windows packages signed by Azure Trusted Signing (keys from DevOps).
