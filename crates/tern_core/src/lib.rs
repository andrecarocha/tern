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
