# Tern

**A blazing-fast, native Markdown editor for macOS, written in Rust.**

Tern is a distraction-free Markdown editor that starts instantly, stays smooth on
huge files, and looks at home on your Mac. It renders with
[GPUI](https://gpui.rs), the GPU-accelerated UI framework behind the
[Zed](https://zed.dev) editor, so every frame is drawn on the GPU through Metal.
There's no web view or Electron.

> **Status: early development.** The core editing experience works, but expect
> rough edges. See the [roadmap](docs/ROADMAP.md) and come help!

## Features

- **Live Markdown styling.** Headings grow, bold is bold, and code is mono, all
  inline as you type. Markup characters (`#`, `**`, backticks) fade into the
  background so the text stays the focus.
- **Fast by design.** Only the lines on screen are laid out and painted. The
  text lives in a rope, so edits stay cheap in multi-megabyte files.
- **Writer-friendly editing.** Lists, task lists, numbered lists and quotes
  continue on Enter. Tab and Shift-Tab indent list items. ⌘B / ⌘I / ⌘E / ⌘K
  toggle bold, italic, code and links. ⌘1–3 set headings.
- **Outline sidebar.** Jump between sections, and see which section you're in
  (⌘\\ toggles it).
- **Native feel.** Transparent titlebar, the system font, light and dark modes
  that follow the system, IME and emoji-picker support, and Mac keybindings
  (⌥ word motion, ⌘ line motion, Emacs-style ⌃A/⌃E).
- **Safe saves.** Files are written atomically, and Tern asks before discarding
  unsaved changes when you close a window.

## Building

Requirements: macOS 11+, a recent stable [Rust toolchain](https://rustup.rs), and
Xcode (or the Xcode Command Line Tools, for the Metal shader compiler).

```sh
git clone https://github.com/andrecarocha/tern
cd tern
cargo run --release -- README.md    # open a file
cargo run --release                 # new untitled document
```

To build a `.app` bundle:

```sh
cargo install cargo-bundle
cargo bundle --release -p tern
open target/release/bundle/osx/Tern.app
```

## Keyboard shortcuts

| Action | Shortcut |
| --- | --- |
| New / Open / Save / Save As | ⌘N / ⌘O / ⌘S / ⇧⌘S |
| Bold / Italic / Inline code / Strikethrough | ⌘B / ⌘I / ⌘E / ⇧⌘X |
| Insert link | ⌘K |
| Heading 1 / 2 / 3 / Paragraph | ⌘1 / ⌘2 / ⌘3 / ⌘0 |
| Indent / Outdent | Tab / ⇧Tab |
| Toggle outline | ⌘\\ |
| Undo / Redo | ⌘Z / ⇧⌘Z |

## Project layout

```
crates/
  tern_core/   UI-independent document model: rope buffer, selection, undo,
               file I/O, and Markdown analysis. Fully unit-tested.
  tern/        The macOS app: GPUI views, the custom editor element, menus.
docs/
  ARCHITECTURE.md   How the pieces fit together and why
  ROADMAP.md        What's next
```

`tern_core` has no UI dependencies, so you can develop and test the editing
logic on any platform: `cargo test -p tern_core`.

## Contributing

Contributions are very welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) to get
started, and look for issues labeled `good first issue`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your
option.
