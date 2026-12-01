# Outline sidebar

The left sidebar lists headings. The heading containing the caret is highlighted in the accent color. Clicking an entry jumps the editor there in either mode.

## Sub-features

- List of headings, indented by level, including setext headings.
- Current-section highlight that follows the caret.
- Click to jump.
- ⌘\ and View › Toggle Outline hide or show the sidebar.

## How to get to it (user POV)

It is visible by default. Toggle it with ⌘\.

## Driving it with tern-drive

```sh
$D launch README.md && $D shot outline
$D click 140 209 && $D shot jumped       # "Keyboard shortcuts" entry in README (4th sub-entry)
$D key '\\' cmd && $D shot hidden         # sidebar gone, text column re-centers
```

Proof: after the jump, the heading is in view, `Ln` in the status bar is the heading's line, and the entry is highlighted.

## Gotchas

- Entry y positions depend on the document. Read them off a shot.
- Passing a backslash through osascript needs escaping. `'\\'` in the shell becomes `\\` in AppleScript, which is one backslash.
