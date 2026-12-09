//! Platform-independent core of the Tern Markdown editor.
//!
//! This crate has no UI dependencies: it owns the text buffer, selection,
//! undo history, file I/O, and Markdown analysis. The `tern` app crate renders
//! it with GPUI. Keeping the split strict means editing behavior is fully
//! unit-testable and portable to other platforms later.

pub mod buffer;
pub mod document;
pub mod history;
pub mod live;
pub mod markdown;
pub mod recovery;
pub mod search;
pub mod table;

pub use buffer::Buffer;
pub use document::{Document, SaveError, Selection};
pub use history::EditKind;
pub use recovery::{CopyReason, Draft, Recovered, RecoveryScan, RecoverySlot, RecoveryStore};

/// A child holds a copy of every descriptor open when it was spawned until it
/// execs, and with it any `flock` on them, so a recovery session dropped in
/// that window still looks running to the next scan. std's `Command` can't
/// spawn with `POSIX_SPAWN_CLOEXEC_DEFAULT`, so tests spawn holding this for
/// writing, and a session closes its lock holding it for reading.
#[cfg(test)]
static SPAWNING: std::sync::RwLock<()> = std::sync::RwLock::new(());

#[cfg(all(test, target_os = "macos"))]
fn spawning<T>(spawn: impl FnOnce() -> T) -> T {
    let _spawning = SPAWNING
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    spawn()
}
