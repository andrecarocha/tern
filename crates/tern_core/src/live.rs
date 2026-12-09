//! Live-preview policy for the Formatted view: which source bytes each line
//! hides or substitutes when the cursor is elsewhere, and which lines turn
//! into something else entirely (collapsed fences, rules, table rows).
//!
//! The top-level block containing the selection is "active" and shows its
//! raw source, so markup stays editable where the user is working.

use std::borrow::Cow;
use std::ops::{Range, RangeInclusive};

use crate::buffer::Buffer;
use crate::markdown::{Entity, Span, Structure};
use crate::table::Cell;

/// Draw `with` in place of the line-relative byte `range`. An empty `with`
/// hides the range.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Replace {
    pub range: Range<usize>,
    pub with: Cow<'static, str>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LineKind {
    Text,
    /// Pure markup with nothing to show: fences of non-empty code blocks,
    /// setext underlines and front matter fences.
    Collapsed,
    /// A thematic break, drawn as a horizontal line.
    Rule,
    TableRow {
        table: usize,
        row: TableRow,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TableRow {
    Head,
    /// The `| --- |` line, which the grid replaces with a border.
    Delimiter,
    Body(usize),
}

/// A task checkbox: line-relative range of `[ ]` / `[x]`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TaskBox {
    pub range: Range<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinePlan {
    pub kind: LineKind,
    /// Sorted, non-overlapping, on char boundaries.
    pub replace: Vec<Replace>,
    pub task: Option<TaskBox>,
}

/// The Formatted view of a document at one version. Holds only borrowed
/// doc-wide data; each line's plan is computed when it is asked for, so an
/// edit costs one parse plus the lines actually drawn.
#[derive(Clone, Copy)]
pub struct Live<'a> {
    buffer: &'a Buffer,
    spans: &'a [Span],
    structure: &'a Structure,
}

impl<'a> Live<'a> {
    /// `spans` and `structure` must come from `markdown::analyze` of
    /// `buffer`'s current text.
    pub fn new(buffer: &'a Buffer, spans: &'a [Span], structure: &'a Structure) -> Self {
        Self {
            buffer,
            spans,
            structure,
        }
    }

    /// Lines that show raw source for the byte range `selection`. A
    /// non-empty selection ending at the start of a line (a triple-clicked
    /// line, or shift+down) does not select that line, unless the line
    /// would collapse to nothing under the caret.
    pub fn active_for_selection(&self, selection: Range<usize>) -> Range<usize> {
        let first = self.buffer.line_for_offset(selection.start);
        let mut last = self.buffer.line_for_offset(selection.end);
        if selection.end > selection.start
            && last > first
            && self.buffer.line_range(last).start == selection.end
            && self
                .line(last, &(0..0))
                .is_none_or(|plan| plan.kind != LineKind::Collapsed)
        {
            last -= 1;
        }
        self.active_lines(first..=last)
    }

    /// Lines that show raw source: every top-level block touching the
    /// selected lines, plus the selected lines themselves.
    pub fn active_lines(&self, selected: RangeInclusive<usize>) -> Range<usize> {
        let (first, last) = (*selected.start(), *selected.end());
        let start = self
            .block_lines(first)
            .map_or(first, |r| r.start.min(first));
        let end = self
            .block_lines(last)
            .map_or(last + 1, |r| r.end.max(last + 1));
        start..end
    }

    /// How to draw line `ix`, or `None` to draw its source unchanged.
    pub fn line(&self, ix: usize, active: &Range<usize>) -> Option<LinePlan> {
        if active.contains(&ix) || ix >= self.buffer.line_count() {
            return None;
        }
        let range = self.buffer.line_range(ix);
        if let Some(kind) = self.table_row(ix, &range) {
            return Some(LinePlan {
                kind,
                replace: Vec::new(),
                task: None,
            });
        }
        let text = self.buffer.slice(range.clone());
        let (replace, task, all_markup) =
            line_plan(&text, range.start, self.spans, &self.structure.entities);
        let kind = if !all_markup {
            LineKind::Text
        } else if starts_in(&self.structure.rules, &range) {
            LineKind::Rule
        } else if starts_in(&self.structure.collapsed, &range) {
            LineKind::Collapsed
        } else {
            LineKind::Text
        };
        (kind != LineKind::Text || !replace.is_empty()).then_some(LinePlan {
            kind,
            replace,
            task,
        })
    }

