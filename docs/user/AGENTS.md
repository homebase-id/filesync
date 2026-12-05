# Homebase Drive: notes for AI agents

For any agent working in a user's Homebase folder (`%USERPROFILE%\Homebase` on Windows, `~/Homebase` elsewhere, unless the user chose another; `hbsync status` names it) or in a folder Homebase Drive syncs in place.
Everything there is synced to the user's Homebase cloud and their other devices. A change there is a change everywhere.

## Rules

- **`.hbsync\` is off limits**, except `.hbsync\ignore`, which belongs to the user. It uses gitignore syntax and applies to this computer only. Adding a file to it removes the file from the Homebase cloud and keeps it only on this computer, so only edit it when the user asks.
- **Never delete to free space or "clean up"** without the user's explicit OK, naming what goes. Deletes sync to every device.
- **Never confirm a held delete.** When one sync would remove more than 50 files *and* more than 25% of the synced files (or every file), Drive holds it until the user confirms in the tray ("Review N deletions…"). That confirmation is always the user's.
- **Prefer copy over move** when bringing files in from another sync service. Only remove the source after the copy is verified (count + size, and a hash for anything that looks like a duplicate).
- **Large local deletes: don't rely on the Windows Recycle Bin.** It has a size cap (often 5–15% of the drive). Anything past the cap permanently purges the user's *oldest* recycled items, silently. Move to a holding folder instead, and let the user delete it.
- **One file can be at most 50 GB.**

## Layout

- `.hbsync\`: sync state (hidden). Off limits, except `ignore`.
- `Desktops\<computer>\`: the Desktop of each *other* computer the user chose to sync, synced both ways. This computer's own Desktop is synced where it is and doesn't appear here.
- `Shared\<person>\`: what other people share with the user. Some of it is read-only.
- Everything else: the user's own folders and files.

Desktop, Documents, Pictures, Music and Videos don't have to be inside the Homebase folder: Drive can sync them where they are, each one the user switched on (tray → "Set up this computer…"). `hbsync status` lists every folder that is synced.

## Checking sync status

- **Synced files are ordinary, complete files.** There are no cloud-only placeholders and no per-file sync attribute.
- **Windows installer (MSIX):** `hbsync.exe` is installed but not on PATH. Call it by full path:
  `& "$((Get-AppxPackage *HomebaseFilesync*).InstallLocation)\hbsync.exe" status`
- **Linux, macOS and the Windows zip:** run `hbsync status` (or `status --json`, or `recent`). Exit status 3 means the daemon isn't running.
- **Agents only read.** Use `status`, `recent` and `deleted`. Setup changes stay with the user in the tray menu. Never confirm deletes or empty Recently deleted.
- **"Out of storage":** new and changed files wait and upload by themselves once there's room. Nothing is lost on the computer. Tell the user instead of retrying, since the fix is their Homebase plan.
- **What "Up to date" means:** this computer and the Homebase cloud agree. It does *not* mean another device has downloaded the files yet.

## Deleted files

A deleted file goes to **Recently deleted** in the Homebase cloud for 30 days, then it's gone for good. Restore it from the tray: *Recently deleted… → Restore*. Nothing deleted is kept on the computer.

## Never synced

These files are never synced, so Homebase's file counts will be lower than Windows':
- Windows: `desktop.ini`, `Thumbs.db`, `ehthumbs.db`, `$RECYCLE.BIN`, `System Volume Information`
- macOS: `.DS_Store`, `._*`
- Office temp files: `~$*`, `~*.tmp`
- LibreOffice locks: `.~lock.*#`
- vim swap files
- partial downloads: `*.crdownload`, `*.part`
- OneDrive's and Dropbox's own folder markers
- anything `.hbsync\ignore` names

## Moving a user off another cloud drive

Follow [MIGRATING-FROM-ONEDRIVE.md](MIGRATING-FROM-ONEDRIVE.md). Read it **before** taking any step. The order of steps matters, and getting it wrong creates thousands of duplicate files.
