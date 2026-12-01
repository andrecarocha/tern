//! Property: undo/redo never loses or corrupts text.
//!
//! Drives the real `Document` with generated command sequences (every editing
//! command a user can trigger, cursor moves, undo, redo, and a controllable
//! clock so typing coalescing both merges and splits) and checks after every
//! step that:
//!   1. undo immediately followed by redo restores the exact pre-undo text, and
//!      redo followed by undo restores the pre-redo text; the selection always
//!      stays inside the text on a char boundary (redo deliberately restores the
//!      caret to where the edit left it, not where the user later moved it);
//!   2. undoing until the history is empty yields the exact original text, and
//!      redoing that many steps yields the exact text before that undo run.
//!
//! Run: `cargo test -p tern_core undo_props` (PROPTEST_CASES raises the count).

use std::time::{Duration, Instant};

use proptest::prelude::*;

use super::{Document, Selection};
use crate::history::{COALESCE_WINDOW, EditKind};

#[derive(Clone, Debug)]
enum Op {
    Type(&'static str),
    Paste(String),
    Backspace,
    Delete,
    DeleteWordLeft,
    DeleteToLineStart,
    Newline,
    Tab,
    Indent(bool),
    ToggleWrap(&'static str),
    SetHeading(usize),
    InsertLink,
    MoveTo(usize, bool),
    Left(bool),
    Right(bool),
    SelectAll,
    /// The raw `edit_at` primitive with an arbitrary (possibly mid-char) range
    /// and an unclipped caret, which `edit_at` must clip (F1).
    RawEdit(usize, usize, String, EditKind),
    /// Pass time; `true` crosses the coalescing window.
    Wait(bool),
    Undo,
    Redo,
}

const PIECES: &[&str] = &[
    "a", "b", " ", "\n", "é", "👍🏽", "-", "*", "#", "|", "`", "1.",
];

fn piece() -> impl Strategy<Value = &'static str> {
    prop::sample::select(PIECES)
}

fn snippet() -> impl Strategy<Value = String> {
    prop::collection::vec(piece(), 0..6).prop_map(|v| v.concat())
}

fn kind() -> impl Strategy<Value = EditKind> {
    prop_oneof![
        Just(EditKind::Typing),
        Just(EditKind::Deleting),
        Just(EditKind::Other)
    ]
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        6 => piece().prop_map(Op::Type),
        1 => snippet().prop_map(Op::Paste),
        3 => Just(Op::Backspace),
        2 => Just(Op::Delete),
        1 => Just(Op::DeleteWordLeft),
        1 => Just(Op::DeleteToLineStart),
        2 => Just(Op::Newline),
        1 => Just(Op::Tab),
        1 => any::<bool>().prop_map(Op::Indent),
        1 => prop::sample::select(&["**", "*", "`", "~~"][..]).prop_map(Op::ToggleWrap),
        1 => (0usize..4).prop_map(Op::SetHeading),
        1 => Just(Op::InsertLink),
        2 => (0usize..64, any::<bool>()).prop_map(|(o, e)| Op::MoveTo(o, e)),
        1 => any::<bool>().prop_map(Op::Left),
        1 => any::<bool>().prop_map(Op::Right),
        1 => Just(Op::SelectAll),
        2 => (0usize..64, 0usize..8, snippet(), kind())
            .prop_map(|(s, l, t, k)| Op::RawEdit(s, s + l, t, k)),
        2 => any::<bool>().prop_map(Op::Wait),
        3 => Just(Op::Undo),
        2 => Just(Op::Redo),
    ]
}

struct Clock(Instant);

impl Clock {
    fn now(&self) -> Instant {
        self.0
    }
}

fn apply(doc: &mut Document, op: &Op, clock: &mut Clock) {
    match op {
        Op::Type(s) => {
            let range = doc.selection().range();
            let end = range.start + s.len();
            doc.edit_at(
                range,
                s,
                EditKind::Typing,
                Selection::cursor(end),
                clock.now(),
            );
        }
        Op::Paste(s) => doc.insert(s),
        Op::Backspace => doc.backspace(),
        Op::Delete => doc.delete(),
        Op::DeleteWordLeft => doc.delete_word_left(),
        Op::DeleteToLineStart => doc.delete_to_line_start(),
        Op::Newline => doc.newline(),
        Op::Tab => doc.tab(),
        Op::Indent(out) => doc.indent(*out),
        Op::ToggleWrap(m) => doc.toggle_wrap(m),
        Op::SetHeading(l) => doc.set_heading(*l),
        Op::InsertLink => doc.insert_link(),
        Op::MoveTo(o, e) => doc.move_to(*o, *e),
        Op::Left(e) => doc.move_left(*e),
        Op::Right(e) => doc.move_right(*e),
        Op::SelectAll => doc.select_all(),
        Op::RawEdit(s, e, t, k) => {
            doc.edit_at(*s..*e, t, *k, Selection::cursor(*s), clock.now());
        }
        Op::Wait(long) => {
            let step = if *long {
                COALESCE_WINDOW + Duration::from_millis(1)
            } else {
                Duration::from_millis(10)
            };
            clock.0 += step;
        }
        Op::Undo => {
            doc.undo();
        }
        Op::Redo => {
            doc.redo();
        }
    }
}

fn replay(initial: &str, ops: &[Op]) -> Document {
    let mut doc = Document::from_text(initial);
    let mut clock = Clock(Instant::now());
    for op in ops {
        apply(&mut doc, op, &mut clock);
    }
    doc
}

fn check_selection_valid(doc: &Document) -> Result<(), TestCaseError> {
    let text = doc.text();
    let sel = doc.selection();
    for offset in [sel.anchor, sel.head] {
        prop_assert!(
            offset <= text.len(),
            "selection {:?} past end of {:?}",
            sel,
            text
        );
        prop_assert!(
            text.is_char_boundary(offset),
            "selection {:?} splits a char in {:?}",
            sel,
            text
        );
    }
    Ok(())
}

fn check_step_reversible(doc: &mut Document) -> Result<(), TestCaseError> {
    check_selection_valid(doc)?;
    let text = doc.text();
    if doc.undo() {
        check_selection_valid(doc)?;
        prop_assert!(doc.redo(), "redo unavailable right after a successful undo");
        prop_assert_eq!(doc.text(), text.clone(), "undo then redo changed the text");
        check_selection_valid(doc)?;
    }
    let text = doc.text();
    if doc.redo() {
        check_selection_valid(doc)?;
        prop_assert!(doc.undo(), "undo unavailable right after a successful redo");
        prop_assert_eq!(doc.text(), text, "redo then undo changed the text");
        check_selection_valid(doc)?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig { cases: 2000, ..ProptestConfig::default() })]

    #[test]
    fn undo_redo_never_loses_text(
        initial in snippet(),
        ops in prop::collection::vec(op(), 0..40),
    ) {
        // Checking undo/redo seals the history, so each prefix is checked on
        // its own replay; otherwise coalescing would never be exercised.
        for k in 0..ops.len() {
            let mut probe = replay(&initial, &ops[..=k]);
            check_step_reversible(&mut probe)?;
        }
        let mut doc = replay(&initial, &ops);

        let before_undo_all = doc.text();
        let mut undone = 0;
        while doc.undo() {
            undone += 1;
        }
        prop_assert_eq!(doc.text(), initial, "undo-all did not restore the original text");
        for _ in 0..undone {
            prop_assert!(doc.redo(), "redo history shorter than the undo run");
        }
        prop_assert_eq!(doc.text(), before_undo_all, "redoing the undo run did not restore the final text");
    }
}