    /// Line indices spanned by the top-level block on line `line`.
    fn block_lines(&self, line: usize) -> Option<Range<usize>> {
        let range = self.buffer.line_range(line);
        let blocks = &self.structure.blocks;
        let block = blocks.get(blocks.partition_point(|b| b.end <= range.start))?;
        let first = self.buffer.line_for_offset(block.start);
        let last = self
            .buffer
            .line_for_offset(block.end.max(block.start + 1) - 1);
        (first..=last).contains(&line).then_some(first..last + 1)
    }

    fn table_row(&self, ix: usize, range: &Range<usize>) -> Option<LineKind> {
        let tables = &self.structure.tables;
        let id = tables.partition_point(|t| t.range.end <= range.start);
        let table = tables.get(id).filter(|t| t.range.start <= range.end)?;
        let head = self.buffer.line_for_offset(table.range.start);
        let row = if ix == head {
            TableRow::Head
        } else if ix == head + 1 {
            TableRow::Delimiter
        } else {
            let start = |row: &Vec<Cell>| row.first().map_or(usize::MAX, |c| c.range.start);
            let r = table.rows.partition_point(|row| start(row) < range.start);
            if !table.rows.get(r).is_some_and(|row| start(row) <= range.end) {
                return None;
            }
            TableRow::Body(r)
        };
        Some(LineKind::TableRow { table: id, row })
    }
}

/// Whether one of the sorted `offsets` falls on the line at `range`.
fn starts_in(offsets: &[usize], range: &Range<usize>) -> bool {
    offsets
        .get(offsets.partition_point(|&o| o < range.start))
        .is_some_and(|&o| o < range.end)
}

/// Replacements for one line from its highlight spans and decoded entities,
/// its task box, and whether the line is nothing but hidden markup.
fn line_plan(
    line: &str,
    start: usize,
    spans: &[Span],
    entities: &[Entity],
) -> (Vec<Replace>, Option<TaskBox>, bool) {
    let end = start + line.len();
    let first = spans.partition_point(|s| s.range.end <= start);
    let mut replace: Vec<Replace> = Vec::new();
    let mut task = None;
    for span in spans[first..].iter().take_while(|s| s.range.start < end) {
        let floor = replace.last().map_or(0, |r| r.range.end);
        let mut range =
            (span.range.start.max(start) - start).max(floor)..span.range.end.min(end) - start;
        if range.is_empty() {
            continue;
        }
        if span.style.syntax {
            // A quote marker takes the space after it. It opens the line or
            // follows whitespace or another marker; an autolink's closing
            // `>` follows URL text and keeps its space.
            let gt = range.end - 1;
            if line[range.clone()].ends_with('>')
                && line[..gt]
                    .chars()
                    .next_back()
                    .is_none_or(|c| c.is_whitespace() || c == '>')
                && line[range.end..].starts_with([' ', '\t'])
            {
                range.end += 1;
            }
            // Whitespace between hidden quote markers goes with them.
            let joins = |last: &Replace| {
                last.range.end == range.start
                    || line[range.clone()].starts_with('>')
                        && line[last.range.end..range.start].trim().is_empty()
            };
            match replace.last_mut() {
                Some(last) if last.with.is_empty() && joins(last) => {
                    last.range.end = range.end;
                }
                _ => replace.push(Replace {
                    range,
                    with: Cow::Borrowed(""),
                }),
            }
        } else if span.style.list_marker {
            let with = match &line[range.clone()] {
                "-" | "*" | "+" => "•",
                "[ ]" => "☐",
                "[x]" | "[X]" => "☑",
                _ => continue,
            };
            if with != "•" {
                task = Some(TaskBox {
                    range: range.clone(),
                });
                // The checkbox stands in for a bullet right before it, as in
                // rendered Markdown.
                if let Some(bullet) = replace.last_mut()
                    && bullet.with == "•"
                    && line[bullet.range.end..range.start].trim().is_empty()
                {
                    bullet.range.end = range.start;
                    bullet.with = Cow::Borrowed("");
                }
            }
            replace.push(Replace {
                range,
                with: Cow::Borrowed(with),
            });
        }
    }
    // Entities are content, so they never overlap the markup above.
    let first = entities.partition_point(|e| e.range.end <= start);
    for entity in entities[first..].iter().take_while(|e| e.range.start < end) {
        let range = entity.range.start - start..entity.range.end.min(end) - start;
        let at = replace.partition_point(|r| r.range.start < range.start);
        let free = replace.get(at).is_none_or(|r| r.range.start >= range.end)
            && (at == 0 || replace[at - 1].range.end <= range.start);
        if free && !range.is_empty() {
            replace.insert(
                at,
                Replace {
                    range,
                    with: Cow::Owned(entity.text.clone()),
                },
            );
        }
    }
    debug_assert!(
        replace
            .windows(2)
            .all(|w| w[0].range.end <= w[1].range.start),
        "overlapping replaces in {line:?}: {replace:?}"
    );

    let mut shown = 0;
    let mut all_markup = !replace.is_empty();
    for r in &replace {
        all_markup &= r.with.is_empty()
            && line
                .get(shown..r.range.start)
                .is_none_or(|gap| gap.trim().is_empty());
        shown = r.range.end;
    }
    all_markup &= line.get(shown..).is_none_or(|rest| rest.trim().is_empty());
    (replace, task, all_markup)
}

