# Roadmap

Tern is in early development. This roadmap is a guide, not a promise. The
[vision](../STRATEGY.md#vision) decides whether a change fits, and being listed
here isn't enough on its own. Open an issue if you want to discuss priorities.

## v0.1: Foundation

- [x] Rope-backed document model with grapheme-aware motion
- [x] Undo/redo with typing coalescing
- [x] Live Markdown styling (headings, emphasis, code, links, lists, quotes)
- [x] Virtualized rendering with soft wrap
- [x] Outline sidebar, word count and reading time
- [x] List, task and quote continuation; Tab to indent
- [x] Formatting shortcuts (bold, italic, code, strikethrough, link, headings)
- [x] Atomic saves and an unsaved-changes prompt
- [x] IME / emoji picker support
- [x] Verify and polish on real hardware (scrolling feel, caret placement)
- [x] Open files from Finder (bundle document types plus `on_open_urls`)
- [x] Prompt for unsaved documents on ⌘Q
- [x] App icon

## v0.2: Writing experience

- [x] Find (⌘F, ⌘G, ⇧⌘G)
- [ ] Replace (⌥⌘F)
- [x] Hide markup when the cursor is not on the line (Typora-style "live preview")
- [ ] Inline image previews
- [ ] Fenced code block syntax highlighting (tree-sitter)
- [x] Tables: aligned rendering
- [ ] Tables: Tab moves between cells and realigns the table's source
- [ ] Smart paste: turn a URL pasted over a selection into a link
- [ ] Auto-pair `**`, `` ` ``, `[]`, `()`
- [ ] Focus mode and typewriter scrolling
- [ ] Spell check (NSSpellChecker)

## v0.3: Files and workspace

- [ ] Folder sidebar (open a directory of notes)
- [ ] Clickable `[[wikilinks]]` and a backlinks list, from an index that can be
      rebuilt from the files
- [ ] Rename a note and update the links to it, after one confirmation that
      lists every file it will change
- [ ] Quick open (⌘P) with fuzzy search
- [x] Ask before overwriting a file that another app changed
- [ ] Reload when the file changes on disk and there are no unsaved edits,
      keeping the scroll position and the old text in undo
- [ ] Load the other app's version when there are unsaved edits, instead of only
      Cancel or Overwrite
- [x] Autosave unsaved work and restore it after a crash
- [ ] Session restore (reopen clean windows and scroll positions)
- [ ] Tabs, or native macOS window tabbing
- [ ] Recent files

## v0.4: Output and customization

- [ ] Export to PDF, matching Formatted
- [ ] Export to HTML
- [ ] User-loadable themes: colors, fonts, sizes and column width
- [ ] Preferences window, including font and size
- [x] Recognize YAML front matter and draw it as one quiet block
- [ ] Edit front matter through a form in Formatted

## Accessibility

- [ ] VoiceOver support, starting with the editor

## Working with coding agents

- [ ] Local connection that lets an agent read the open document and selection
      and propose edits to review, each one undo step
- [ ] Option to trust one agent to edit without review until the window closes,
      with its edits highlighted

## Performance work

- [ ] Incremental (block-level) re-highlighting
- [ ] Sum tree for line heights, giving O(log n) scroll lookups
- [ ] Highlight on a background thread for huge files
- [ ] Benchmarks (criterion) in CI: open, type and scroll a 10 MB file

## Distribution

- [ ] Signed and notarized `.app` built in CI
- [ ] Homebrew cask
- [ ] Daily check for a new version, on by default, that offers the update

## Later

- A Linux build, once someone commits to maintaining it. GPUI supports Linux,
  and `tern_core` is already portable.
- A Windows build. GPUI supports it, but the vision doesn't cover it yet.
