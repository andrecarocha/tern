# Tern feature map

One file per user-facing feature. Each says what the feature is, how a user reaches it, how to drive it with `tern-drive`, and what proves it works.

| Feature | File | Entry points |
| --- | --- | --- |
| Source / Formatted view switch | [view-switch.md](view-switch.md) | Titlebar segmented control, ⌘/, View › Toggle Source / Formatted |
| Live preview rendering (Formatted) | [live-preview.md](live-preview.md) | Formatted mode, caret movement between blocks |
| Tables (grid ↔ raw) | [tables.md](tables.md) | Click into a grid, caret leaving the table |
| Task checkboxes | [task-checkboxes.md](task-checkboxes.md) | Click ☐/☑ in Formatted, edit `[ ]` in Source |
| Outline sidebar | [outline.md](outline.md) | Click a heading, ⌘\ to toggle, View › Toggle Outline |
| Editing, undo and save | [editing-and-save.md](editing-and-save.md) | Typing, ⌘Z/⇧⌘Z, ⌘B/⌘I/⌘E/⌘K, ⌘S, ⌘W prompt |
| Find in document | [find.md](find.md) | ⌘F, ⌘G/⇧⌘G, Enter/⇧Enter and Esc in the field, Edit › Find, the bar's ‹ › and Done buttons |
| App lifecycle: Finder open, reopen, quit | [app-lifecycle.md](app-lifecycle.md) | Finder double-click / Open With, `open -a`, Dock click, ⌘Q, Tern › Quit Tern |
| Crash recovery (autosave and restore) | [recovery.md](recovery.md) | Typing (snapshot after 2 s), relaunch after a crash, AppKit quit sheet, ⌘S, Don't Save |
| Menus: app, Window, Help | [menus.md](menus.md) | Tern › About Tern / Hide / Quit, ⌘H, ⌥⌘H, Window › Minimize / Zoom, ⌘M, ⌃⌘F, Help › Tern Help, ⌘? |