/// A line as drawn: its display text and the mapping between display and
/// line-relative buffer offsets.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DisplayLine {
    pub text: String,
    pub segments: Vec<Segment>,
    len: usize,
}

/// A stretch of the line drawn either as-is or substituted.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Segment {
    pub buffer: Range<usize>,
    pub display: Range<usize>,
    pub substituted: bool,
}

impl DisplayLine {
    pub fn new(line: &str, replace: &[Replace]) -> Self {
        let mut text = String::with_capacity(line.len());
        let mut segments = Vec::new();
        let mut at = 0;
        let mut push = |buffer: Range<usize>, shown: &str, substituted: bool| {
            let start = text.len();
            text.push_str(shown);
            segments.push(Segment {
                buffer,
                display: start..text.len(),
                substituted,
            });
        };
        for r in replace {
            if r.range.start > at {
                push(at..r.range.start, &line[at..r.range.start], false);
            }
            push(r.range.clone(), &r.with, true);
            at = r.range.end;
        }
        if at < line.len() {
            push(at..line.len(), &line[at..], false);
        }
        Self {
            text,
            segments,
            len: line.len(),
        }
    }

    pub fn to_display(&self, offset: usize) -> usize {
        self.segments
            .iter()
            .find(|s| offset < s.buffer.end)
            .map_or(self.text.len(), |s| {
                if s.substituted {
                    s.display.start
                } else {
                    s.display.start + offset.saturating_sub(s.buffer.start)
                }
            })
    }

    /// A display offset next to hidden markup maps to the shown text before
    /// the markup when there is some, so a click just after `bold` in
    /// `**bold**` lands inside the delimiters.
    pub fn to_buffer(&self, ix: usize) -> usize {
        for s in &self.segments {
            if s.substituted {
                if s.display.contains(&ix) {
                    return if ix == s.display.start {
                        s.buffer.start
                    } else {
                        s.buffer.end
                    };
                }
            } else if s.display.start <= ix && ix <= s.display.end {
                return s.buffer.start + ix - s.display.start;
            }
        }
        self.len
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::markdown::analyze;

    struct Doc {
        buffer: Buffer,
        spans: Vec<Span>,
        structure: Structure,
    }

    impl Doc {
        fn live(&self) -> Live<'_> {
            Live::new(&self.buffer, &self.spans, &self.structure)
        }

        fn line(&self, ix: usize, active: &Range<usize>) -> Option<LinePlan> {
            self.live().line(ix, active)
        }

        fn active_lines(&self, selected: RangeInclusive<usize>) -> Range<usize> {
            self.live().active_lines(selected)
        }
    }

