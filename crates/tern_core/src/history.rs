//! Undo/redo with typing coalescing.

use std::ops::Range;
use std::time::{Duration, Instant};

use crate::Selection;

/// How long a pause in typing starts a new undo step.
pub const COALESCE_WINDOW: Duration = Duration::from_millis(800);

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Edit {
    /// Range in the document *before* the edit.
    pub range: Range<usize>,
    pub old_text: String,
    pub new_text: String,
}

impl Edit {
    /// The range the new text occupies after the edit is applied.
    pub fn new_range(&self) -> Range<usize> {
        self.range.start..self.range.start + self.new_text.len()
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum EditKind {
    /// Single-character typing; consecutive ones coalesce.
    Typing,
    /// Backspace/delete; consecutive ones coalesce.
    Deleting,
    /// Anything else (paste, cut, newline, formatting): always its own step.
    Other,
}

#[derive(Clone, Debug)]
pub struct Transaction {
    pub edits: Vec<Edit>,
    pub selection_before: Selection,
    pub selection_after: Selection,
    kind: EditKind,
    last_edit_at: Instant,
}

#[derive(Default, Debug)]
pub struct History {
    undo: Vec<Transaction>,
    redo: Vec<Transaction>,
    /// Set to break coalescing, e.g. after the cursor is moved explicitly.
    sealed: bool,
}

impl History {
    pub fn record(
        &mut self,
        edit: Edit,
        kind: EditKind,
        selection_before: Selection,
        selection_after: Selection,
        now: Instant,
    ) {
        self.redo.clear();
        if !self.sealed
            && kind != EditKind::Other
            && let Some(last) = self.undo.last_mut()
            && last.kind == kind
            && now.duration_since(last.last_edit_at) < COALESCE_WINDOW
            && last.selection_after == selection_before
        {
            last.edits.push(edit);
            last.selection_after = selection_after;
            last.last_edit_at = now;
            return;
        }
        self.sealed = false;
        self.undo.push(Transaction {
            edits: vec![edit],
            selection_before,
            selection_after,
            kind,
            last_edit_at: now,
        });
    }

    /// Prevent the next edit from merging into the previous step.
    pub fn seal(&mut self) {
        self.sealed = true;
    }

    pub fn pop_undo(&mut self) -> Option<Transaction> {
        let tx = self.undo.pop()?;
        self.redo.push(tx.clone());
        self.sealed = true;
        Some(tx)
    }

    pub fn pop_redo(&mut self) -> Option<Transaction> {
        let tx = self.redo.pop()?;
        self.undo.push(tx.clone());
        self.sealed = true;
        Some(tx)
    }

    pub fn can_undo(&self) -> bool {
        !self.undo.is_empty()
    }

    pub fn can_redo(&self) -> bool {
        !self.redo.is_empty()
    }
}
