//! A folder at the top of Explorer's navigation pane (Windows), the way sync programs put theirs
//! there before Cloud Files: a shell folder in the user's `Software\Classes\CLSID` that opens
//! the folder, pinned to the pane, and hidden from the desktop. It isn't a sync root, so Explorer
//! shows no sync status on what is in it: a root's files that a program doesn't mark in sync all
//! show "Sync pending" (filesync #573).
//!
//! It is written by `reg.exe` outside the MSIX package: what a packaged app writes under
//! `HKCU` lands in the package's private hive, which Explorer never reads, `Software\Classes`
//! too; a process that breaks away from the package writes the real one (**[verified]** on
//! Windows 11, #573). An entry written so outlives an uninstall: it points at shell32 and the
//! folder, nothing of the package's.
//!
//! The registry text is made on every OS (tested); writing it is Windows'.

use crate::fnv::fnv1a64;

/// The shell's own folder class, which the entry is an instance of.
const FOLDER_CLASS: &str = "{0E5AAE11-A475-4c5b-AB00-C66DE400274E}";
const CLASSES: &str = r"HKEY_CURRENT_USER\Software\Classes\CLSID";
/// Where 32-bit programs (their Open and Save dialogs) look for it.
const CLASSES_32: &str = r"HKEY_CURRENT_USER\Software\Classes\Wow6432Node\CLSID";
const NAMESPACE: &str =
    r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Explorer\Desktop\NameSpace";
const HIDE_ON_DESKTOP: &str = r"HKEY_CURRENT_USER\Software\Microsoft\Windows\CurrentVersion\Explorer\HideDesktopIcons\NewStartPanel";

/// The entry's class id for `key` (what tells entries apart: the folder, its path lowercased),
/// in the form of a GUID (version 4 bits set), the same for the same key on every run.
pub fn class_id(key: &str) -> String {
    let a = fnv1a64(key.as_bytes());
    let b = fnv1a64(format!("nav-pane\0{key}").as_bytes());
    format!(
        "{{{:08X}-{:04X}-4{:03X}-{:04X}-{:012X}}}",
        a >> 32,
        (a >> 16) & 0xFFFF,
        a & 0xFFF,
        0x8000 | ((b >> 48) & 0x3FFF),
        b & 0xFFFF_FFFF_FFFF
    )
}

/// A string as a `.reg` file quotes it.
fn quoted(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', r"\\").replace('"', "\\\""))
}

/// The `.reg` text that adds the entry `class_id`, shown as `name` with `icon` (`<file>,<index>`),
/// opening `folder`; `shell32` is the full path of `shell32.dll`.
pub fn adding(class_id: &str, name: &str, folder: &str, icon: &str, shell32: &str) -> String {
    let (name, folder, icon, shell32) =
        (quoted(name), quoted(folder), quoted(icon), quoted(shell32));
    // The class, for 64-bit programs and for 32-bit ones (a 32-bit program's System32 holds
    // its own shell32).
    let class = |classes: &str| {
        let class = format!(r"{classes}\{class_id}");
        format!(
            "[{class}]\r\n@={name}\r\n\"System.IsPinnedToNameSpaceTree\"=dword:00000001\r\n\
         \"SortOrderIndex\"=dword:00000042\r\n\r\n\
         [{class}\\DefaultIcon]\r\n@={icon}\r\n\r\n\
         [{class}\\InProcServer32]\r\n@={shell32}\r\n\r\n\
         [{class}\\Instance]\r\n\"CLSID\"=\"{FOLDER_CLASS}\"\r\n\r\n\
         [{class}\\Instance\\InitPropertyBag]\r\n\"Attributes\"=dword:00000011\r\n\
         \"TargetFolderPath\"={folder}\r\n\r\n\
         [{class}\\ShellFolder]\r\n\"FolderValueFlags\"=dword:00000028\r\n\
         \"Attributes\"=dword:f080004d\r\n\r\n"
        )
    };
    format!(
        // The pane's key last: ensure() takes the entry for there once it is.
        "Windows Registry Editor Version 5.00\r\n\r\n{}{}\
         [{HIDE_ON_DESKTOP}]\r\n\"{class_id}\"=dword:00000001\r\n\r\n\
         [{NAMESPACE}\\{class_id}]\r\n@={name}\r\n",
        class(CLASSES),
        class(CLASSES_32)
    )
}

