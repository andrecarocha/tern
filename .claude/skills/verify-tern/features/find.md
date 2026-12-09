# Find in document

⌘F opens a find bar under the titlebar. Matches ignore case. Every match on screen gets a pale yellow highlight, and the selected match gets solid yellow with dark text. The count in the field reads "3 of 12" when a match is selected, "12 matches" when the caret is elsewhere, and "No matches" when nothing matches.

## How to get to it (user POV)

- ⌘F, or Edit › Find › Find…: show the bar and focus the field. A query from before is selected, so typing replaces it.
- Typing selects the first match at or after the selection, so the match grows in place as the query does.
- Enter or ⌘G (Edit › Find › Find Next): next match, wrapping at the end.
- ⇧Enter or ⇧⌘G (Edit › Find › Find Previous): previous match, wrapping at the start.
- Esc in the field, or the Done button: hide the bar and its highlights. The found text stays selected and the editor has the focus.
- ⌘G with the bar closed reopens it on the last query and selects the next match. The focus stays in the document.
- The ‹ › buttons step like ⇧⌘G and ⌘G. They are dimmed when there is nothing to step to.

## Driving it with tern-drive

```sh
$D launch
$D key f cmd && $D type bold && $D shot first      # "1 of 2", Ln 3
$D key g cmd && $D shot next                       # "2 of 2", Ln in the table
$D key / cmd && $D shot formatted                  # the table shows raw source around the match
$D key f cmd && $D type example && $D shot hidden  # the link URL, hidden in Formatted, is revealed
$D key escape && $D type Q && $D key s cmd && $D text | grep link
```

Proof: read the count in the field and `Ln/Col` in the status bar in each shot. After the last line, the saved file has `[link](https://Q.com)`, so the keystroke went to the document and not the field.

## Gotchas

- The selected match is the selection. In Formatted, selecting it reveals its block's raw source, which can reflow the lines below. Re-shoot before reading coordinates.
- Matches inside a table grid that is not being edited are counted but not highlighted. Stepping to one reveals the table as source, where it is highlighted.
- A match inside hidden markup (a link URL, `**`) has no highlight until it is selected, for the same reason.
- `tern-drive type` sends keystrokes, so it types into whatever has the focus. After ⌘/ the editor has the focus, not the field.
