# Packaging: installers and updates

Filesync is packaged with [Conveyor](https://hydraulic.dev) 22.3, as chat-kmp's desktop app is
(`../chat-kmp/desktopApp/conveyor*.conf`). It is free for open-source projects: the repo
carries the Homebase.id License (AGPL-3.0) and the README says Conveyor packages it, as its
terms ask. Running it means accepting its licence (`CONVEYOR_AGREE_TO_LICENSE=1`; agreed
2026-10-11).

Config: `packaging/conveyor.conf`. The binaries are built by our own jobs (no Rust inside
Conveyor) and staged as `packaging/stage/{windows,mac,linux}-{amd64,aarch64}`; Conveyor
makes the "site" (packages, update feeds, a download page), signs it and uploads it.

## What each OS gets (spike, 2026-10-11, `conveyor-spike` branch, all checked on CI runners)

| | Package | Where the programs are | Starts at login | Updates |
|---|---|---|---|---|
| Windows | MSIX, plus Conveyor's small installer EXE; a zip without updates | `C:\Program Files\WindowsApps\HomebaseFilesync_<version>_x64__<id>\` | the package's startup task (`HomebaseFilesync.StartupTask`) | the `.appinstaller` feed; Conveyor's `updatecheck.exe` runs first at logon (`updates = aggressive`) |
| macOS | `Homebase Filesync.app` per architecture, in a zip; our own `.dmg` around it (`packaging/macos/make-dmg.sh`) | the tray in `Contents/MacOS`, `hbsyncd` and `hbsync` in `Contents/Helpers` | our launchd agent | Sparkle 2, injected by Conveyor (`SUFeedURL` = `appcast-<arch>.rss`) |
| Linux | `.deb` (package `homebase-filesync`) that adds its own apt source and key; a tarball without updates; an `.rpm` of the `.deb`'s files (Fedora's `rpmbuild`, `packaging/linux/`), no update repository yet | `/usr/lib/homebase/homebase-filesync/bin/`, `/usr/bin/homebase-filesync` and `/usr/bin/hbsync` symlinks, `id.homebase.filesync.desktop` | our XDG autostart entry | `apt upgrade` from the signed repo in the site |

**Verified on fresh runners:**
- **Linux:** the deb installs in `ubuntu:24.04`, both programs run (`--version` with the commit),
  the apt source is signed by the site key, `apt-get update && apt-get install
  --only-upgrade` takes 0.1.0 to 0.1.1 from the served site, and removing leaves nothing in
  `/usr/bin`.
- **macOS:** the app is signed (self-signed in the spike) and passes `codesign --verify
  --deep --strict`, helpers included; Sparkle's framework and `libconveyor.dylib` are in
  `Frameworks`; both programs run.
- **Windows:** the MSIX installs (the self-signed certificate trusted first, as Conveyor's
  `install.ps1` does), the tray starts from the package, and its log and lock land in the real
  `%LOCALAPPDATA%\Homebase Filesync` (the folders are excluded from MSIX's file virtualization,
  so the zip build and the CLI see the same files); it uninstalls cleanly, but for the
  folder's entry in Explorer's navigation pane, written outside the package (daemon.md,
  "Explorer's navigation pane"), which an uninstall without unlinking first leaves. The tray's
  app in it
  declares cloud files (`windows.cloudFiles`): without it, Windows won't list or unregister a
  packaged app's sync roots, which the tray does to retire the ones versions up to 0.51
  registered for Explorer's navigation pane (filesync #573).

