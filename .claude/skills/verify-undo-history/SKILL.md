---
name: verify-undo-history
description: Property check that Tern's undo/redo never loses or corrupts document text. Use whenever a change touches crates/tern_core/src/history.rs, Document::edit/edit_at/undo/redo, any Document editing command (insert, backspace, delete*, newline, tab, indent, toggle_wrap, set_heading, insert_link), Buffer::replace/clip/clip_range, or adds a new editing command. Runs in about 2 seconds.
---

# Verify undo/redo integrity

**Property.** Undo and redo are exact inverses on the document text, for any sequence of user edits, cursor moves, undos and redos. Undoing everything gives back the original text byte for byte. The caret never ends up outside the text or inside a multi-byte character.

**Harm if broken.** Someone presses ⌘Z and gets back different text than they had, or redo resurrects garbage. With autosave or a reflex ⌘S, that becomes silent data loss in their file.

## Run it

```sh
. ~/.cargo/env
cargo test -p tern_core undo_props                                        # 2,000 cases, ~2 s (debug)
PROPTEST_CASES=100000 cargo test --release -p tern_core undo_props        # deep run (31 s measured)
```

Pass means `test result: ok. 1 passed`. The test lives in `crates/tern_core/src/undo_props.rs`. It's mounted as a child module of `document.rs` (`#[path = "undo_props.rs"] mod undo_props;`), so it can call the private `Document::edit_at` with a controlled clock. The tool is `proptest = "=1.7.0"` (dev-dependency of `tern_core`, pinned in `Cargo.lock`).

## What it checks, and how

This is generated-input testing of the **real code**, not a hand-written model. Each case builds a `Document::from_text(initial)` and applies up to 40 generated ops:

- **Edits.** The real commands are `insert` (paste), `backspace`, `delete`, `delete_word_left`, `delete_to_line_start`, `newline`, `tab`, `indent(bool)`, `toggle_wrap("**" | "*" | "`" | "~~")`, `set_heading(0..=3)` and `insert_link`. Single-character typing goes through `edit_at(.., EditKind::Typing, ..)`. Raw `edit_at` calls take arbitrary ranges, which may land mid-character or past the end, with all three `EditKind`s.
- **Moves.** `move_to`, `move_left`/`right` (with and without extend), `select_all`.
- **History.** `undo`, `redo`, and `Wait(short | long)`. `Wait` advances the clock passed to `edit_at` by 10 ms or by `COALESCE_WINDOW` + 1 ms, so typing transactions both merge and split.
- **Text alphabet.** `a b space \n é 👍🏽 - * # | ` 1.`. That mixes 1-, 2- and 8-byte grapheme clusters and every Markdown trigger the commands react to.

After every prefix of the op sequence (each on a fresh replay, because calling undo seals the history and would stop coalescing):

1. undo then redo leaves the text unchanged, and so does redo then undo.
2. Both selection ends are ≤ text length and on a char boundary.

At the end: undo until empty gives exactly `initial`. Redoing the same number of steps gives exactly the pre-undo text.

**Scope and bounds.**
- Up to 40 ops, documents up to a few hundred bytes, 2,000 random cases per default run. This is a bounded random search, not a proof.
- Wall-clock coalescing in the public commands uses `Instant::now()`, so in practice they always fall inside one window. Only typing via `edit_at` exercises the long-pause split.
- Not covered:
  - `Selection` *equality* after redo. Redo deliberately restores the caret to where the edit left it, not where the user later moved it.
  - Undo *granularity*, meaning which keystrokes merge into one step. See the surviving mutant below.
  - File save and load.
  - The GPUI layer, `crates/tern/src/editor.rs`, including the Formatted-mode checkbox toggle that calls `Document::edit`.

**Why not a model checker or prover.** Kani (a bounded model checker for Rust) would have to unroll `ropey`'s B-tree and `unicode-segmentation`'s tables, which is impractical. A TLA+ model would check a copy of the logic rather than the code itself. Generated inputs against the real `Document` catch the bugs that matter here. The proof that the check can fail is below.

## It can fail (mutation record, 2026-11-30)

| Broken variant | Caught? | Counterexample (shrunk) |
| --- | --- | --- |
| `undo` applies a transaction's edits forward, not `.rev()` (`document.rs` `undo`) | Yes | Coalesced typing `a`,`-`,`-` then backspaces. Undo+redo gives `"a--"` where `"a-"` was expected |
| `redo` replays at `new_range()` instead of `range` | Yes | `toggle_wrap("**")` then `insert_link`. Redo gives `"**[]()"` where `"**[]()**"` was expected |
| `edit_at` records the unclipped range (skips `clip_range`) | Yes | Edit ending inside `👍🏽`. Undo+redo gives `"---👍🏽"` where `"--👍🏽"` was expected |
| `History::record` keeps a stale redo stack (drops `self.redo.clear()`) | Yes | Redo after a new edit. Redo+undo gives `"[]())"` where `"[](a)"` was expected |
| `edit_at` no-op path skips clipping `selection_after` (F1) | Yes | From `initial = ""`. Selection `{1, 1}` past end of `""` |
| Coalescing ignores `last.selection_after == selection_before` | **No** (equivalent for this property) | Merging non-adjacent edits changes undo *granularity*, but each merged step still reverses exactly. Out of scope by design |

## Real bug or modeling error?

When it fails, proptest prints `minimal failing input: initial = …, ops = [...]` and the failed assertion. It also writes a seed to `crates/tern_core/proptest-regressions/`, which replays first on the next run.

1. Replay the ops by hand in a scratch unit test against `Document`, using the same calls `apply()` makes, and print the text after each step.
2. **Real bug.** The text after undo or redo differs, or a selection is out of bounds, and real callers can produce that op sequence. All generated ops except `RawEdit` are real user commands. Report it with the steps in editor terms, for example "type `a`, wait, type `-`, ⌘Z, ⇧⌘Z gives `a--`". Commit the regression seed with the fix.
3. **Modeling error.** The assertion encodes something the editor never promised. For example, the first draft asserted that selection equality survives redo, and that was wrong. Fix the property and add a sentence to "Scope and bounds" saying what was dropped and why. Never loosen an assertion only to make a real counterexample pass.
4. `RawEdit` passes an unclipped caret on purpose (`Selection::cursor(start)`, which may be past the end). `edit_at` must clip it on every path. See F1.

## Findings

- **F1 (fixed).** `Document::edit_at`'s no-op path (`old_text == text`) stored `selection_after` without clipping it. `Document::from_text("").edit(1..1, "", EditKind::Typing, Selection::cursor(1))` left the caret at 1 in an empty buffer. Both paths now clip. The unit test `no_op_edit_keeps_the_caret_inside_the_text` pins it, and `RawEdit` no longer pre-clips its caret. With the fix reverted, this property fails with `initial = ""` and "selection Selection { anchor: 1, head: 1 } past end of \"\"" (measured 2026-12-01).

## Coverage record

| Check | Covers (open these) |
| --- | --- |
| Step reversibility, undo-all and redo-run | `crates/tern_core/src/history.rs`: `History::record`, `seal`, `pop_undo`, `pop_redo`, `Edit::new_range`. `crates/tern_core/src/document.rs`: `edit`, `edit_at`, `undo`, `redo`, `insert`, `backspace`, `delete`, `delete_word_left`, `delete_to_line_start`, `newline`, `tab`, `indent`, `toggle_wrap`, `set_heading`, `insert_link`, `move_*`, `select_all`, `set_selection`. `crates/tern_core/src/buffer.rs`: `replace`, `clip`, `clip_range` |
| Selection validity | Same as above |

**Sync commit:** `d75c868`. The covered code is identical to that commit, plus the `mod undo_props` hook and the F1 fix in `document.rs`. Check for drift with:

```sh
git diff d75c868 -- crates/tern_core/src/history.rs crates/tern_core/src/document.rs crates/tern_core/src/buffer.rs
```

If the diff touches covered functions, rerun the check. If the change adds an editing command, add an `Op` variant for it in `undo_props.rs`. If the change alters intended behavior, update the property and this file. Move the sync commit forward only after you have confirmed that the ops and assertions describe the code at the new commit.