    fn plan_of(text: &str) -> Doc {
        let (spans, structure) = analyze(text);
        Doc {
            buffer: Buffer::from(text),
            spans,
            structure,
        }
    }

    fn hidden(text: &str) -> Vec<&str> {
        let plan = plan_of(text);
        let line = plan.line(0, &(usize::MAX..usize::MAX)).unwrap();
        line.replace
            .iter()
            .map(|r| &text[r.range.clone()])
            .collect()
    }

    fn shown(text: &str) -> String {
        let plan = plan_of(text);
        let line = plan.line(0, &(usize::MAX..usize::MAX)).unwrap();
        let first = Buffer::from(text).line(0);
        DisplayLine::new(&first, &line.replace).text
    }

    const NONE_ACTIVE: Range<usize> = usize::MAX..usize::MAX;

    #[test]
    fn heading_hashes_hidden() {
        assert_eq!(hidden("## Title"), ["## "]);
        assert_eq!(shown("## Title"), "Title");
    }

    #[test]
    fn strong_link_and_code_delimiters_hidden() {
        assert_eq!(hidden("a **b** c"), ["**", "**"]);
        assert_eq!(hidden("[t](u)"), ["[", "](u)"]);
        assert_eq!(shown("see [t](http://x.y) `code`"), "see t code");
        assert_eq!(hidden("`x`"), ["`", "`"]);
    }

    #[test]
    fn quote_marker_and_its_space_hidden() {
        assert_eq!(hidden("> quoted"), ["> "]);
        assert_eq!(hidden(">\tquoted"), [">\t"]);
        assert_eq!(shown(">\ttab quote"), "tab quote");
    }

    #[test]
    fn every_line_of_a_nested_quote_hides_all_markers() {
        let text = "> > nested quote\n> > second nested line\n";
        let plan = plan_of(text);
        let buffer = Buffer::from(text);
        for (ix, want) in [(0, "nested quote"), (1, "second nested line")] {
            let line = plan.line(ix, &NONE_ACTIVE).unwrap();
            assert_eq!(DisplayLine::new(&buffer.line(ix), &line.replace).text, want);
        }
    }

    fn shown_lines(text: &str) -> Vec<Option<String>> {
        let plan = plan_of(text);
        (0..plan.buffer.line_count())
            .map(|ix| {
                let raw = plan.buffer.line(ix);
                match plan.line(ix, &NONE_ACTIVE) {
                    None => Some(raw.to_string()),
                    Some(line) if line.kind == LineKind::Collapsed => None,
                    Some(line) => Some(DisplayLine::new(&raw, &line.replace).text),
                }
            })
            .collect()
    }

    #[test]
    fn quoted_code_keeps_its_gt_text() {
        let lines = shown_lines("> ```r\n> > print(x)\n> >>> 1 + 1\n> ```\n");
        assert_eq!(lines[1].as_deref(), Some("> print(x)"));
        assert_eq!(lines[2].as_deref(), Some(">>> 1 + 1"));
        assert_eq!(lines[0], None);
        assert_eq!(lines[3], None);
    }

    #[test]
    fn quote_prefix_inside_a_multi_line_code_span_or_inline_html_is_hidden() {
        let lines = shown_lines("> a `code\n> span` b\n");
        assert_eq!(lines[1].as_deref(), Some("span b"));
        let lines = shown_lines("> a <span\n> class=\"x\">t</span>\n");
        assert_eq!(lines[1].as_deref(), Some("class=\"x\">t</span>"));
    }

    #[test]
    fn tab_indented_items_show_bullets_and_boxes() {
        let lines = shown_lines("- a\n\t- child\n\t- [ ] task\n");
        assert_eq!(lines[1].as_deref(), Some("\t• child"));
        assert_eq!(lines[2].as_deref(), Some("\t☐ task"));
        assert_eq!(shown(">\t- a"), "• a");
    }

    #[test]
    fn whitespace_between_nested_markers_is_hidden() {
        assert_eq!(shown("> \t> x"), "x");
        assert_eq!(shown(">  > x"), "x");
    }

    #[test]
    fn setext_heading_starting_with_a_hash_keeps_it() {
        let lines = shown_lines("#hashtag\n===\n");
        assert_eq!(lines[0].as_deref(), Some("#hashtag"));
        assert_eq!(lines[1], None);
    }

