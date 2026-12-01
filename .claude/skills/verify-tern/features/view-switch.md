# Source / Formatted view switch

Switches the editor between raw Markdown (Source) and an editable live preview (Formatted). The caret and scroll position are kept across switches.

## Sub-features

- Titlebar segmented control "Source | Formatted". The active segment is highlighted.
- ⌘/ keyboard toggle (global binding).
- View menu › "Toggle Source / Formatted".
- Caret (`Ln/Col` in the status bar) unchanged after toggling.

## How to get to it (user POV)

Click either segment at the top right of the window, press ⌘/, or use the View menu.

## Driving it with tern-drive

```sh
$D launch && $D shot before
$D click 1045 18 && $D shot formatted     # titlebar: Formatted
$D key / cmd && $D shot source            # ⌘/ back to Source
$D key / cmd && $D shot formatted-again
```

Proof: in Source, `**`, backticks, `[link](url)` and `|` table pipes are visible. In Formatted they are hidden, bullets are •, and the fixture table is a bordered grid. The highlighted segment matches the mode, and `Ln/Col` is identical in every shot.

The View menu is not driven by the script yet. To cover it, use osascript: `tell application "System Events" to tell (first process whose unix id is <pid>) to click menu item "Toggle Source / Formatted" of menu "View" of menu bar 1`.

## Gotchas

- Clicking a segment moves focus away from the text only if GPUI routes it that way. Check that typing still edits afterwards (`$D type x` and look at the shot).
- The line holding the caret always shows raw markup, even in Formatted. On the fixture, the caret starts at line 1, so the `#` of the first heading stays visible. That is correct behavior, not a failed render.
