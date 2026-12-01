//! GFM tables as rows of styled cells, for the Formatted view's grid. Built
//! from the same parse as the highlight spans (see `markdown::analyze`).

use std::hash::{DefaultHasher, Hash, Hasher};
use std::ops::Range;

use pulldown_cmark::{Alignment, Event, Tag, TagEnd};

use crate::markdown::{Style, unbreak};

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Table {
    /// Source byte range of the whole table.
    pub range: Range<usize>,
    /// Hash of everything column widths depend on: the column count and each
    /// cell's rendered text and styles. Computed during the parse so a renderer
    /// can key layout caches on it. Source text alone is not enough, since a
    /// link reference definition elsewhere changes how a cell renders.
    pub content_hash: u64,
    pub align: Vec<Align>,
    pub head: Vec<Cell>,
    /// Every row has exactly `head.len()` cells.
    pub rows: Vec<Vec<Cell>>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Cell {
    pub content: Inline,
    /// Source byte range of the cell. Cells padded onto a short row get an
    /// empty range at the row's end.
    pub range: Range<usize>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Align {
    None,
    Left,
    Center,
    Right,
}

/// Plain text plus contiguous styled runs that exactly cover it.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct Inline {
    pub text: String,
    pub runs: Vec<InlineRun>,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InlineRun {
    /// Length in bytes of `Inline::text`.
    pub len: usize,
    pub style: Style,
}

impl Inline {
    fn push(&mut self, text: &str, style: Style) {
        if text.is_empty() {
            return;
        }
        self.text.push_str(text);
        match self.runs.last_mut() {
            Some(last) if last.style == style => last.len += text.len(),
            _ => self.runs.push(InlineRun {
                len: text.len(),
                style,
            }),
        }
    }
}

/// Collects one table from the parser events after its start tag.
pub(crate) struct TableBuilder {
    table: Table,
    row: Vec<Cell>,
    cell: Option<Cell>,
    /// Styles of the inline elements open in the current cell.
    styles: Vec<Style>,
}

impl TableBuilder {
    pub(crate) fn new(align: &[Alignment], range: Range<usize>) -> Self {
        let align = align
            .iter()
            .map(|a| match a {
                Alignment::None => Align::None,
                Alignment::Left => Align::Left,
                Alignment::Center => Align::Center,
                Alignment::Right => Align::Right,
            })
            .collect();
        Self {
            table: Table {
                range,
                content_hash: 0,
                align,
                head: Vec::new(),
                rows: Vec::new(),
            },
            row: Vec::new(),
            cell: None,
            styles: Vec::new(),
        }
    }

    /// Feeds the next event. Returns true at the table's end tag.
    pub(crate) fn push(&mut self, event: &Event, range: Range<usize>) -> bool {
        match event {
            Event::Start(Tag::TableCell) => {
                self.styles.clear();
                self.cell = Some(Cell {
                    content: Inline::default(),
                    range,
                });
            }
            Event::End(TagEnd::TableCell) => self.row.extend(self.cell.take()),
            Event::End(TagEnd::TableHead) => self.table.head = std::mem::take(&mut self.row),
            Event::End(TagEnd::TableRow) => self.table.rows.push(std::mem::take(&mut self.row)),
            Event::End(TagEnd::Table) => return true,
            _ => {
                let Some(cell) = &mut self.cell else {
                    return false;
                };
                let mut style = Style::default();
                for s in &self.styles {
                    style.merge(s);
                }
                let content = &mut cell.content;
                match event {
                    Event::Text(t) => content.push(&unbreak(t), style),
                    Event::Code(t) | Event::InlineMath(t) | Event::DisplayMath(t) => {
                        style.code = true;
                        content.push(t, style);
                    }
                    Event::InlineHtml(t) => {
                        style.html = true;
                        content.push(t, style);
                    }
                    Event::FootnoteReference(label) => content.push(&format!("[{label}]"), style),
                    Event::SoftBreak => content.push(" ", style),
                    Event::HardBreak => content.push("\n", style),
                    Event::Start(tag) => self.styles.push(match tag {
                        Tag::Emphasis => Style {
                            emphasis: true,
                            ..Default::default()
                        },
                        Tag::Strong => Style {
                            strong: true,
                            ..Default::default()
                        },
                        Tag::Strikethrough => Style {
                            strikethrough: true,
                            ..Default::default()
                        },
                        Tag::Link { .. } | Tag::Image { .. } => Style {
                            link: true,
                            ..Default::default()
                        },
                        _ => Style::default(),
                    }),
                    Event::End(_) => {
                        self.styles.pop();
                    }
                    _ => {}
                }
            }
        }
        false
    }

    pub(crate) fn finish(mut self) -> Table {
        let width = self.table.head.len();
        for row in &mut self.table.rows {
            let end = row.last().map_or(0, |c| c.range.end);
            row.resize(
                width,
                Cell {
                    content: Inline::default(),
                    range: end..end,
                },
            );
        }
        let mut hasher = DefaultHasher::new();
        for row in std::iter::once(&self.table.head).chain(&self.table.rows) {
            row.len().hash(&mut hasher);
            for cell in row {
                cell.content.hash(&mut hasher);
            }
        }
        self.table.content_hash = hasher.finish();
        self.table
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::analyze;

    fn tables(text: &str) -> Vec<Table> {
        analyze(text).1.tables
    }

    const KEYBOARD_TABLE: &str = "\
| Action | Shortcut |
| --- | --- |
| New / Open / Save / Save As | ⌘N / ⌘O / ⌘S / ⇧⌘S |
| Bold / Italic / Inline code / Strikethrough | ⌘B / ⌘I / ⌘E / ⇧⌘X |
| Insert link | ⌘K |
| Heading 1 / 2 / 3 / Paragraph | ⌘1 / ⌘2 / ⌘3 / ⌘0 |
| Indent / Outdent | Tab / ⇧Tab |
| Toggle outline | ⌘\\\\ |
| Undo / Redo | ⌘Z / ⇧⌘Z |
";

    #[test]
    fn keyboard_table_becomes_a_grid() {
        let text = format!("## Keyboard shortcuts\n\n{KEYBOARD_TABLE}");
        let tables = tables(&text);
        assert_eq!(tables.len(), 1);
        let Table {
            range,
            align,
            head,
            rows,
            ..
        } = &tables[0];
        assert_eq!(align, &[Align::None, Align::None]);
        assert_eq!(head.len(), 2);
        assert_eq!(head[0].content.text, "Action");
        assert_eq!(rows.len(), 7);
        assert!(rows.iter().all(|r| r.len() == 2));
        assert_eq!(rows[1][1].content.text, "⌘B / ⌘I / ⌘E / ⇧⌘X");
        assert_eq!(rows[5][1].content.text, "⌘\\");
        for cell in head.iter().chain(rows.iter().flatten()) {
            let text = &cell.content.text;
            assert!(!text.contains('|'), "pipe leaked into {text:?}");
        }
        assert_eq!(&text[range.clone()], KEYBOARD_TABLE);
        assert_eq!(text[rows[2][0].range.clone()].trim(), "Insert link");
    }

    #[test]
    fn table_rows_are_padded_and_truncated_to_header() {
        let text = "| a | b | c |\n|:--|:-:|--:|\n| 1 |\n| 1 | 2 | 3 | 4 |\n";
        let Table {
            align, head, rows, ..
        } = &tables(text)[0];
        assert_eq!(align, &[Align::Left, Align::Center, Align::Right]);
        assert_eq!(head.len(), 3);
        assert!(rows.iter().all(|r| r.len() == 3));
        assert_eq!(rows[0][1].content.text, "");
        assert!(rows[0][1].range.is_empty());
        assert_eq!(rows[1][2].content.text, "3");
    }

    #[test]
    fn decoded_line_breaks_in_a_cell_stay_on_one_line() {
        let text = "| h |\n|---|\n| x&#10;y&#13;z&nbsp;w |\n";
        let cell = &tables(text)[0].rows[0][0].content;
        assert_eq!(cell.text, "x y z\u{a0}w");
    }

    #[test]
    fn cell_delimiters_removed_and_styles_kept() {
        let text = "| h |\n|---|\n| a *b* `c` ~~d~~ [the **bold** docs](https://x.y) |\n";
        let cell = &tables(text)[0].rows[0][0].content;
        assert_eq!(cell.text, "a b c d the bold docs");
        assert_eq!(
            cell.runs.iter().map(|r| r.len).sum::<usize>(),
            cell.text.len()
        );
        let mut at = 0;
        let mut found = Vec::new();
        for run in &cell.runs {
            found.push((&cell.text[at..at + run.len], run.style));
            at += run.len;
        }
        let style = |t: &str| found.iter().find(|(s, _)| *s == t).unwrap().1;
        assert!(style("b").emphasis);
        assert!(style("c").code);
        assert!(style("d").strikethrough);
        assert!(style("bold").strong && style("bold").link);
        assert!(style(" docs").link && !style(" docs").strong);
    }

    #[test]
    fn content_hash_follows_rendered_cells_not_source_position() {
        let table = "| a | b |\n|---|---|\n| 1 | [manual] |\n";
        let hash = |text: &str| tables(text)[0].content_hash;
        assert_eq!(hash(table), hash(&format!("Intro paragraph.\n\n{table}")));
        assert_eq!(
            hash(table),
            hash("|a|b|\n|-|-|\n|  1  |  [manual]  |\n"),
            "same rendered cells, different spacing"
        );
        assert_ne!(hash(table), hash("| a | b |\n|---|---|\n| 1 | 3 |\n"));
        let defined = format!("{table}\n[manual]: https://example.com/a-long-url\n");
        assert_ne!(
            hash(table),
            hash(&defined),
            "a reference definition turns the cell into a link"
        );
        assert_ne!(
            hash(table),
            hash("| a | b | c |\n|---|---|---|\n| 1 | [manual] |\n")
        );
    }

    #[test]
    fn tables_nested_in_containers_are_found() {
        let text = "> | a |\n> |---|\n> | 1 |\n\n- | b |\n  |---|\n";
        let tables = tables(text);
        assert_eq!(tables.len(), 2);
        assert_eq!(tables[0].rows[0][0].content.text, "1");
        assert_eq!(tables[1].head[0].content.text, "b");
    }
}