/// The `.reg` text that removes the entry `class_id` (nothing where it isn't there).
pub fn removing(class_id: &str) -> String {
    format!(
        "Windows Registry Editor Version 5.00\r\n\r\n\
         [-{CLASSES}\\{class_id}]\r\n\r\n\
         [-{CLASSES_32}\\{class_id}]\r\n\r\n\
         [-{NAMESPACE}\\{class_id}]\r\n\r\n\
         [{HIDE_ON_DESKTOP}]\r\n\"{class_id}\"=-\r\n"
    )
}

#[cfg(windows)]
pub use os::{ensure, remove};

#[cfg(windows)]
mod os {
    use std::os::windows::ffi::OsStrExt;
    use std::path::{Path, PathBuf};

    use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, WAIT_OBJECT_0};
    use windows_sys::Win32::System::Registry::{HKEY_CURRENT_USER, RRF_RT_REG_SZ, RegGetValueW};
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CreateProcessW, DeleteProcThreadAttributeList,
        EXTENDED_STARTUPINFO_PRESENT, GetExitCodeProcess, INFINITE,
        InitializeProcThreadAttributeList, PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY,
        PROCESS_INFORMATION, STARTUPINFOEXW, UpdateProcThreadAttribute, WaitForSingleObject,
    };
    use windows_sys::Win32::System::WindowsProgramming::PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_ENABLE_PROCESS_TREE;
    use windows_sys::Win32::UI::Shell::{SHCNE_ASSOCCHANGED, SHCNF_IDLIST, SHChangeNotify};

    use super::{CLASSES, NAMESPACE, adding, removing};

    /// Puts the entry `class_id`, shown as `name` with the icon file `icon`, opening `folder`,
    /// in the pane, unless it is there as that already; the `.reg` text goes through a file
    /// of its own in the folder `scratch`. True when it wrote it.
    pub fn ensure(
        class_id: &str,
        name: &str,
        folder: &Path,
        icon: &Path,
        scratch: &Path,
    ) -> std::io::Result<bool> {
        let (folder, icon) = (
            folder.display().to_string(),
            format!("{},0", icon.display()),
        );
        let class = format!(r"{CLASSES}\{class_id}");
        let same = |a: Option<String>, b: &str| a.is_some_and(|a| a.eq_ignore_ascii_case(b));
        // The pane's key too: it is written last, and an import that stopped before it left
        // a class that shows nowhere.
        let there = || {
            same(
                value(
                    &format!(r"{class}\Instance\InitPropertyBag"),
                    Some("TargetFolderPath"),
                ),
                &folder,
            ) && same(value(&format!(r"{class}\DefaultIcon"), None), &icon)
                && value(&format!(r"{NAMESPACE}\{class_id}"), None).is_some()
        };
        if there() {
            return Ok(false);
        }
        let shell32 = system32().join("shell32.dll");
        let text = adding(
            class_id,
            name,
            &folder,
            &icon,
            &shell32.display().to_string(),
        );
        import(&text, scratch)?;
        // An exit code of 0 doesn't prove it (a cmd.exe a policy keeps from running anything
        // ends with 0 too): read back.
        if !there() {
            return Err(std::io::Error::other("reg import wrote no entry"));
        }
        Ok(true)
    }

    /// Takes the entry `class_id` out of the pane, where any of it is there (the `.reg` text
    /// through the folder `scratch`, as [`ensure`]'s).
    pub fn remove(class_id: &str, scratch: &Path) -> std::io::Result<()> {
        let class = value(&format!(r"{CLASSES}\{class_id}"), None);
        if class.is_some() || value(&format!(r"{NAMESPACE}\{class_id}"), None).is_some() {
            import(&removing(class_id), scratch)?;
        }
        Ok(())
    }

    fn wide(s: impl AsRef<std::ffi::OsStr>) -> Vec<u16> {
        s.as_ref().encode_wide().chain(Some(0)).collect()
    }

    /// A string value (`None`: the default one) of the key `key` (`HKEY_CURRENT_USER\…`), as
    /// the registry has it (`None` where it hasn't). Read from inside a package too: its
    /// private hive holds nothing of the entry, which is only ever written outside it.
    fn value(key: &str, name: Option<&str>) -> Option<String> {
        let key = wide(key.trim_start_matches(r"HKEY_CURRENT_USER\"));
        let name = name.map(wide);
        let name_ptr = name.as_ref().map_or(std::ptr::null(), |n| n.as_ptr());
        // The longest path Windows has, and its NUL.
        let mut buf = vec![0u16; 32_768];
        let mut bytes = (buf.len() * 2) as u32;
        // SAFETY: NUL-terminated key and value names; `buf` holds `bytes` bytes.
        let status = unsafe {
            RegGetValueW(
                HKEY_CURRENT_USER,
                key.as_ptr(),
                name_ptr,
                RRF_RT_REG_SZ,
                std::ptr::null_mut(),
                buf.as_mut_ptr().cast(),
                &mut bytes,
            )
        };
        if status != ERROR_SUCCESS {
            return None;
        }
        buf.truncate((bytes as usize / 2).saturating_sub(1));
        String::from_utf16(&buf).ok()
    }

    /// Imports the `.reg` text `text` through a file in `scratch` (written, then removed: a
    /// name of its own, as two imports may run at once, a start's and an unlinking's), with
    /// `reg.exe` run outside the MSIX package: started by a `cmd.exe` started with the
    /// desktop app policy that lets what it starts break away (it stays inside itself). The
    /// same from a program that isn't packaged. Then tells Explorer, so new windows show it.
    fn import(text: &str, scratch: &Path) -> std::io::Result<()> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let file = scratch.join(format!("nav-pane-{}-{n}.reg", std::process::id()));
        let file = file.as_path();
        // A .reg file is UTF-16 with its mark, so any name or path goes through as it is.
        let bytes: Vec<u8> = std::iter::once(0xFEFFu16)
            .chain(text.encode_utf16())
            .flat_map(u16::to_le_bytes)
            .collect();
        if let Err(e) = std::fs::write(file, bytes) {
            let _ = std::fs::remove_file(file);
            return Err(e);
        }
        let system = system32();
        let cmd = system.join("cmd.exe");
        // `/s`: the outer quotes go, the rest is taken as it is (no path holds a quote).
        let line = format!(
            "\"{}\" /d /s /c \"\"{}\" import \"{}\"\"",
            cmd.display(),
            system.join("reg.exe").display(),
            file.display()
        );
        let done = run_letting_children_out(&cmd, &line);
        let _ = std::fs::remove_file(file);
        if let code @ 1.. = done? {
            return Err(std::io::Error::other(format!(
                "reg import ended with {code}"
            )));
        }
        // SAFETY: no items, as SHCNE_ASSOCCHANGED wants.
        unsafe {
            SHChangeNotify(
                SHCNE_ASSOCCHANGED as i32,
                SHCNF_IDLIST,
                std::ptr::null(),
                std::ptr::null(),
            )
        };
        Ok(())
    }

    /// Runs `line` with `program`, no window, and lets the processes it starts run outside
    /// the MSIX package this one runs in (std's `Command` can't pass that attribute on stable
    /// Rust). Its exit code.
    fn run_letting_children_out(program: &Path, line: &str) -> std::io::Result<u32> {
        let program = wide(program);
        let mut line = wide(line);
        let mut size = 0usize;
        // SAFETY: a null list only asks for the size of a list of one attribute.
        unsafe { InitializeProcThreadAttributeList(std::ptr::null_mut(), 1, 0, &mut size) };
        // u64s: the list is aligned for pointers.
        let mut list = vec![0u64; size.div_ceil(8)];
        let attributes = list.as_mut_ptr().cast();
        // SAFETY: `list` holds `size` bytes, aligned.
        if unsafe { InitializeProcThreadAttributeList(attributes, 1, 0, &mut size) } == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let policy: u32 = PROCESS_CREATION_DESKTOP_APP_BREAKAWAY_ENABLE_PROCESS_TREE;
        // SAFETY: the list was initialized above; `policy` lives until it is deleted, below.
        let set = unsafe {
            UpdateProcThreadAttribute(
                attributes,
                0,
                PROC_THREAD_ATTRIBUTE_DESKTOP_APP_POLICY as usize,
                (&policy as *const u32).cast(),
                size_of::<u32>(),
                std::ptr::null_mut(),
                std::ptr::null(),
            )
        } != 0;
        let mut info = STARTUPINFOEXW::default();
        info.StartupInfo.cb = size_of::<STARTUPINFOEXW>() as u32;
        info.lpAttributeList = attributes;
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: a NUL-terminated program, and a command line that is NUL-terminated and
        // writable, as CreateProcessW wants it; `info` holds the list initialized above.
        let started = set
            && unsafe {
                CreateProcessW(
                    program.as_ptr(),
                    line.as_mut_ptr(),
                    std::ptr::null(),
                    std::ptr::null(),
                    0,
                    EXTENDED_STARTUPINFO_PRESENT | CREATE_NO_WINDOW,
                    std::ptr::null(),
                    std::ptr::null(),
                    &info.StartupInfo,
                    &mut process,
                )
            } != 0;
        let error = std::io::Error::last_os_error();
        // SAFETY: initialized above, deleted once, not used after.
        unsafe { DeleteProcThreadAttributeList(attributes) };
        if !started {
            return Err(error);
        }
        let mut code = 1u32;
        // SAFETY: the handles CreateProcessW gave, each closed once, after its last use.
        // (No time limit: the file it reads goes only once it has ended.)
        let ended = unsafe {
            let ended = WaitForSingleObject(process.hProcess, INFINITE) == WAIT_OBJECT_0
                && GetExitCodeProcess(process.hProcess, &mut code) != 0;
            CloseHandle(process.hThread);
            CloseHandle(process.hProcess);
            ended
        };
        if !ended {
            return Err(std::io::Error::last_os_error());
        }
        Ok(code)
    }

    /// Windows' `System32` folder.
    fn system32() -> PathBuf {
        let root = std::env::var_os("SystemRoot").unwrap_or_else(|| r"C:\Windows".into());
        Path::new(&root).join("System32")
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        /// The whole round on this user's registry, through reg.exe as the tray does it
        /// (unpackaged here: the breakaway is asked for all the same), under a class id of
        /// its own that it takes away again.
        #[test]
        fn an_entry_is_written_once_and_taken_away() -> std::io::Result<()> {
            let dir = tempfile::tempdir()?;
            let folder = dir.path().join("Homebase 100% & Ann's");
            std::fs::create_dir_all(&folder)?;
            let icon = dir.path().join("icon.ico");
            let id = super::super::class_id(&format!("test {}", std::process::id()));
            struct Gone<'a>(&'a str, &'a Path);
            impl Drop for Gone<'_> {
                fn drop(&mut self) {
                    let _ = remove(self.0, self.1);
                }
            }
            let _gone = Gone(&id, dir.path());
            let target = |id: &str| {
                value(
                    &format!(r"{CLASSES}\{id}\Instance\InitPropertyBag"),
                    Some("TargetFolderPath"),
                )
            };
            assert!(
                ensure(&id, "Homebase test", &folder, &icon, dir.path())?,
                "written"
            );
            assert_eq!(target(&id), Some(folder.display().to_string()));
            assert!(
                value(&format!(r"{NAMESPACE}\{id}"), None).is_some(),
                "in the pane"
            );
            assert!(
                !ensure(&id, "Homebase test", &folder, &icon, dir.path())?,
                "there"
            );
            remove(&id, dir.path())?;
            assert_eq!(target(&id), None);
            assert!(value(&format!(r"{NAMESPACE}\{id}"), None).is_none());
            remove(&id, dir.path())?;
            let left: Vec<_> = std::fs::read_dir(dir.path())?
                .flatten()
                .filter(|e| e.path().extension().is_some_and(|x| x == "reg"))
                .collect();
            assert!(left.is_empty(), "no .reg file left");
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_class_id_is_a_guid_of_its_key() {
        let id = class_id(r"c:\users\anna\homebase");
        assert_eq!(id, class_id(r"c:\users\anna\homebase"), "the same each run");
        assert_ne!(id, class_id(r"d:\homebase"));
        let parts: Vec<&str> = id.trim_matches(['{', '}']).split('-').collect();
        assert_eq!(
            parts.iter().map(|p| p.len()).collect::<Vec<_>>(),
            [8, 4, 4, 4, 12]
        );
        assert!(id.starts_with('{') && id.ends_with('}'));
        assert!(parts.concat().bytes().all(|b| b.is_ascii_hexdigit()));
        assert!(parts[2].starts_with('4'), "version 4");
        assert!(
            matches!(parts[3].as_bytes()[0], b'8' | b'9' | b'A' | b'B'),
            "variant"
        );
    }

    /// What the try on Windows wrote (#573), with paths and names quoted as `.reg` files do.
    #[test]
    fn the_entry_opens_the_folder_from_the_pane() {
        let text = adding(
            "{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}",
            "Homebase",
            r#"C:\Users\Ann "A" Ø\Homebase"#,
            r"C:\Users\Ann\AppData\Local\Homebase Filesync\homebase-0123.ico,0",
            r"C:\Windows\System32\shell32.dll",
        );
        assert!(text.starts_with("Windows Registry Editor Version 5.00\r\n\r\n"));
        let class =
            r"[HKEY_CURRENT_USER\Software\Classes\CLSID\{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}";
        for line in [
            format!(
                "{class}]\r\n@=\"Homebase\"\r\n\"System.IsPinnedToNameSpaceTree\"=dword:00000001"
            ),
            format!(
                "{class}\\DefaultIcon]\r\n@=\"C:\\\\Users\\\\Ann\\\\AppData\\\\Local\\\\Homebase Filesync\\\\homebase-0123.ico,0\""
            ),
            format!("{class}\\Instance]\r\n\"CLSID\"=\"{{0E5AAE11-A475-4c5b-AB00-C66DE400274E}}\""),
            "\"TargetFolderPath\"=\"C:\\\\Users\\\\Ann \\\"A\\\" Ø\\\\Homebase\"".into(),
            "\"Attributes\"=dword:f080004d".into(),
            r"[HKEY_CURRENT_USER\Software\Classes\Wow6432Node\CLSID\{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}\Instance\InitPropertyBag]".into(),
            r"Explorer\Desktop\NameSpace\{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}]".into(),
            "NewStartPanel]\r\n\"{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}\"=dword:00000001\r\n"
                .into(),
        ] {
            assert!(text.contains(&line), "{line}\nnot in\n{text}");
        }
    }

    #[test]
    fn removing_takes_all_of_it_away() {
        let text = removing("{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}");
        assert!(text.contains(
            r"[-HKEY_CURRENT_USER\Software\Classes\CLSID\{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}]"
        ));
        assert!(
            text.contains(r"Explorer\Desktop\NameSpace\{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}]")
        );
        assert!(text.contains(
            r"[-HKEY_CURRENT_USER\Software\Classes\Wow6432Node\CLSID\{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}]"
        ));
        assert!(text.contains("\"{1CA3FEA8-33E8-43EC-8C89-1294C5C06717}\"=-\r\n"));
        assert!(!text.contains("dword"));
    }
}
