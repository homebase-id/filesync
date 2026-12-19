# Moving from OneDrive to Homebase Drive (Windows)

A step-by-step playbook, based on a real migration: about 11,000 files and 91 GB, mostly photos and video.
It's written for both people and AI agents. The commands are PowerShell.

## How it fits together

- **Desktop, Documents, Pictures, Music and Videos** stay where Windows keeps them (`C:\Users\<you>\…`). Homebase Drive syncs them **in place**, so you don't copy them anywhere. Downloads can be synced too, but it's not recommended.
- **Everything else you had in OneDrive** goes into the Homebase folder, `%USERPROFILE%\Homebase`.
- **Homebase Drive won't sync a folder that OneDrive (or iCloud) is still syncing.** OneDrive's backup of that folder has to be off first.
- **Homebase has no cloud-only files.** Everything it syncs is on the PC in full, so the PC needs the disk space for all of it.

## The three traps

1. **Most OneDrive files are not on the PC.** With Files On-Demand, files are usually cloud-only placeholders. They can only be read while OneDrive is running and signed in. Copy one while OneDrive is off and you get an error or an empty folder. In our case, 99% of the files were cloud-only.
2. **OneDrive moves files back by itself when you turn off folder backup.** Under *Settings → Sync and backup → Manage back up*, switching off Desktop/Documents/Pictures makes OneDrive move those files into `C:\Users\<you>\Desktop` and so on. If you've already copied them there, OneDrive saves its own versions next to yours as `name - Copy.ext` (Danish: `name - Kopi.ext`). Result: every file twice. **Let OneDrive do this move. Don't copy them yourself.**
3. **Moving files out of the OneDrive folder deletes them from OneDrive online.** They go to OneDrive's online recycle bin, which keeps them for about 30 days. From that moment the PC may hold the only copy, until Homebase has synced it.

## Steps

### 1. Look before changing anything
Run this to see where Windows' own folders point:

```powershell
Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders'
```

OneDrive paths mean "Known Folder Move" is on. Note every value containing `OneDrive`, including GUID entries. Camera Roll (`{AB5FB87B-...}`, `{767E6811-...}`) and Screenshots (`{B7BEDE81-...}`) are easy to miss.

Also check:
- **Free disk space.** You need room for everything, plus some.
- **Cloud-only count and size.** A file is cloud-only if its attributes include `0x400000` (RECALL_ON_DATA_ACCESS), `0x40000` (RECALL_ON_OPEN) or `0x1000` (OFFLINE).

### 2. Download everything
Start OneDrive and make sure it shows "up to date". Then pin the folders, which is the same as right-click → *Always keep on this device*:

```powershell
attrib +P -U "$env:OneDrive\Pictures"
attrib +P -U "$env:OneDrive\Pictures\*" /S /D
```

Do the same for Desktop, Documents and every other folder you're keeping. Wait until the cloud-only count is **0**. Large photo libraries can take hours, so keep the PC awake.

### 3. Bring Desktop, Documents and Pictures home
In OneDrive: *Settings → Sync and backup → Manage back up*. Switch off each folder, and let OneDrive move the files back to `C:\Users\<you>\…`. **Don't copy anything yourself.** Then check the counts.

### 4. Check that every redirect is gone
Run the step 1 command again. Nothing should contain `OneDrive`. Fix leftovers, usually Camera Roll, by pointing them at the matching folder under `%USERPROFILE%\Pictures`. For example:

```powershell
Set-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders' -Name '{767E6811-49CB-4273-87C2-20F355E1085B}' -Value '%USERPROFILE%\Pictures\Camera Roll' -Type ExpandString
```

**An AI agent can't always make this change itself:** see "The user's registry, from inside an app" in step 9. Give the user the command to run in their own PowerShell window.

### 5. Turn on Homebase sync for those folders
Tray menu → **"Set up this computer…"** → **Sync** next to Desktop, Documents, Pictures, and Music and Videos if wanted. They are synced where they are. If the page says another app syncs a folder, step 4 isn't done for it.

### 6. Everything else in OneDrive
Folders and loose files at the top of `%OneDrive%` are not part of Known Folder Move. Download them (step 2), then **copy** them into `%USERPROFILE%\Homebase`. Skip these:
- `Desktop`, `Documents` and `Pictures` (handled in steps 3–5)
- the empty `Apps` folder
- hidden `.<GUID>` system folders
- `Personal Vault.lnk`

**Personal Vault** only opens when the user unlocks it. The user has to copy anything in it by hand.