    #[test]
    fn unterminated_fence_keeps_a_shorter_fence_line_as_body() {
        let text = "````\ncode\n```\n";
        let plan = plan_of(text);
        let kind = |ix| plan.line(ix, &NONE_ACTIVE).map(|l| l.kind);
        assert_eq!(kind(0), Some(LineKind::Collapsed));
        assert_eq!(kind(1), None);
        assert_eq!(kind(2), None);
    }

    #[test]
    fn plain_lines_need_no_plan() {
        let plan = plan_of("just text\n\n");
        assert!(plan.line(0, &NONE_ACTIVE).is_none());
        assert!(plan.line(1, &NONE_ACTIVE).is_none());
    }

    #[test]
    fn fences_and_setext_underlines_collapse_rules_stay() {
        let text = "```rust\nlet x;\n```\n\nTitle\n=====\n\n---\n";
        let plan = plan_of(text);
        let kind = |ix| plan.line(ix, &NONE_ACTIVE).map(|l| l.kind);
        assert_eq!(kind(0), Some(LineKind::Collapsed));
        assert_eq!(kind(1), None);
        assert_eq!(kind(2), Some(LineKind::Collapsed));
        assert_eq!(kind(4), None);
        assert_eq!(kind(5), Some(LineKind::Collapsed));
        assert_eq!(kind(7), Some(LineKind::Rule));
    }

    #[test]
    fn front_matter_fences_collapse_and_later_rules_stay() {
        let text = "---\ntitle: Hello\ntags: [a, b]\n---\n\nText\n\n---\n";
        let plan = plan_of(text);
        let kind = |ix| plan.line(ix, &NONE_ACTIVE).map(|l| l.kind);
        assert_eq!(kind(0), Some(LineKind::Collapsed));
        assert_eq!(kind(1), None);
        assert_eq!(kind(2), None);
        assert_eq!(kind(3), Some(LineKind::Collapsed));
        assert_eq!(kind(7), Some(LineKind::Rule));
        assert_eq!(plan.active_lines(1..=1), 0..4);
    }

    #[test]
    fn front_matter_after_a_byte_order_mark_collapses() {
        let plan = plan_of("\u{feff}---\ntitle: Hello\n---\n\nText\n");
        let kind = |ix| plan.line(ix, &NONE_ACTIVE).map(|l| l.kind);
        assert_eq!(kind(0), Some(LineKind::Collapsed));
        assert_eq!(kind(1), None);
        assert_eq!(kind(2), Some(LineKind::Collapsed));
    }

    #[test]
    fn front_matter_only_document() {
        let plan = plan_of("---\ntitle: Hello\n---");
        let kind = |ix| plan.line(ix, &NONE_ACTIVE).map(|l| l.kind);
        assert_eq!(kind(0), Some(LineKind::Collapsed));
        assert_eq!(kind(1), None);
        assert_eq!(kind(2), Some(LineKind::Collapsed));
    }

    #[test]
    fn front_matter_with_crlf_endings_collapses() {
        let plan = plan_of("---\r\ntitle: Hello\r\n---\r\n\r\nText\r\n");
        let kind = |ix| plan.line(ix, &NONE_ACTIVE).map(|l| l.kind);
        assert_eq!(kind(0), Some(LineKind::Collapsed));
        assert_eq!(kind(1), None);
        assert_eq!(kind(2), Some(LineKind::Collapsed));
    }

    #[test]
    fn list_markers_and_task_boxes_are_substituted() {
        let text = "- one\n- [ ] todo\n* [x] done\n1. first\n";
        let plan = plan_of(text);
        let buffer = Buffer::from(text);
        let show = |ix| {
            let line = plan.line(ix, &NONE_ACTIVE).unwrap();
            DisplayLine::new(&buffer.line(ix), &line.replace).text
        };
        assert_eq!(show(0), "• one");
        assert_eq!(show(1), "☐ todo");
        assert_eq!(show(2), "☑ done");
        assert!(plan.line(3, &NONE_ACTIVE).is_none());
        let task = plan.line(1, &NONE_ACTIVE).unwrap().task.clone().unwrap();
        assert_eq!(&buffer.line(1)[task.range], "[ ]");
    }

