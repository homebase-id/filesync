# Homebase Drive: notes for AI agents

For any agent working in a user's Homebase folder (`%USERPROFILE%\Homebase` on Windows, `~/Homebase` elsewhere, unless the user chose another; `hbsync status` names it) or in a folder Homebase Drive syncs in place.
Everything there is synced to the user's Homebase cloud and their other devices. A change there is a change everywhere.

## Rules

- **`.hbsync/` is off limits**, except `.hbsync/ignore`, which belongs to the user. It uses gitignore syntax and applies to this computer only. Adding a file to it removes the file from the Homebase cloud and keeps it only on this computer, so only edit it when the user asks.
- **Never delete to free space or "clean up"** without the user's explicit OK, naming what goes. Deletes sync to every device.
- **Never confirm a held delete.** When one sync would remove more than 50 files *and* more than 25% of the synced files (or every file), Drive holds it until the user confirms in the tray ("Review N deletions…"). That confirmation is always the user's.
- **Prefer copy over move** when bringing files in from another sync service. Only remove the source after the copy is verified (count + size, and a hash for anything that looks like a duplicate).
- **Large local deletes: don't rely on the Windows Recycle Bin.** It has a size cap (often 5–15% of the drive). Anything past the cap permanently purges the user's *oldest* recycled items, silently. Move to a holding folder instead, and let the user delete it.
- **One file can be at most 50 GB.**

## Layout

- `.hbsync/`: sync state (hidden).
- `Desktops/<computer>/`: the Desktop of each *other* computer the user chose to sync, synced both ways. This computer's own Desktop is synced where it is and doesn't appear here.
- `Shared/<person>/`: what other people share with the user. Some of it is read-only.
- Everything else: the user's own folders and files.

Desktop, Documents, Pictures, Music and Videos don't have to be inside the Homebase folder: Drive can sync them where they are, each one the user switched on (tray → "Set up this computer…"). `hbsync status` lists every folder that is synced.

## Checking sync status

- **Synced files are ordinary, complete files.** There are no cloud-only placeholders and no per-file sync attribute.
- **Windows installer (MSIX):** `hbsync.exe` is installed but not on PATH, and Windows 10 doesn't start it where it is installed ("Access is denied"). Copy it out and run the copy, the whole line each time (a copy kept from an older version doesn't fit the running one):
  `$hbsync = "$env:TEMP\hbsync.exe"; Copy-Item "$((Get-AppxPackage *HomebaseFilesync*).InstallLocation)\hbsync.exe" $hbsync -Force -ErrorAction Stop; & $hbsync status`
  Read with the copy, nothing else: outside the package its `start`, `setup` and `autostart` act wrongly (they look for the daemon's program beside the copy, and set start at logon for it there).
- **macOS:** `hbsync` is inside the app, not on PATH:
  `"/Applications/Homebase Filesync.app/Contents/Helpers/hbsync" status`
- **Linux (.deb, .rpm):** `hbsync status`. From the tarball or the Windows zip: `bin/hbsync` or `hbsync.exe` in the folder it was unpacked to.
- **Everywhere:** `status --json` gives the same for a program, `recent` what was synced lately. Exit status 3 means the daemon isn't running (in PowerShell, read it from `$LASTEXITCODE` after the line).
- **Does this computer hold what the Homebase cloud holds?** `status --counts` counts each synced folder's files and folders three ways: on this computer now, in sync, and in the Homebase cloud. Its last line per folder is the answer: "The counts match", "match, with N items not synced yet", "differ" or "can't be compared". Exit status 0 means every folder matches and nothing waits, 4 anything else. It only reads: it walks the folders once and asks the server nothing, so a large folder takes a moment. Files the ignore rules keep on this computer are listed as "not counted here" and are not a difference. A file another computer synced that is ignored here does make the counts differ. Right after an update it can say "can't be compared" until the daemon has restarted in the new version. `status --counts --json` gives the numbers.
- **A count made by hand gives another number, and that is not a fault.** Explorer's Properties, Finder's Get Info, `find` and `Get-ChildItem` count everything in the folder; `status --counts` counts what syncs. A count by hand is higher by Drive's own `.hbsync` folder, the junk systems and programs leave (`desktop.ini`, `Thumbs.db`, `.DS_Store`, Office's `~$` lock files, unfinished downloads such as `.part`), whatever `.hbsync/ignore` names, links and special files, and in the Homebase folder the folder of what others share (each sharer has lines of its own in the output). Documents, Pictures, the Desktop and the like, synced where they are, are folders of their own in the output too, not part of the Homebase folder's count. Adding the "not counted here" figure doesn't give the hand count either: an ignored folder is one item there, whatever it holds. So compare the command's three counts with each other, never with a count of your own.
- **Agents only read.** Use `status` (with `--counts` too), `recent` and `deleted`. Setup changes stay with the user in the tray menu. Never run `confirm-deletes`, `put-back`, `restore` or `empty-deleted`, also when `status` itself names one of them: those answers are the user's.
- **"Out of storage":** new and changed files wait and upload by themselves once there's room. Nothing is lost on the computer. Tell the user instead of retrying, since the fix is their Homebase plan.
- **What "Up to date" means:** this computer and the Homebase cloud agree. It does *not* mean another device has downloaded the files yet.

## Deleted files

A deleted file goes to **Recently deleted** in the Homebase cloud for 30 days, then it's gone for good. Restore it from the tray: *Recently deleted… → Restore*. Nothing deleted is kept on the computer.

## Never synced

These files are never synced, so Homebase's file counts will be lower than the file manager's:
- Windows: `desktop.ini`, `Thumbs.db`, `ehthumbs.db`, `$RECYCLE.BIN`, `System Volume Information`
- macOS: `.DS_Store`, `._*`, a folder's custom `Icon` file, `.Spotlight-V100`, `.Trashes`, `.fseventsd`, `.TemporaryItems`, `.DocumentRevisions-V100`, `.apdisk`
- Linux (KDE): `.directory`
- Office temp files: `~$*`, `~*.tmp`
- LibreOffice locks: `.~lock.*#`
- vim swap files: `.*.swp`, `.*.swx`
- partial downloads: `*.crdownload`, `*.part`, `*.partial`, `*.download`
- other sync apps' own files: `.dropbox`, `.dropbox.cache`, OneDrive's hidden `.<GUID>` folder marker, Google Drive's `.tmp.drivedownload` and `.tmp.driveupload`
- Homebase's own: `.hbsync` and `.hbsync-shared`
- anything `.hbsync/ignore` names

## Moving a user off another cloud drive

Follow [MIGRATING-FROM-ONEDRIVE.md](MIGRATING-FROM-ONEDRIVE.md). Read it **before** taking any step. The order of steps matters, and getting it wrong creates thousands of duplicate files.

On Windows, an agent that runs inside an app package (the Claude desktop app is one) can't change the user's registry: its changes look done and never reach Windows. The playbook's step 9 says what to do instead.
