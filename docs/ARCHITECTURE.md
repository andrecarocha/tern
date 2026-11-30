# Architecture

Tern has three goals: it should feel **instant**, look **native**, and be
**easy to hack on**. This document explains how the code is split up to meet
those goals.

## Crates

```
┌─────────────────────────────── tern (app) ───────────────────────────────┐
│ main.rs       app startup, menus, keybindings, opening windows           │
│ workspace.rs  one window: titlebar, outline sidebar, status bar, saving  │
│ editor.rs     Editor view + EditorElement (layout, paint, input, IME)    │
│ theme.rs      colors and typography, following system light/dark        │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ uses
┌────────────────────────────── tern_core ─────────────────────────────────┐
│ buffer.rs     rope-backed text addressed by UTF-8 byte offsets           │
│ document.rs   buffer + selection + history + path; all editing commands  │
│ history.rs    undo/redo transactions with typing coalescing              │
│ markdown.rs   highlight spans, outline, and word stats (pulldown-cmark)  │
└──────────────────────────────────────────────────────────────────────────┘
```

**Rule of thumb:** if a behavior can be described without pixels, it belongs in
`tern_core` and gets a unit test. This covers things like list continuation,
toggling bold, undo grouping and word motion. The app crate handles only what
needs layout: vertical cursor motion across wrapped lines, hit-testing, scrolling
and painting.

## Text model

- **Rope (`ropey`).** Inserts and deletes are O(log n), so editing a 10 MB
  file is as cheap as editing a 10 KB file.
- **Byte offsets everywhere.** GPUI's text layout speaks UTF-8 byte offsets, so
  `tern_core` does too. Offsets are always clipped to `char` boundaries, and
  cursor motion moves by grapheme cluster, so 👍🏽 counts as one character.
- **UTF-16 only at the boundary.** macOS text input (IME, the emoji picker,
  dictation) uses UTF-16 offsets. `Buffer::offset_to_utf16` and
  `Buffer::offset_from_utf16` convert in O(log n) using the rope's indexes.

## Editing and undo

Every change goes through `Document::edit`, which records an `Edit` (the range
before the edit, the old text and the new text) in `History`. Consecutive
single-character typing, or consecutive deletes, merge into one undo step when
they happen within 800 ms of each other at the cursor. Moving the cursor
explicitly ends the current step.

## Rendering pipeline

`EditorElement` is a custom GPUI `Element`. Each frame it runs two phases:

1. **Prepaint (layout).**
   - Re-highlight if the document version changed. `markdown::highlight` runs
     pulldown-cmark over the text and flattens nested elements into
     contiguous, non-overlapping styled spans.
   - Using the cached per-line heights, find the first visible line, then
     shape lines (with soft wrap) until the viewport is full. Each line's
     spans become GPUI `TextRun`s: font, weight, color, background,
     underline and strikethrough. Heading lines use a larger font size, and
     code blocks use a mono font.
   - Store each line's measured height back in the cache. Off-screen lines
     keep their last known (or estimated) height, so scrolling never has to lay
     out the whole document.
2. **Paint.** Draw block decorations (code-block bands, quote bars), then the
   selection rectangles, then the text, then the caret. Register the element
   as the window's input handler so IME composition works.

GPUI keeps a frame-to-frame cache of shaped lines, so a line whose text and
style haven't changed is not reshaped.

### Known performance limits (and the plan)

| Today | Next step |
| --- | --- |
| Full re-highlight on every edit, which takes well under 1 ms for typical notes | Re-parse only the edited top-level blocks |
| Highlight spans for the whole document are rebuilt as one `Vec` | Store spans per line / per block |
| Finding the first visible line takes a linear sum over cached heights | Use a sum tree (as Zed does) for O(log n) lookups |
| `Document::text()` copies the rope to run the parser | Parse block by block from rope chunks |

## Threading

Everything runs on the main thread today, and that's fine at current sizes.
Highlighting and outline building are pure functions of the text, so they can
move to GPUI's background executor once large files make it worthwhile.