    #[test]
    fn table_lines_map_to_one_table() {
        let text = "intro\n\n| a | b |\n|---|:-:|\n| 1 | **2** |\n| 3 | 4 |\n\nafter\n";
        let plan = plan_of(text);
        assert_eq!(plan.structure.tables.len(), 1);
        let kind = |ix| plan.line(ix, &NONE_ACTIVE).map(|l| l.kind);
        let row = |row| Some(LineKind::TableRow { table: 0, row });
        assert_eq!(kind(2), row(TableRow::Head));
        assert_eq!(kind(3), row(TableRow::Delimiter));
        assert_eq!(kind(4), row(TableRow::Body(0)));
        assert_eq!(kind(5), row(TableRow::Body(1)));
        assert_eq!(kind(0), None);
        assert_eq!(kind(7), None);
        assert!(plan.line(4, &NONE_ACTIVE).unwrap().replace.is_empty());
    }

    #[test]
    fn active_block_shows_raw_source() {
        let text = "# Head\n\n| a |\n|---|\n| **1** |\n\n```\ncode\n```\n";
        let plan = plan_of(text);
        let active = plan.active_lines(4..=4);
        assert_eq!(active, 2..5);
        for ix in active.clone() {
            assert!(plan.line(ix, &active).is_none());
        }
        assert!(plan.line(0, &active).is_some());
        assert!(plan.line(6, &active).is_some());

        let in_code = plan.active_lines(7..=7);
        assert_eq!(in_code, 6..9);
        assert!(plan.line(6, &in_code).is_none());
    }

    #[test]
    fn selection_ending_at_a_line_start_leaves_that_line_formatted() {
        let plan = plan_of("# Title\nParagraph\n\nnext\n");
        let live = plan.live();
        assert_eq!(live.active_for_selection(0..8), 0..1);
        assert_eq!(live.active_for_selection(0..9), 0..2);
        assert_eq!(live.active_for_selection(8..8), 1..2);
        assert_eq!(live.active_for_selection(3..3), 0..1);
    }

    #[test]
    fn selection_ending_on_a_fence_line_keeps_the_fence_visible() {
        // A triple-clicked line above a fence ends the selection at the
        // fence's start; a collapsed fence there would hide the caret line.
        let text = "above\n```\ncode\n```\n";
        let plan = plan_of(text);
        let live = plan.live();
        let active = live.active_for_selection(0..6);
        assert!(active.contains(&1), "fence line is active: {active:?}");
        assert_ne!(
            live.line(1, &active).map(|l| l.kind),
            Some(LineKind::Collapsed)
        );
    }

    /// Whitespace-sensitive: the oracle in `tests/shown_oracle.rs` ignores
    /// whitespace, so the space after each `>` is pinned here.
    #[test]
    fn quote_markers_take_one_space_and_autolinks_keep_theirs() {
        let cases: &[(&str, &[&str])] = &[
            ("> a\n", &["a"]),
            (">a\n", &["a"]),
            (">  a\n", &[" a"]),
            ("> > a\n", &["a"]),
            (">> a\n", &["a"]),
            ("<https://x> next\n", &["https://x next"]),
            ("> <https://x> next\n", &["https://x next"]),
            ("a <https://x>\tb\n", &["a https://x\tb"]),
            (
                "> See [the long\n> documentation page](https://x)\n",
                &["See the long", "documentation page"],
            ),
            (
                "> > See [a\n> > b](https://x) <https://y> c\n",
                &["See a", "b https://y c"],
            ),
            ("> a <https://x\n> b\n", &["a <https://x", "b"]),
        ];
        for (text, want) in cases {
            let got: Vec<_> = shown_lines(text)
                .into_iter()
                .take(want.len())
                .map(|l| l.unwrap_or_default())
                .collect();
            assert_eq!(&got, want, "{text:?}");
        }
    }

