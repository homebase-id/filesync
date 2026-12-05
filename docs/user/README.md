# Your Homebase Drive

Anything you put in your Homebase folder (`Homebase` in your home folder, unless you chose another) is kept in sync with your Homebase cloud and your other devices.

- **Add, edit, move or delete** files there like in any other folder. The change shows up everywhere.
- **Deleted files** go to *Recently deleted* in your Homebase cloud for 30 days. Restore them from the tray menu: *Recently deleted… → Restore*.
- **Big deletes wait for you.** If you delete a large share of your files at once, Homebase asks you to confirm in the tray ("Review N deletions…") before anything leaves your Homebase cloud.
- **Sync status:** the tray menu says "Up to date" or "N items waiting", in the line under your Homebase address.
- **Your Desktop, Documents and Pictures** can be synced where they are (tray → "Set up this computer…"). They don't move into the Homebase folder. Other computers' Desktops show up under `Desktops/`, and things people share with you under `Shared/`.
- **Leave the hidden `.hbsync` folder alone.** The one exception is `.hbsync/ignore`, which you can use to keep files on this computer only.

## Coming from OneDrive?

See [MIGRATING-FROM-ONEDRIVE.md](MIGRATING-FROM-ONEDRIVE.md). The short version:
1. Make sure everything is **downloaded** to your PC first. OneDrive often keeps files only in the cloud.
2. Turn off OneDrive's backup of Desktop, Documents and Pictures, and **let OneDrive move them back**. Don't copy them yourself as well.
3. Turn them on in Homebase (tray → "Set up this computer…"), and copy the rest of your OneDrive into the Homebase folder.
4. Keep your OneDrive copies until the tray says "Up to date" and you have opened a few files on another device.

## Using an AI assistant?

[AGENTS.md](AGENTS.md) tells AI agents how to work safely in the Homebase folder.

## Where these pages are

They come with Homebase Drive, in the folder it is installed in, and are replaced with each new version:
- Windows: `(Get-AppxPackage *HomebaseFilesync*).InstallLocation` in PowerShell (the zip: where you unpacked it)
- macOS: `Homebase Filesync.app/Contents/Resources`
- Linux: `/usr/lib/homebase/homebase-filesync` (the tarball: where you unpacked it)
