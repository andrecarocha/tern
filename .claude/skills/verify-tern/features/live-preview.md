# Live preview rendering (Formatted)

In Formatted mode, Markdown syntax is hidden on every line outside the top-level block(s) holding the selection. The active block shows raw source for editing.

## Sub-features

- Inline: `**bold**`, `*italic*`, `` `code` ``, `~~strike~~`, `[link](url)` render without delimiters.
- Headings: `#` hidden when inactive. The setext underline collapses.
- Lists: `-`/`*`/`+` show as •. Ordered numbers stay.
- Quotes: `>` hidden, with a left bar.
- Rules: `---` draws a thin line.
- Code fences: fence lines collapse, and the body stays in a mono band.
- Reveal: moving the caret into a block shows its raw markup. Leaving hides it again.

## How to get to it (user POV)

Switch to Formatted, then move around with arrows or clicks.

## Driving it with tern-drive

```sh
$D launch && $D click 1045 18 && $D shot formatted
$D click 400 154 && $D shot paragraph-active   # "Some bold, italic..." line in the fixture
$D key down && $D key down && $D shot moved-off
```

Proof: in `paragraph-active` that line shows `**`, backticks and `(https://example.com)`, while other lines stay clean. In `moved-off` the paragraph is clean again and the new caret block is raw. Read `Ln/Col` in each shot.

## Gotchas

- Revealing a block reflows the lines below it, because raw lines and rendered lines differ in height (tables especially). Re-shoot before clicking anything below a block you just activated.
- Off-screen line heights are estimates until they scroll into view, so after a toggle on a long file, scroll positions can drift by a few points.
- Links are not ⌘-clickable in Formatted. A click places the caret. This is a known gap.
