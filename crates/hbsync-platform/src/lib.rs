//! Platform layer: hides how Windows, macOS and Linux differ.
//!
//! Pure rules (name legality, comparison keys, long paths) take the target [`Os`] as a
//! parameter so they are tested on every OS; code that calls into the OS is `cfg`-gated.

mod errors;
#[cfg(target_os = "macos")]
pub mod finder_sidebar;
pub mod fnv;
pub mod fskind;
pub mod host;
pub mod io;
pub mod journal;
pub mod listdir;
pub mod meta;
pub mod name;
pub mod nav_pane;
pub mod ops;
mod relpath;
pub mod tags;
pub mod user_dirs;
pub mod winpath;

pub use errors::{IoClass, classify};
pub use fskind::FsFamily;
pub use meta::{
    CHANGE_TIME_TELLS, EntryKind, FileId, Fingerprint, LocalMeta, executable_on_disk,
    holds_executable, nothing_there, stat, synced_executable,
};
pub use name::{NameIssue, Os, check_local_name, check_remote_name, name_key, nfc};
pub use relpath::RelPath;
