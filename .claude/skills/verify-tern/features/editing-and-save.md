# Editing, undo and save

Core text editing in both modes: typing, formatting shortcuts, undo and redo, atomic save, and the unsaved-changes prompt on close.

## Sub-features

- Typing and deleting, with list continuation on Enter.
- ⌘B / ⌘I / ⌘E / ⇧⌘X / ⌘K wrap the selection. ⌘1–3 / ⌘0 set heading levels.
- ⌘Z / ⇧⌘Z, with typing coalesced into one undo step within 800 ms.
- ⌘S writes the file. The titlebar shows "— Edited" while dirty.
- ⌘W on a dirty doc shows the Save / Don't Save / Cancel prompt.
- ⌘S (or Save in the ⌘W or ⌘Q prompt) on a file that another app changed since Tern opened or saved it shows "“doc.md” has been changed by another application." with Cancel / Overwrite and no default button: Return and Space do nothing, Escape cancels, Overwrite needs a click. Cancel leaves the file as the other app wrote it and keeps the doc dirty. While the alert is up, ⌘S and ⌘W queue nothing. To drive it, append to `$RUN/doc.md` from the shell after `launch`, then type and press ⌘S.

## How to get to it (user POV)

Type in the editor and use the Format and Edit menus or their shortcuts.

## Driving it with tern-drive

```sh
$D launch && $D click 600 307 && $D key enter && $D type 'new item'
$D shot typed                                   # "3. new item" continued the ordered list
$D key s cmd && $D text | grep -n 'new item'    # saved
$D key z cmd && $D shot undone
```

Proof combines the shot (rendering and caret) with `$D text` after ⌘S (the buffer actually written).

## Gotchas

- Undo after save leaves the doc marked dirty. That is existing behavior, not a regression.
- Don't drive ⌘W on a dirty doc and then `stop`. The native prompt sheet blocks input. Choose "Don't Save" by clicking it from a shot, or just `stop`, which kills the PID.
- `type` goes through osascript `keystroke`. Characters that need dead keys or IME (accents, CJK) don't type reliably that way. IME composition is not covered by this harness.
