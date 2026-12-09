# Architecture

Tern has three goals: it should feel **instant**, look **native**, and be
**easy to hack on**. This document explains how the code is split up to meet
those goals.

## Crates

```
┌─────────────────────────────── tern (app) ───────────────────────────────┐
│ main.rs       app startup, menus, keybindings, opening windows           │
│ mac_quit.rs   save prompt for quits AppKit starts (Dock, logout)         │
│ workspace.rs  one window: titlebar, outline sidebar, status bar, saving  │
│ find_bar.rs   find bar: query field (with IME), count, step buttons      │
│ editor.rs     Editor view + EditorElement (layout, paint, input, IME)    │
│               and the Formatted live preview (hidden markup, tables)     │
│ theme.rs      colors and typography, following system light/dark        │
└──────────────────────────────────┬───────────────────────────────────────┘
                                   │ uses
┌────────────────────────────── tern_core ─────────────────────────────────┐
│ buffer.rs     rope-backed text addressed by UTF-8 byte offsets           │
│ document.rs   buffer + selection + history + path; all editing commands  │
│ history.rs    undo/redo transactions with typing coalescing              │
│ markdown.rs   highlight spans, block structure and outline headings from │
│               one parse (pulldown-cmark); word stats                     │
│ table.rs      GFM tables as rows of styled cells                         │
│ live.rs       Formatted-mode policy: per-line hidden markup, table rows  │
│ recovery.rs   snapshots of unsaved documents for crash recovery          │
│ search.rs     case-insensitive find over the rope, next/previous match   │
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
   - Re-highlight if the document version changed. `markdown::analyze` runs
     pulldown-cmark once over the text after any leading YAML front
     matter, which it draws as one quiet block, flattens nested elements into
     contiguous, non-overlapping styled spans, and records the block
     structure the Formatted view needs (top-level block ranges, rules,
     collapsible fences, tables, decoded entities) and the headings the
     outline sidebar lists. In Formatted mode, `live::Live` turns that
     into a plan per visible line only, so an edit costs one parse in either
     mode. The editor usually runs this step earlier, right after an edit
     and before it reports the change, so the sidebar the workspace renders
     next already shows the new headings.
   - Using the cached per-line heights, find the first visible line, then
     shape lines (with soft wrap) until the viewport is full. Each line's
     spans become GPUI `TextRun`s: font, weight, color, background,
     underline and strikethrough. Heading lines use a larger font size, and
     code blocks use a mono font.
   - Store each line's measured height back in the cache. Off-screen lines
     keep their last known (or estimated) height, so scrolling never has to lay
     out the whole document.
   - Table grids measure each column's natural width once per table content.
     The cache key is `Table::content_hash`, a hash of the column count and
     each cell's rendered text and styles computed during the parse, so a frame
     never rereads the table's source, and a reference definition added or
     removed elsewhere still re-measures the table. A wrap-width change keeps the
     natural widths and only refits them to the text column.
2. **Paint.** Draw block decorations (code-block bands, quote bars), then the
   selection rectangles and find highlights, then the text, then the caret.
   Register the element as the window's input handler so IME composition
   works. Find highlights are placed only for matches on the wrapped rows in
   view, in one walk over each line's glyphs. Painting the text walks them
   too, so thousands of matches on a long line add little to a frame.

GPUI keeps a frame-to-frame cache of shaped lines, so a line whose text and
style haven't changed is not reshaped.

In Formatted mode a click can change which block shows raw markup, which
moves text. Two rules keep the pointer on the text the user aimed at. A mouse
drag freezes the active block until mouse-up. A double or triple click reuses
the buffer offset its first click resolved rather than hit-testing the
reflowed layout again.

`tests/live_bench.rs` (ignored, run in release) times `analyze` against a
frozen copy of the initial commit's `highlight`, the lazy line plans, and the
table cache key. `find_highlights_bench` in `editor.rs` (ignored, run in
release) times find highlights on a 200 KB line.

### Known performance limits (and the plan)

| Today | Next step |
| --- | --- |
| Full re-highlight on every edit, which takes well under 1 ms for typical notes | Re-parse only the edited top-level blocks |
| Highlight spans for the whole document are rebuilt as one `Vec` | Store spans per line / per block |
| Finding the first visible line takes a linear sum over cached heights | Use a sum tree (as Zed does) for O(log n) lookups |
| `Document::text()` copies the rope to run the parser | Parse block by block from rope chunks |

## Windows and the app lifecycle

- **Opening.** Every path, whether from the command line, ⌘O, or Finder, goes
  through `open_paths`, which calls `open_window` for each one. `open_window`
  activates an existing window for the same file (compared by `FileKey`: the
  canonical path, one per file on APFS and HFS+, or for a missing file its
  folder's canonical path and its name folded the way the volume compares
  names)
  instead of opening a duplicate. Finder sends files as
  `application:openURLs:`. AppKit delivers the launch documents before
  `applicationDidFinishLaunching:`, which is when GPUI runs the `run` closure,
  so `main` queues URLs on a channel and drains it at startup. If no window is
  open after the launch paths, an untitled one opens.
- **Open failures.** A file that can't be read (not UTF-8, no permission) or
  created shows one Critical alert naming the file and the OS error. An alert
  needs a window, so `open_paths` opens an untitled window first when none
  exists. A failed Finder document at launch therefore still leaves a window.
- **Closing.** `Workspace::confirm_close` is the one save-changes prompt. It
  resolves to a `CloseOutcome`: `NothingToLose` (clean or saved),
  `Discard { version }` (Don't Save, at the document version it was asked
  about), or `Cancel`. A second request while the sheet is up resolves to
  `Cancel` instead of stacking a sheet. ⌘W and the close button close unless
  the outcome is `Cancel`.
- **Quitting.** ⌘Q and every quit that AppKit starts run `settle_unsaved`,
  which asks each dirty window in turn and records each Don't Save with its
  version. It then rescans every window, including ones opened meanwhile, and
  asks again about any dirty document not discarded at its current version.
  This catches edits made in another window while a sheet was up. The final
  clean scan and `mac_quit::quit` run in one update, so no edit can land
  between them. Any Cancel aborts the whole quit.
- **Quits that AppKit starts.** The Dock menu's Quit, logging out, restarting
  and quit Apple Events ask the app delegate's `applicationShouldTerminate:`,
  which GPUI 0.2.2 doesn't implement. `mac_quit.rs` adds it at launch. It
  answers `NSTerminateLater`, runs the ⌘Q flow, and then replies to AppKit
  with YES, or with NO after a Cancel. AppKit waits for that reply. After the
  flow settles, the `terminate:` that `cx.quit()` sends goes straight
  through, so ⌘Q asks only once. `settle_unsaved` removes the Don't Save
  snapshots in the update that ends the flow, before the reply is sent, and
  the reply YES makes AppKit send `applicationWillTerminate:`, which runs the
  quit flush below. If no one listens for the request, it answers
  `NSTerminateNow` rather than hang the quit. Delete `mac_quit.rs` when GPUI
  adds the hook.
- **Crash recovery.** Each window owns a `RecoverySlot` in the recovery
  folder (`~/Library/Application Support/Tern/Recovery`, or
  `TERN_RECOVERY_DIR`). About 2 s after an edit, the window clones its rope
  (O(1)) and writes a snapshot on the background executor. Later keystrokes
  don't restart that timer, so steady typing is still covered. Each window
  also writes synchronously from `on_app_quit`, which runs before gpui drops
  the windows. A successful save discards the snapshot. Don't Save discards
  it only when it takes effect: when the window closes, or at the end of
  `settle_unsaved` just before the quit, so a cancelled quit keeps every
  window covered. Each slot keeps a floor, the highest version written or
  discarded, and a write lands only above it. The rename and the unlink take
  the same lock, so a background write that finishes late can never bring
  back text the user saved or discarded. At launch, `reopen` shows every
  snapshot in a dirty window before the launch paths open, so opening a
  recovered file activates its recovered window. One alert follows.
  Each snapshot of a file's window records the document's base: the stamp
  the save check keeps from the last open or save (modification time,
  length, device and inode), not the file as the snapshot finds it. A
  change another app made before the crash therefore can't pass for the
  document's own file. A file that is missing when the snapshot is written is
  recorded as missing, since a save would write it again without asking. At
  launch the window binds only if the file still matches that base, ignoring
  the device number, which can change across a restart, or is still missing.
  A bound window takes the file's current stamp as its base, so a later
  outside change still prompts at ⌘S. Otherwise it opens unbound as "name
  (recovered)", and saving it asks for a new path. When several crashed Terns
  left snapshots of one file, only the newest snapshot whose file is unchanged
  binds to it, and the others open as copies too. It is picked among the
  snapshots this launch takes and those another Tern launching at the same
  moment took first. One left on disk after an error doesn't count. Each
  running Tern is a session: its files are named after it, and it holds an
  `flock` on `.<session>.lock` until it exits or dies. Launch takes only the
  files of sessions whose lock is free, so a second Tern on the same folder
  leaves a running one's snapshots alone. Launch checks with a shared lock, so
  two launches checking one session at once don't mistake each other's check
  for a running Tern. On a file system without `flock` (some network mounts),
  every other session counts as gone, as on non-Unix systems. If the folder is
  deleted while Tern runs, the next snapshot write finds its lock file gone or
  replaced, makes the folder again, locks again, and writes every window's
  snapshot again, edited since or not. A write that has nothing new to save
  checks too, so the quit flush puts every snapshot back even when no window
  was edited after the folder went. A session that never wrote makes no
  folder. A snapshot that launch can't read, lock or move, or whose session's
  lock file can't be opened, is logged and left for a later launch, and the
  others still open. The launch alert says how many were left. If listing the
  folder fails partway, the files it didn't reach stay for a later launch and
  the alert says so. If launch can't list the folder at all, it opens no
  snapshots and its alert says it couldn't read the folder. The snapshots stay
  for a later launch. The folder is 0700 and its files 0600.

## Threading

Find runs its search on GPUI's background executor, on a clone of the rope
(cheap, because ropes share their chunks). While a search runs, the last
results keep drawing the highlights and the count, so neither flickers as the
query or the document changes. A search that lands after an edit, before the
next frame starts a new one, is kept for drawing in the same way. A find step
only uses results for the current query and document version, and is dropped
if the user edits, moves the selection or changes focus before they land. A
newer search drops the older one's task; a scan already running finishes on
its thread and its result is discarded.

The word count of documents of 256 KB or more also runs on the background
executor. Counting words costs about as much as the parse, so for those the
workspace counts a rope snapshot right away when the file opens, then each
time typing pauses for 150 ms. At most one count runs at a time, and the
status bar shows a result whenever it is newer than the one on screen. Every
word count leaves out leading front matter, as the outline does. Find searches
the whole text, front matter included.

Recovery snapshot writes run on the background executor too. Everything else
runs on the main thread, including the one parse per edit.
The parse is a pure function of the text, so it can move to the background
executor too once large files make it worthwhile.
