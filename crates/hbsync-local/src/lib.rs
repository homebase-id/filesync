//! Local observation: what is on disk, and what changed since the last look.
//!
//! All sources (the walk, the OS change journals, the live watcher; File Provider later) end in
//! the same place: `local` rows in the state DB plus the dirty set.

mod filter;
pub mod journal;
pub mod layout;
mod marker;
pub mod scan;
pub mod shares;
mod walk;
mod watch;

pub use filter::{
    Filter, FilterError, SkippedRule, Verdict, is_junk, is_state_dir, state_dir_key, top_key,
};
pub use hbsync_types::activity::OnDisk;
pub use journal::{CatchUp, ChangeJournal, Tier, catch_up, open_journal};
pub use layout::IGNORE_FILE;
pub use marker::Marker;
pub use scan::{
    ENTRIES_PER_FOLDER, ScanOptions, ScanReport, Settle, Young, look_again, rescan, rescan_dirs,
    rescan_entries, scan,
};
pub use walk::{SkipReason, WalkEvent, Walker, count};
#[cfg(feature = "testkit")]
pub use watch::testkit as watch_testkit;
pub use watch::{Bell, Debounce, Feed, Feeds, LocalObserver};

/// The client's own folder at the top of the sync root (its marker, ignore rules, temp files,
/// what is aside for a moment). Never synced. The state DB is the account's, elsewhere.
pub const STATE_DIR: &str = ".hbsync";