**The name shown** (2026-11-03): the product is called Homebase Drive (`SHOWN_NAME`,
`site.display-name`) where people read it: the tray, its pages and the command line's messages
(`APP_NAME`), Windows' Start menu and Apps (`manifests.msix.display-name`), the Linux launcher
and package description, the download page. On a Mac the app and everything it says keep
Homebase Filesync (`MAC_NAME`, `display-name`): the bundle is named after `display-name`, and
renaming it under an installed copy breaks start at login. AppStream's metainfo (GNOME
Software, Discover) also keeps it: Conveyor makes it from `display-name`. Nothing else an
installed copy depends on changes: `fsname` (the MSIX identity `HomebaseFilesync`, its
application id and startup task come from it: checked by building the MSIX with another
display name), the rdns name, the packages' and programs' names, the settings folders, the
keychain entry, the `Run` value, and the app's, drive's and circle's names and ids on the
identity (the Homebase app's registration of Filesync must match those; messages call the
drive "the Filesync drive", as the owner's pages do). A test checks both names against
`packaging/conveyor.conf`.

## What the spike taught

- **The programs' names.** Conveyor's Windows package needs the main exe named after the app
  (`homebase-filesync.exe`), and on macOS it launches whichever program it finds in
  `Contents/MacOS` (there's no setting; with three it picked the daemon). So the tray program is
  `homebase-filesync` everywhere, and in the Mac app the daemon and the CLI are helpers in
  `Contents/Helpers` (`hbsync_app::install::Install::program` finds them).
- **Mac binaries need header room** for Conveyor's Sparkle loader and its signing: linked with
  `-Wl,-headerpad,0xFF`, all three.
- **One execution alias in the MSIX.** Conveyor's is the tray's, so `hbsync` isn't on the
  Windows PATH from the MSIX. It is in the package, with an application of its own without an
  alias: a second alias in the tray's application (`manifests.msix.extensions-xml`) makes the
  manifest invalid (`0x80080204`, the release workflow's run of 2026-12-18), and Conveyor has
  no key for another application's extensions. By its full path
  (`(Get-AppxPackage *HomebaseFilesync*).InstallLocation`, then `hbsync.exe`) it ran on an
  installed 0.51.0 on Windows 11 ARM (`status` against the running daemon) and is refused on
  Windows 10 22H2 ("Access is denied", filesync #591). A copy outside the package runs on
  both, which is what the pages say to do (`docs/user/AGENTS.md`) and what `test-msix` runs.
  Seen on Windows 10 Home 19045, unelevated, with 0.52.0: the copy's `status`, `status --json`
  and `stop` reach the running daemon. It is for reading: a copy isn't the MSIX install
  (`hbsync_app::install`), so what starts the daemon (`start`, `setup`) looks for `hbsyncd`
  beside it and says it can't start it, though `start` has taken the stop mark off by then
  and a running tray starts the daemon all the same; and `setup`, `autostart`, `logout` and
  `unlink` go by the `Run` key, not the package's startup task: turning it on (`setup` does,
  by default) writes a value for an `hbsyncd` that isn't there, and the others leave the
  startup task on (read in the code, not run). The copy runs by its own signature, not the
  package's: the release's programs are each signed, which `test-msix` checks of the copy on
  a tag. On the same PC
  `Invoke-CommandInDesktopPackage` with `-AppId Hbsync` started `cmd.exe` inside the package
  without developer mode, where `hbsync.exe` ran by its full path, but in a window of its
  own: no output or exit status came back to the caller, so it doesn't suit scripts and
  agents. On the PATH, the command
  line on Windows comes with the zip.
- **Conveyor's Mac defaults** ask for the camera and the microphone and say "Proprietary":
  turned off, and the licence set.
- **Its Linux desktop entry** had invalid categories (`GTK;Gnome;`): set to
  `Network;FileTransfer;`.
- **A nested `.appex` (File Provider, for online-only files later) loses its own entitlements**
  when Conveyor signs the app, and macOS doesn't register it. That needs Conveyor's custom
  signing hook (`app.mac.sign.scripts`) or a separate signing step when File Provider comes
  (roadmap: content on demand); it doesn't affect v0.1.
- **MSIX updates follow the `.appinstaller`.** A package added from the `.msix` file alone
  isn't tied to its feed; users install through Conveyor's installer, which uses the feed.
  Installing from the feed doesn't work on the CI runners (Windows Server: `0x80D05011` fetching
  the package from a local server), so **the Windows update is still to confirm on a real PC**;
  it's the same mechanism chat-kmp ships with. The packages start through Conveyor's `updatecheck.exe`, which
  looks at the update site first: a draft's package, newer than what is published, tries to
  update from the feed there and doesn't start (found with v0.2.0's signed ARM package), so the
  install test blocks the update site. The macOS update (Sparkle) likewise waits for a
  real Mac and a properly signed app.

## The pages for people and agents

`docs/user` holds three pages that every package carries, so that a person, or an AI agent
working on their computer, finds what the installed version does without the network:
`README.md` (what the Homebase folder is, deletes, status), `AGENTS.md` (rules for an agent
working in a synced folder, how to read the status) and `MIGRATING-FROM-ONEDRIVE.md` (a
playbook from a real migration on Windows). The folder is an input of every package in
`conveyor.conf`, so whatever is in it ships, and is replaced with each version:

| | Where |
|---|---|
| Windows | the top of the package (`InstallLocation`), and of the zip |
| macOS | `Homebase Filesync.app/Contents/Resources` (anywhere else in the app breaks its signature's seal) |
| Linux | `/usr/lib/homebase/homebase-filesync/`, and the top of the tarball |

The workflow checks each package for them (the tarball and the zip where the site is made,
the others where they are installed). Nothing points an agent there yet: a page in the
Homebase folder that says where they are is its own issue. A change to what these pages
describe (a menu item's words, the mass-delete guard's numbers, what is never synced, a
command) changes them in the same PR.

## The release workflow

How the workflow makes, tests, signs and publishes them: `RELEASING.md`. With the update site on
GitHub releases (a flat folder of files), Conveyor puts the apt repository (`InRelease`,
`Packages`) and the `.deb` at the site's top, not in a `debian/` folder. The `.rpm` is made from
the `.deb`'s files (`packaging/linux/homebase-filesync.spec`), so `conveyor.conf` alone decides
the layout; a test in `hbsync-app` checks that it names the app, the tray, its icon and the
MSIX's unvirtualized folders as the code does.

## Still to do

- Try `homebase-filesync.exe` (Conveyor's installer, the release notes' Windows download) on a
  real PC: it is signed (v0.1.0-rc.6), but no runner has run it.
- Confirm the Windows and Mac updates on real machines with signed releases.
- Confirm on a real PC that the tray and the daemon come back after the `.appinstaller`'s
  background update closed them (`install::restart_after_update`, Windows' `RegisterApplicationRestart`;
  without it they stay closed until the next logon).
- An update repository for the `.rpm` (dnf), which needs a signing key of its own.
