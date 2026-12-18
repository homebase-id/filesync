//! A folder in Finder's sidebar (macOS), under Favorites, the way sync programs put theirs
//! there before File Provider: through Launch Services' shared file list of favourites. Apple
//! deprecated that list (macOS 10.11) without a replacement and offers no other interface to the
//! sidebar; it still works for a program outside the sandbox (other tools rely on it as of macOS
//! 26: inferred, not verified here).

use std::ffi::c_void;
use std::io;
use std::path::Path;

use core_foundation::array::{CFArray, CFArrayRef};
use core_foundation::base::{CFAllocatorRef, CFType, CFTypeRef, TCFType, kCFAllocatorDefault};
use core_foundation::string::{CFString, CFStringRef};
use core_foundation::url::{CFURL, CFURLRef};

/// `LSSharedFileListRef`, `LSSharedFileListItemRef`: Core Foundation objects.
type ListRef = CFTypeRef;
type ItemRef = CFTypeRef;

const NO_USER_INTERACTION: u32 = 1;
const DO_NOT_MOUNT_VOLUMES: u32 = 2;

#[link(name = "CoreServices", kind = "framework")]
unsafe extern "C" {
    static kLSSharedFileListFavoriteItems: CFStringRef;
    static kLSSharedFileListItemLast: ItemRef;
    fn LSSharedFileListCreate(
        allocator: CFAllocatorRef,
        list_type: CFStringRef,
        options: CFTypeRef,
    ) -> ListRef;
    fn LSSharedFileListCopySnapshot(list: ListRef, seed: *mut u32) -> CFArrayRef;
    fn LSSharedFileListItemCopyResolvedURL(
        item: ItemRef,
        flags: u32,
        error: *mut *mut c_void,
    ) -> CFURLRef;
    fn LSSharedFileListInsertItemURL(
        list: ListRef,
        after: ItemRef,
        name: CFStringRef,
        icon: *const c_void,
        url: CFURLRef,
        properties_to_set: *const c_void,
        properties_to_clear: *const c_void,
    ) -> ItemRef;
    fn LSSharedFileListItemRemove(list: ListRef, item: ItemRef) -> i32;
}

/// The sidebar's favourites.
struct Favorites(CFType);

impl Favorites {
    fn open() -> io::Result<Self> {
        // SAFETY: a constant of the framework; no options.
        let list = unsafe {
            LSSharedFileListCreate(
                kCFAllocatorDefault,
                kLSSharedFileListFavoriteItems,
                std::ptr::null(),
            )
        };
        if list.is_null() {
            return Err(io::Error::other("Finder's sidebar list can't be opened"));
        }
        // SAFETY: a list just created, ours to release.
        Ok(Self(unsafe { CFType::wrap_under_create_rule(list) }))
    }

    fn list(&self) -> ListRef {
        self.0.as_CFTypeRef()
    }

    /// The items whose folder is `folder` (none, or more than one if added twice by hand).
    fn items_of(&self, folder: &Path) -> io::Result<Vec<CFType>> {
        let mut seed = 0;
        // SAFETY: a live list; the snapshot is ours to release.
        let snapshot = unsafe { LSSharedFileListCopySnapshot(self.list(), &mut seed) };
        if snapshot.is_null() {
            return Err(io::Error::other("Finder's sidebar list can't be read"));
        }
        // SAFETY: an array of items, ours to release.
        let items: CFArray<CFType> = unsafe { CFArray::wrap_under_create_rule(snapshot) };
        // The folder as written and as resolved (`/private`, links): no item's path is
        // resolved on the disk, as one on a mounted volume gone away could stall.
        let real = std::fs::canonicalize(folder).ok();
        Ok(items
            .iter()
            .filter(|item| {
                // SAFETY: an item of the list; the URL is ours to release. Not mounting
                // volumes, not asking the user: an item on an absent disk resolves to nothing.
                let url = unsafe {
                    LSSharedFileListItemCopyResolvedURL(
                        item.as_CFTypeRef(),
                        NO_USER_INTERACTION | DO_NOT_MOUNT_VOLUMES,
                        std::ptr::null_mut(),
                    )
                };
                !url.is_null()
                    // SAFETY: as above.
                    && unsafe { CFURL::wrap_under_create_rule(url) }
                        .to_path()
                        .is_some_and(|path| path == folder || Some(&path) == real.as_ref())
            })
            .map(|item| item.clone())
            .collect())
    }
}

/// Puts `folder` at the end of the sidebar's favourites as `name`, unless it is there: whether
/// it was put there (not if the user had it there already).
pub fn add(folder: &Path, name: &str) -> io::Result<bool> {
    let favorites = Favorites::open()?;
    if !favorites.items_of(folder)?.is_empty() {
        return Ok(false);
    }
    let url = CFURL::from_path(folder, true)
        .ok_or_else(|| io::Error::other("the folder's path isn't a URL"))?;
    let name = CFString::new(name);
    // SAFETY: a live list, the framework's constant for the end, a string and a URL; no icon
    // (Finder shows the folder's) and no properties. The item returned is ours to release.
    let item = unsafe {
        LSSharedFileListInsertItemURL(
            favorites.list(),
            kLSSharedFileListItemLast,
            name.as_concrete_TypeRef(),
            std::ptr::null(),
            url.as_concrete_TypeRef(),
            std::ptr::null(),
            std::ptr::null(),
        )
    };
    if item.is_null() {
        return Err(io::Error::other("Finder's sidebar didn't take the folder"));
    }
    // SAFETY: as above.
    drop(unsafe { CFType::wrap_under_create_rule(item) });
    Ok(true)
}

/// Takes `folder` out of the sidebar, if it is there.
pub fn remove(folder: &Path) -> io::Result<()> {
    let favorites = Favorites::open()?;
    let items = favorites.items_of(folder)?;
    for item in &items {
        // SAFETY: a live list and one of its items.
        let status = unsafe { LSSharedFileListItemRemove(favorites.list(), item.as_CFTypeRef()) };
        if status != 0 {
            return Err(io::Error::other(format!(
                "Finder's sidebar didn't let the folder go ({status})"
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Writes the account's real sidebar, so on CI only (a runner's): a folder of its own, taken
    /// away again.
    #[test]
    fn a_folder_is_added_once_and_taken_away() -> io::Result<()> {
        if std::env::var_os("CI").is_none() {
            return Ok(());
        }
        let dir = tempfile::tempdir()?;
        let folder = dir.path().join("Homebase sidebar test");
        std::fs::create_dir(&folder)?;
        struct Gone<'a>(&'a Path);
        impl Drop for Gone<'_> {
            fn drop(&mut self) {
                let _ = remove(self.0);
            }
        }
        let _gone = Gone(&folder);
        let count = || {
            Favorites::open()?
                .items_of(&folder)
                .map(|items| items.len())
        };
        assert_eq!(count()?, 0);
        assert!(add(&folder, "Homebase test")?);
        assert!(!add(&folder, "Homebase test")?, "already there");
        assert_eq!(count()?, 1, "added once");
        remove(&folder)?;
        assert_eq!(count()?, 0);
        remove(&folder)?;
        Ok(())
    }
}
