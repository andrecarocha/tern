# Task checkboxes

In Formatted, `- [ ]` / `- [x]` list items show as ☐ / ☑ in place of the bullet. Clicking the box toggles it through a normal document edit, which ⌘Z undoes. The caret does not move.

## Sub-features

- Rendering ☐ and ☑.
- Click to toggle, writing `[x]` or `[ ]` to the buffer.
- Undo and redo of the toggle.

## How to get to it (user POV)

Switch to Formatted and click a checkbox.

## Driving it with tern-drive

```sh
$D launch && $D click 1045 18 && $D shot tasks   # fixture: ☐ at ≈ (312, 359), ☑ at ≈ (312, 385)
$D click 312 359 && $D shot toggled               # ☐ became ☑; Ln/Col unchanged
$D key s cmd && $D text | grep -n 'open task'     # file now has "- [x] open task"
$D key z cmd && $D shot undone
```

## Gotchas

- The box is small (about 10 pt), so take coordinates from a fresh shot.
- In Source, the box is plain `[ ]` text and clicking it only moves the caret.