**Already copied Documents or Pictures into the Homebase folder?** That works too: they're then ordinary folders inside it. But then don't *also* switch on in-place sync for them in step 5, or every file exists twice.

### 7. Verify, then clean up
- Wait for the tray to say **"Up to date"**. That means this PC and your Homebase cloud agree. It doesn't mean other devices have downloaded the files yet. An agent can read the same status for every synced folder. Windows 10 doesn't start `hbsync.exe` where it is installed ("Access is denied"), so copy it out and run the copy, for reading only:
  `$hbsync = "$env:TEMP\hbsync.exe"; Copy-Item "$((Get-AppxPackage *HomebaseFilesync*).InstallLocation)\hbsync.exe" $hbsync -Force -ErrorAction Stop; & $hbsync status`
- Compare file counts and total bytes, source vs. destination. Homebase never syncs some files (`desktop.ini`, `Thumbs.db`, Office `~$*` temp files and others; the list is in [AGENTS.md](AGENTS.md)), so its counts can be a few lower than Windows'.
- **Duplicates:** compare each `- Copy`/`- Kopi` file with its original by hash. Only remove ones that are identical.
- **Large deletes:** move them to a holding folder, not the Recycle Bin. If a large delete happens inside a synced folder, Homebase holds it until you confirm in the tray ("Review N deletions…").
- Leave the OneDrive copies alone until the tray says "Up to date" and you've opened a few files from your Homebase cloud on another device.

### 8. Uninstall OneDrive
You don't have to wait for Homebase to finish uploading. Uninstalling OneDrive deletes nothing, neither on the PC nor at onedrive.live.com, and Homebase doesn't need OneDrive. Check these three things first, because afterwards they can only be reached on the web:
- **Personal Vault.** Unlock it and copy out anything you want to keep. Its contents are never part of the normal folder.
- **Folders never synced to this PC.** OneDrive can sync just some folders ("Choose folders"). To check, look in the settings file:
  `Select-String -Path "$env:LOCALAPPDATA\Microsoft\OneDrive\settings\Personal\*.ini" -Pattern 'exclu'`
  Only a generic `FilenameExclusionList` line means nothing was left out. If anything was, download it from onedrive.live.com.
- **OneNote notebooks.** A `<name> Notebook.url` file in Documents is only a link. The notebook lives in OneDrive online and doesn't move with the files. Uninstalling OneDrive doesn't affect it. Moving it is a separate export.

Then quit OneDrive and run its own uninstaller:

```powershell
# Find the uninstaller first: installed for one user, for all users, or with Windows itself.
$places = "$env:LOCALAPPDATA\Microsoft\OneDrive", "$env:ProgramFiles\Microsoft OneDrive", "${env:ProgramFiles(x86)}\Microsoft OneDrive"
$setup = Get-ChildItem $places -Recurse -Filter OneDriveSetup.exe -ErrorAction SilentlyContinue | Select-Object -First 1
if (-not $setup) { $setup = Get-Item "$env:SystemRoot\System32\OneDriveSetup.exe", "$env:SystemRoot\SysWOW64\OneDriveSetup.exe" -ErrorAction SilentlyContinue | Select-Object -First 1 }
if (-not $setup) { throw "OneDriveSetup.exe not found: uninstall OneDrive from Windows' Settings > Apps instead" }
$od = Get-Process OneDrive -ErrorAction SilentlyContinue | Select-Object -First 1
if ($od) { & $od.Path /shutdown }
Start-Process $setup.FullName -ArgumentList '/uninstall' -Wait
```

In our migration OneDrive was installed for one user (the first place); the other places are where OneDrive is known to be when it is installed for all users, and were not tried.

We used `OneDriveSetup.exe /uninstall` rather than `winget uninstall Microsoft.OneDrive`, because winget may first ask to accept source terms.

**The uninstaller is not enough on current Windows 11.** Recent OneDrive versions (seen with 26.x on 25H2) also install an app package, `Microsoft.OneDriveSync`, and `/uninstall` leaves it registered. Remove it too:

```powershell
Get-AppxPackage *OneDriveSync* | Remove-AppxPackage
```

**What else stays behind:**
- the `C:\Users\<you>\OneDrive` folder and every downloaded file in it
- a "OneDrive" entry with a blank icon in Explorer's sidebar, the user environment variables `OneDrive` and `OneDriveConsumer` (they still point to that folder), and OneDrive's program folder (step 9 clears all three)

Delete nothing at onedrive.live.com until step 7 is done.