    #[test]
    fn escapes_autolinks_and_reference_links_show_their_text() {
        assert_eq!(shown("\\*lit\\* 1\\. \\\\"), "*lit* 1. \\");
        assert_eq!(
            shown("<https://x.y> and <me@x.y>."),
            "https://x.y and me@x.y."
        );
        let lines = shown_lines("[text][d] [d][] [d]\n\n[d]: /u\n");
        assert_eq!(lines[0].as_deref(), Some("text d d"));
        assert_eq!(lines[2].as_deref(), Some(""));
    }

    #[test]
    fn hard_break_backslash_hidden() {
        let lines = shown_lines("one\\\ntwo\n");
        assert_eq!(lines[0].as_deref(), Some("one"));
        assert_eq!(lines[1].as_deref(), Some("two"));
    }

    #[test]
    fn entity_is_one_display_char_over_its_whole_range() {
        let line = "AT&amp;T &copy;";
        let replace = plan_of(line).line(0, &NONE_ACTIVE).unwrap().replace;
        let map = DisplayLine::new(line, &replace);
        assert_eq!(map.text, "AT&T ©");
        for b in 2..7 {
            assert_eq!(map.to_display(b), 2, "buffer {b}");
        }
        assert_eq!(map.to_display(7), 3);
        assert_eq!(map.to_buffer(2), 2);
        assert_eq!(map.to_buffer(3), 7);
        assert_eq!(map.to_buffer(map.text.len()), line.len());
        assert_eq!(map.to_display(line.len()), map.text.len());
        for (d, _) in map.text.char_indices() {
            assert_eq!(map.to_display(map.to_buffer(d)), d);
        }

        let line = "a &fjlig; b";
        let replace = plan_of(line).line(0, &NONE_ACTIVE).unwrap().replace;
        let map = DisplayLine::new(line, &replace);
        assert_eq!(map.text, "a fj b");
        assert_eq!(map.to_buffer(2), 2);
        assert_eq!(
            map.to_buffer(3),
            9,
            "inside the substitution maps to its end"
        );
        assert_eq!(map.to_display(9), 4);
    }

    #[test]
    fn blank_line_activates_only_itself() {
        let plan = plan_of("# A\n\n# B\n");
        assert_eq!(plan.active_lines(1..=1), 1..2);
        assert_eq!(plan.active_lines(0..=2), 0..3);
    }

    #[test]
    fn display_map_round_trips() {
        let line = "a **b** [t](u)";
        let replace = plan_of(line).line(0, &NONE_ACTIVE).unwrap().replace.clone();
        let map = DisplayLine::new(line, &replace);
        assert_eq!(map.text, "a b t");
        assert_eq!(map.to_display(0), 0);
        assert_eq!(map.to_display(2), 2);
        assert_eq!(map.to_display(4), 2);
        assert_eq!(map.to_display(5), 3);
        assert_eq!(map.to_display(line.len()), map.text.len());
        assert_eq!(map.to_buffer(2), 2);
        assert_eq!(map.to_buffer(3), 5);
        assert_eq!(map.to_buffer(4), 8);
        assert_eq!(map.to_buffer(5), 10);
        let bold = DisplayLine::new(
            "**b**",
            &plan_of("**b**").line(0, &NONE_ACTIVE).unwrap().replace,
        );
        assert_eq!(bold.to_buffer(0), 2);
        assert_eq!(bold.to_buffer(1), 3);
        for ix in 0..=map.text.len() {
            assert_eq!(map.to_display(map.to_buffer(ix)), ix);
        }
    }

    #[test]
    fn display_map_with_substitution() {
        let map = DisplayLine::new(
            "- x",
            &[Replace {
                range: 0..1,
                with: "•".into(),
            }],
        );
        assert_eq!(map.text, "• x");
        assert_eq!(map.to_display(1), "•".len());
        assert_eq!(map.to_buffer(0), 0);
        assert_eq!(map.to_buffer("• ".len()), 2);
    }

    #[test]
    fn task_box_absorbs_only_an_adjacent_bullet() {
        assert_eq!(shown("- > 1. [ ] task"), "• 1. ☐ task");
        assert_eq!(shown("* > 2) [x] y"), "• 2) ☑ y");
        assert_eq!(shown("+ > 1. [x] t"), "• 1. ☑ t");
        assert_eq!(shown("- 1. [ ] x"), "• 1. ☐ x");
        assert_eq!(shown("- [ ] x"), "☐ x");
        assert_eq!(shown("> - [x] q"), "☑ q");
    }

