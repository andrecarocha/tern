# Tables (grid ↔ raw)

GFM tables render as a painted grid in Formatted when the caret is outside the table. Clicking into the grid puts the caret in that cell's source and reveals the raw `| ... |` lines for editing. Leaving re-renders the grid.

## Sub-features

- Bold header row on the code-background fill, with 1 px borders.
- Column alignment from the delimiter row (`:---`, `:---:`, `---:`).
- Inline styles in cells (bold, code, links) with markup hidden.
- Click a cell to get raw source with the caret in that cell.
- Typing in raw mode edits the file. Leaving shows the updated grid.

## How to get to it (user POV)

Open a file with a table, switch to Formatted, click a cell, type, then click elsewhere.

## Driving it with tern-drive

Proven run (fixture, 2026-11-30):

```sh
$D launch && $D click 1045 18 && $D shot grid    # grid at y≈608–708; cell "a" ≈ (330, 657)
$D click 330 657 && $D shot raw                  # raw pipes visible; status bar Ln 24, Col 4
$D type Q && $D key s cmd
$D click 600 300 && $D shot grid-after-edit      # cell now reads "aQ"
$D text | grep '^| aQ |'                         # saved file contains the edit
```

For README.md, click the outline entry "Keyboard shortcuts" first to bring the table into view.

## Gotchas

- The raw table is shorter than the grid, so after reveal the rows move up. Coordinates taken from the grid shot are wrong for the raw shot.
- A click in a cell that contains inline markup (`**bold**`, `` `code` ``) lands at the start of the cell text, not on the exact character. Plain cells are character-precise.
- Very wide tables wrap or shrink their wide columns. This is not visually verified yet.