### 9. Retire the old OneDrive folder and its links
Do this only **after** OneDrive is uninstalled *and* Homebase is fully synced: the tray says "Up to date" (step 7), and the copy's `status --json` shows `"state": "idle"`, `"pending": 0`, `"error": null` and `"held_deletes": null` for every folder:

`$hbsync = "$env:TEMP\hbsync.exe"; Copy-Item "$((Get-AppxPackage *HomebaseFilesync*).InstallLocation)\hbsync.exe" $hbsync -Force -ErrorAction Stop; & $hbsync status --json`

`pending` and `error` alone are not enough: both also read so while a sync is still starting or running. (The `done` figure only covers the last sync run, so it's not a total.) While OneDrive is still running, removing its folder counts as deleting your files, and the deletion syncs to OneDrive online.

**1. Find what still points to OneDrive.** In our migration, the only hits were:
- **Quick Access:** 3 pinned folders, plus "frequent folders" that Windows adds by itself. Removing one frequent folder makes Windows promote the next, so repeat until none are left. Use the item's *Remove from Quick Access* verb (Danish: *Fjern fra Hurtig adgang*). `unpinfromhome` didn't work for frequent folders whose target no longer exists. Then pin the new location with `pintohome`.
- **A leftover shortcut** OneDrive drops into Documents: `Shortcut to Documents (OneDrive - Personal).lnk` (Danish: `Genvej til Dokumenter (OneDrive - Personligt).lnk`). Recycle it.
- **The user environment variables** `OneDrive` and `OneDriveConsumer`. Uninstalling doesn't remove them. The cleanup command in part 3 clears them.

Places worth scanning that were clean for us:
- `.lnk` and `.url` files in Desktop, Documents, the Start menu (user and all users), Quick Launch/taskbar, SendTo and Links
- `%APPDATA%\Microsoft\Windows\Libraries\*.library-ms`
- `HKCU\Software\Microsoft\Office` (skip the MRU/recent keys)
- the Chrome/Edge `Preferences` value `default_directory`, and the Firefox `prefs.js` setting `download.dir`

**Leave alone:** `<name> Notebook.url` (an online OneNote link, still valid) and Windows' recent-items entries (they drop off by themselves).

Path mapping for anything you repoint:
- `OneDrive\Desktop|Documents|Pictures\…` → `%USERPROFILE%\Desktop|Documents|Pictures\…`
- everything else, `OneDrive\X` → `%USERPROFILE%\Homebase\X`

**2. Rename the folder** so nothing saves there by mistake, and so any link we missed fails loudly instead of quietly writing to the old place:

```powershell
Rename-Item "$env:USERPROFILE\OneDrive" 'OneDrive (old - use Homebase)'
```

**3. Remove OneDrive from Explorer's sidebar.** OneDrive's uninstaller leaves its sidebar registration behind: a **"OneDrive" entry with a blank white icon** under Home and Gallery. It shows an error when clicked, and right-clicking offers no way to remove it. Users rightly read that as "OneDrive is still here". Two keys in the user's registry cause it (the first two below).

**The user runs this cleanup command** in their own PowerShell window: Start → type *PowerShell* → Enter, no admin needed. It removes the sidebar registration, the leftover environment variables and OneDrive's other leftover user settings, lists any Windows folder still pointing into OneDrive, then restarts Explorer:

```powershell
$keys = 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace\{018D5C66-4533-4307-9B53-224DE2ED1FE6}',
        'HKCU:\Software\Classes\CLSID\{018D5C66-4533-4307-9B53-224DE2ED1FE6}',
        'HKCU:\Software\Classes\WOW6432Node\CLSID\{018D5C66-4533-4307-9B53-224DE2ED1FE6}',
        'HKCU:\Software\Microsoft\OneDrive',
        'HKCU:\Software\Classes\grvopen'
foreach ($k in $keys) { if (Test-Path $k) { Remove-Item $k -Recurse -Force; "Removed $k" } }
Remove-ItemProperty 'HKCU:\Environment' -Name OneDrive, OneDriveConsumer -ErrorAction SilentlyContinue
Remove-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\StorageProviderStatus' -Name OneDrive -ErrorAction SilentlyContinue
Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' | ForEach-Object { $_.PSObject.Properties | Where-Object { $_.Name -like 'Uninstall *' -and $_.Value -like '*Microsoft\OneDrive*' } | ForEach-Object { Remove-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Run' -Name $_.Name; "Removed startup entry $($_.Name)" } }
"Still pointing into OneDrive:"; (Get-ItemProperty 'HKCU:\Software\Microsoft\Windows\CurrentVersion\Explorer\User Shell Folders').PSObject.Properties | Where-Object { "$($_.Value)" -match 'OneDrive' } | ForEach-Object { "  $($_.Name) = $($_.Value)" }
Stop-Process -Name explorer -Force; Start-Sleep 3; if (-not (Get-Process explorer -ErrorAction SilentlyContinue)) { Start-Process explorer.exe }
```

If it lists anything under "Still pointing into OneDrive", repoint that value (see step 4).

Seen on Windows 11 25H2 (ARM64): once the first two keys were really gone from the user's registry and Explorer had restarted, the entry was gone. Only for a personal OneDrive: a work or school OneDrive registers under other ids.

> **The user's registry, from inside an app.** An AI agent that runs inside a Windows app package (the Claude desktop app is one) must not change the user's registry (`HKCU`) with its own commands. Its commands, and the admin processes they start, get a **filtered view of `HKCU`**: keys that Explorer sees can be invisible to the agent, and a delete or change often lands in the app's private copy only. On the PC we migrated, every `HKCU` change the agent made looked successful to it and never reached the real registry: the sidebar keys, the environment variables and the Camera Roll path. File changes, removing an app package, Quick Access changes (made through Explorer) and `HKLM` policy writes did take effect.
>
> **So:** write the command and have the user paste it into **their own PowerShell window**, which reaches the real registry. That is much faster than walking them through Registry Editor, whose *Find* takes hours. Confirm the result from the user's side (the command's output, a screenshot), never from your own view. If you can't tell what Explorer reads, a Process Monitor trace (Sysinternals) of Explorer restarting shows it.

