# Roadmap

Tern is in early development. This roadmap is a guide, not a promise. Open an
issue if you want to discuss priorities.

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
- [ ] Tables: Tab navigation
- [ ] Smart paste: turn a URL pasted over a selection into a link
- [ ] Auto-pair `**`, `` ` ``, `[]`, `()`
- [ ] Focus mode and typewriter scrolling
- [ ] Spell check (NSSpellChecker)

## v0.3: Files and workspace

- [ ] Folder sidebar (open a directory of notes)
- [ ] Quick open (⌘P) with fuzzy search
- [ ] Reload when the file changes on disk; conflict handling
- [x] Autosave unsaved work and restore it after a crash
- [ ] Session restore (reopen clean windows and scroll positions)
- [ ] Tabs, or native macOS window tabbing
- [ ] Recent files

## v0.4: Output and customization

- [ ] Export to HTML and PDF
- [ ] Themes (user-loadable), font and size preferences
- [ ] Preferences window
- [ ] Front matter (YAML) support

## Performance work

- [ ] Incremental (block-level) re-highlighting
- [ ] Sum tree for line heights, giving O(log n) scroll lookups
- [ ] Highlight on a background thread for huge files
- [ ] Benchmarks (criterion) in CI: open, type and scroll a 10 MB file

## Distribution

- [ ] Signed and notarized `.app` built in CI
- [ ] Homebrew cask
- [ ] Sparkle-style auto-update

## Later

- Linux and Windows builds. GPUI supports both, and `tern_core` is already
  portable.
