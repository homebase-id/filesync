//! The Cloud Files sync roots earlier versions registered (Windows), only to put the folder at
//! the top of Explorer's navigation pane. Inside a root Explorer shows a sync status on every
//! item, and these files, ordinary ones, all showed "Sync pending" for good (filesync #573): the
//! pane's entry is now a plain shell folder (`hbsync_platform::nav_pane`), and the roots go.
//! Listing and unregistering a packaged app's roots needs the MSIX's cloud files declaration
//! (`packaging/conveyor.conf`): without it listing fails and unregistering crashes.

use windows::Storage::Provider::StorageProviderSyncRootManager;
use windows::core::HSTRING;
use windows_sys::Win32::Foundation::{CloseHandle, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::ConvertSidToStringSidW;
use windows_sys::Win32::Security::{GetTokenInformation, TOKEN_QUERY, TOKEN_USER, TokenUser};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

const PROVIDER: &str = "HomebaseFilesync";

fn io(e: windows::core::Error) -> std::io::Error {
    std::io::Error::other(e.message())
}

/// Unregisters every sync root of ours this user has (of every identity and folder).
pub(crate) fn retire() -> std::io::Result<()> {
    if !StorageProviderSyncRootManager::IsSupported().map_err(io)? {
        return Ok(());
    }
    for id in ours(&prefix()?)? {
        tracing::info!("retiring the sync root {id}");
        StorageProviderSyncRootManager::Unregister(&HSTRING::from(id)).map_err(io)?;
    }
    Ok(())
}

/// Our sync roots of this user, by id.
fn ours(prefix: &str) -> std::io::Result<Vec<String>> {
    let mut found = Vec::new();
    for root in StorageProviderSyncRootManager::GetCurrentSyncRoots().map_err(io)? {
        let id = root.Id().map_err(io)?.to_string();
        if id.starts_with(prefix) {
            found.push(id);
        }
    }
    Ok(found)
}

/// `HomebaseFilesync!<user SID>!`: an id is this and an account, the form Windows asks for.
fn prefix() -> std::io::Result<String> {
    Ok(format!("{PROVIDER}!{}!", user_sid()?))
}

/// This user's SID, `S-1-5-21-…`.
fn user_sid() -> std::io::Result<String> {
    let mut token: HANDLE = std::ptr::null_mut();
    // SAFETY: the current process's pseudo handle; `token` is written on success.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return Err(std::io::Error::last_os_error());
    }
    let mut len = 0u32;
    // SAFETY: asks for the size only (no buffer).
    unsafe { GetTokenInformation(token, TokenUser, std::ptr::null_mut(), 0, &mut len) };
    // u64s: TOKEN_USER holds a pointer, so the buffer must be aligned for one.
    let mut buf = vec![0u64; (len as usize).div_ceil(8)];
    // SAFETY: `buf` holds `len` bytes; the token is closed once, here.
    let ok = unsafe {
        let ok = GetTokenInformation(token, TokenUser, buf.as_mut_ptr().cast(), len, &mut len);
        CloseHandle(token);
        ok
    };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    // SAFETY: filled in by GetTokenInformation as a TOKEN_USER, aligned (above); its SID
    // points into `buf`, which outlives this use. The string Windows allocates is
    // NUL-terminated and freed once, after it was copied.
    unsafe {
        let user = &*(buf.as_ptr() as *const TOKEN_USER);
        let mut text = std::ptr::null_mut();
        if ConvertSidToStringSidW(user.User.Sid, &mut text) == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sid = widestring::U16CStr::from_ptr_str(text).to_string_lossy();
        LocalFree(text.cast());
        Ok(sid)
    }
}