    #[test]
    fn empty_heading_keeps_a_visible_line() {
        for text in ["#", "## ", "# \n\npara\n"] {
            let line = plan_of(text).line(0, &NONE_ACTIVE).unwrap();
            assert_eq!(line.kind, LineKind::Text, "{text:?}");
            assert_eq!(shown(text), "", "{text:?}");
        }
    }

    #[test]
    fn empty_code_block_keeps_its_fences() {
        let plan = plan_of("```\n```\n\n~~~rust\n~~~\n\n```\n");
        for ix in [0, 1, 3, 4, 6] {
            let kind = plan.line(ix, &NONE_ACTIVE).map(|l| l.kind);
            assert_ne!(kind, Some(LineKind::Collapsed), "line {ix}");
        }
        let blank_body = plan_of("```\n\n```\n");
        let kind = |ix| blank_body.line(ix, &NONE_ACTIVE).map(|l| l.kind);
        assert_eq!(kind(0), Some(LineKind::Collapsed));
        assert_eq!(kind(1), None);
        assert_eq!(kind(2), Some(LineKind::Collapsed));
    }

    /// Every line built from a mix of block prefixes plans without panicking,
    /// with sorted, non-overlapping replacements whose display map round-trips
    /// on char boundaries.
    #[test]
    fn plan_is_well_formed_for_prefix_combinations() {
        const PREFIXES: &[&str] = &[
            "- ", "* ", "+ ", "1. ", "2) ", "> ", "[ ] ", "[x] ", "# ", "  ", "\t", "**",
        ];
        const TAILS: &[&str] = &[
            "text é ⌘ 😀",
            "**b é** `⌘` [😀](u)",
            "",
            "---",
            "```",
            "&copy;\\*&amp;<a@b.c>&fjlig;",
        ];
        let n = PREFIXES.len();
        let lines: Vec<String> = (0..n.pow(4))
            .map(|i| {
                let prefix: String = (0..4).map(|d| PREFIXES[i / n.pow(d) % n]).collect();
                format!("{prefix}{}", TAILS[i % TAILS.len()])
            })
            .collect();
        for line in &lines {
            check_well_formed(line);
        }
        check_well_formed(&lines.join("\n"));
    }

    fn check_well_formed(text: &str) {
        let doc = plan_of(text);
        for ix in 0..doc.buffer.line_count() {
            let Some(plan) = doc.line(ix, &NONE_ACTIVE) else {
                continue;
            };
            let line = doc.buffer.line(ix);
            for w in plan.replace.windows(2) {
                assert!(w[0].range.end <= w[1].range.start, "{line:?}: {plan:?}");
            }
            for r in &plan.replace {
                assert!(r.range.start < r.range.end && r.range.end <= line.len());
                assert!(line.is_char_boundary(r.range.start) && line.is_char_boundary(r.range.end));
            }
            if let Some(task) = &plan.task {
                assert!(matches!(&line[task.range.clone()], "[ ]" | "[x]" | "[X]"));
            }
            let map = DisplayLine::new(&line, &plan.replace);
            for (b, _) in line.char_indices().chain([(line.len(), ' ')]) {
                let d = map.to_display(b);
                assert!(map.text.is_char_boundary(d), "{line:?} buffer {b} -> {d}");
            }
            for (d, _) in map.text.char_indices().chain([(map.text.len(), ' ')]) {
                let b = map.to_buffer(d);
                assert!(
                    b <= line.len() && line.is_char_boundary(b),
                    "{line:?} display {d} -> {b}"
                );
                // Inside a multi-char substitution (`&fjlig;` shows "fj")
                // there is no buffer offset; it maps to the substitution's end.
                let want = map
                    .segments
                    .iter()
                    .find(|s| s.substituted && s.display.start < d && d < s.display.end)
                    .map_or(d, |s| s.display.end);
                assert_eq!(
                    map.to_display(b),
                    want,
                    "{line:?} display {d} -> buffer {b}"
                );
            }
        }
    }
}