**OneDrive's leftover program folder** `%LOCALAPPDATA%\Microsoft\OneDrive` can go too. Windows keeps starting parts of it (`FileCoAuth.exe`, and Explorer loads `FileSyncShell64.dll`), so it stays locked. Renaming each file first works, because Windows allows renaming files that are in use. Then stop `explorer`, `FileCoAuth` and `UserOOBEBroker`, and delete the folder.

These did **not** remove the sidebar entry on their own, so don't spend time on them:
- setting `System.IsPinnedToNameSpaceTree = 0`
- the machine-wide policy below
- resetting Explorer's saved sidebar state (`Modules\NavPane\ExpandedState`)

**Optional: keep Windows from reinstalling OneDrive.** A machine-wide policy does it. It turns OneDrive off for **every** user of the PC, so it is the owner's decision, and it needs one admin approval:

```powershell
$cmd = "New-Item 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\OneDrive' -Force | Out-Null; " +
       "New-ItemProperty 'HKLM:\SOFTWARE\Policies\Microsoft\Windows\OneDrive' -Name DisableFileSyncNGSC -Value 1 -PropertyType DWord -Force | Out-Null"
Start-Process powershell.exe -Verb RunAs -ArgumentList '-NoProfile','-Command',$cmd -Wait
```

To undo it, delete the `DisableFileSyncNGSC` value.

**Also move the wallpaper out of OneDrive.** Windows keeps the wallpaper's path per virtual desktop, under `HKCU\…\Explorer\VirtualDesktops\Desktops\{…}\Wallpaper`, and in `HKCU\Control Panel\Desktop\WallPaper`. If the picture lived in OneDrive, that path breaks once the old folder is renamed or deleted. It's easy to miss, because Windows usually keeps showing a cached copy for a while. Copy the picture somewhere that stays (`Pictures` is the best place, because Homebase syncs it), then pick it again in *Settings → Personalization → Background*, on each virtual desktop that showed it.

**4. Let the user decide when to delete it.** A few weeks later is sensible, once nothing has turned out to be missing. It holds exactly what's already in Homebase, so this is the user's call, never an agent's cleanup.

## Things that look wrong but aren't
- **"91 GB" vs "84.5 GB" for the same files.** It's decimal GB vs. binary GiB, not missing data.
- **Upload stuck at 44 of 91 GB with 97% of files done.** The last files are the big videos (0.5–2.7 GB each).
- **A few extra files after the move.** They're usually `desktop.ini`, or a shortcut OneDrive leaves behind (`Shortcut to Documents (OneDrive - Personal).lnk`). Safe to delete.
- **Files over 50 GB** can't be synced. Homebase's limit is 50 GB per file.

## Worth knowing
On the machine we migrated, OneDrive used about 2.6 GB of RAM. Homebase Drive used about 15 MB when idle. (Measured once, on that PC.)
