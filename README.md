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
- **Source or Formatted.** ⌘/ (or the switch in the titlebar) flips between
  the raw source and a live preview that hides markup (escapes, autolink
  brackets, reference labels and definitions included), decodes entities
  such as `&copy;`, draws bullets and checkboxes, and renders tables as
  grids. The preview stays editable: the block you're editing shows its
  Markdown, everything else stays formatted.
- **Fast by design.** Only the lines on screen are laid out and painted. The
  text lives in a rope, so edits stay cheap in multi-megabyte files.
- **Writer-friendly editing.** Lists, task lists, numbered lists and quotes
  continue on Enter. Tab and Shift-Tab indent list items. ⌘B / ⌘I / ⌘E / ⌘K
  toggle bold, italic, code and links. ⌘1–3 set headings.
- **Outline sidebar.** Jump between sections, and see which section you're in
  (⌘\\ toggles it).
- **Find.** ⌘F searches the document, ignoring case, and highlights every
  match. ⌘G and ⇧⌘G step through them.
- **Native feel.** Transparent titlebar, the system font, light and dark modes
  that follow the system, IME and emoji-picker support, and Mac keybindings
  (⌥ word motion, ⌘ line motion, Emacs-style ⌃A/⌃E).
- **Safe saves.** Files are written atomically. Tern asks before discarding
  unsaved changes when you close a window or quit, and before overwriting a
  file that another app changed. Unsaved text is also snapshotted every couple
  of seconds, so after a crash Tern reopens it at the next launch.

## Building

Requirements: macOS 11+, a recent stable [Rust toolchain](https://rustup.rs), and
the Xcode Command Line Tools. Full Xcode isn't needed: Metal shaders are
compiled when the app starts.

```sh
git clone https://github.com/andrecarocha/tern
cd tern
cargo run --release -- README.md    # open a file
cargo run --release                 # new untitled document
```

To build an ad-hoc signed `Tern.app` that opens Markdown files from Finder:

```sh
script/bundle-mac
open target/release/Tern.app
```

The icon is generated from `assets/icon/make-icon.swift`; run
`swift assets/icon/make-icon.swift` after editing it.

## Keyboard shortcuts

| Action | Shortcut |
| --- | --- |
| New / Open / Save / Save As | ⌘N / ⌘O / ⌘S / ⇧⌘S |
| Bold / Italic / Inline code / Strikethrough | ⌘B / ⌘I / ⌘E / ⇧⌘X |
| Insert link | ⌘K |
| Find / Find Next / Find Previous | ⌘F / ⌘G / ⇧⌘G |
| Heading 1 / 2 / 3 / Paragraph | ⌘1 / ⌘2 / ⌘3 / ⌘0 |
| Indent / Outdent | Tab / ⇧Tab |
| Toggle outline | ⌘\\ |
| Toggle Source / Formatted | ⌘/ |
| Undo / Redo | ⌘Z / ⇧⌘Z |
| Hide Tern / Hide Others | ⌘H / ⌥⌘H |
| Minimize window | ⌘M |
| Enter or exit full screen | ⌃⌘F |
| Tern Help | ⌘? |

## Project layout

```
crates/
  tern_core/   UI-independent document model: rope buffer, selection, undo,
               file I/O, and Markdown analysis. Fully unit-tested.
  tern/        The macOS app: GPUI views, the custom editor element, menus.
docs/
  ARCHITECTURE.md   How the pieces fit together and why
  ROADMAP.md        What's next
script/
  bundle-mac        Builds and signs target/release/Tern.app
assets/icon/
  make-icon.swift   Draws the app icon and writes Tern.icns
```

`tern_core` has no UI dependencies, so you can develop and test the editing
logic on any platform: `cargo test -p tern_core`.

## Contributing

Contributions are very welcome. Read [CONTRIBUTING.md](CONTRIBUTING.md) to get
started, and look for issues labeled `good first issue`.

## License

Dual-licensed under [MIT](LICENSE-MIT) or [Apache 2.0](LICENSE-APACHE), at your
option.
