//! Markdown analysis: syntax highlighting spans, document outline, stats.
//!
//! Highlighting runs pulldown-cmark over the whole document and flattens the
//! nested element ranges into a contiguous list of styled runs. pulldown-cmark
//! parses hundreds of MB/s, so a full re-parse per edit is well under a
//! millisecond for typical notes. Incremental (block-level) re-highlighting is
//! on the roadmap for very large files.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, Options, Parser, Tag, TagEnd};

/// Visual attributes of a run of text. Combined when elements nest
/// (e.g. bold inside a heading).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct Style {
    /// 1..=6 for headings, 0 otherwise.
    pub heading: u8,
    pub strong: bool,
    pub emphasis: bool,
    pub strikethrough: bool,
    pub code: bool,
    pub code_block: bool,
    pub link: bool,
    pub url: bool,
    pub quote: bool,
    /// Markup characters (`#`, `**`, backticks, fences...) drawn de-emphasized.
    pub syntax: bool,
    /// List bullets, numbers, and task boxes, drawn with the accent color.
    pub list_marker: bool,
    pub html: bool,
}

impl Style {
    fn merge(&mut self, other: &Style) {
        self.heading = self.heading.max(other.heading);
        self.strong |= other.strong;
        self.emphasis |= other.emphasis;
        self.strikethrough |= other.strikethrough;
        self.code |= other.code;
        self.code_block |= other.code_block;
        self.link |= other.link;
        self.url |= other.url;
        self.quote |= other.quote;
        self.syntax |= other.syntax;
        self.list_marker |= other.list_marker;
        self.html |= other.html;
    }
}

/// A styled byte range. `highlight` returns these contiguous and in order,
/// covering the entire input.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Span {
    pub range: Range<usize>,
    pub style: Style,
}

fn options() -> Options {
    Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
}

pub fn highlight(text: &str) -> Vec<Span> {
    let mut layers: Vec<(Range<usize>, Style)> = Vec::new();
    let mut push = |range: Range<usize>, style: Style| {
        if !range.is_empty() && range.end <= text.len() {
            layers.push((range, style));
        }
    };
    let bytes = text.as_bytes();

    for (event, range) in Parser::new_ext(text, options()).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                let lvl = heading_level(level);
                push(
                    range.clone(),
                    Style {
                        heading: lvl,
                        ..Default::default()
                    },
                );
                let slice = &text[range.clone()];
                if slice.trim_start().starts_with('#') {
                    // ATX: mark leading hashes (and following space) as syntax.
                    let lead = slice.len() - slice.trim_start().len();
                    let hashes = slice[lead..].bytes().take_while(|b| *b == b'#').count();
                    let spaces = slice[lead + hashes..]
                        .bytes()
                        .take_while(|b| *b == b' ')
                        .count();
                    let start = range.start + lead;
                    push(start..start + hashes + spaces, syntax());
                } else if let Some(nl) = slice.trim_end().rfind('\n') {
                    // Setext: the underline is syntax.
                    push(range.start + nl + 1..range.end, syntax());
                }
            }
            Event::Start(Tag::Strong) => {
                push(
                    range.clone(),
                    Style {
                        strong: true,
                        ..Default::default()
                    },
                );
                mark_delimiters(&mut push, &range, 2);
            }
            Event::Start(Tag::Emphasis) => {
                push(
                    range.clone(),
                    Style {
                        emphasis: true,
                        ..Default::default()
                    },
                );
                mark_delimiters(&mut push, &range, 1);
            }
            Event::Start(Tag::Strikethrough) => {
                push(
                    range.clone(),
                    Style {
                        strikethrough: true,
                        ..Default::default()
                    },
                );
                let n = text[range.clone()]
                    .bytes()
                    .take_while(|b| *b == b'~')
                    .count();
                mark_delimiters(&mut push, &range, n);
            }
            Event::Code(_) => {
                push(
                    range.clone(),
                    Style {
                        code: true,
                        ..Default::default()
                    },
                );
                let n = text[range.clone()]
                    .bytes()
                    .take_while(|b| *b == b'`')
                    .count();
                mark_delimiters(&mut push, &range, n);
            }
            Event::Start(Tag::CodeBlock(kind)) => {
                push(
                    range.clone(),
                    Style {
                        code_block: true,
                        ..Default::default()
                    },
                );
                if let CodeBlockKind::Fenced(_) = kind {
                    let slice = &text[range.clone()];
                    let first_nl = slice.find('\n').map(|i| i + 1).unwrap_or(slice.len());
                    push(range.start..range.start + first_nl, syntax());
                    let body = slice.trim_end_matches('\n');
                    if let Some(last_nl) = body.rfind('\n') {
                        let fence = body[last_nl + 1..].trim_start();
                        if fence.starts_with("```") || fence.starts_with("~~~") {
                            push(
                                range.start + last_nl + 1..range.start + body.len(),
                                syntax(),
                            );
                        }
                    }
                }
            }
            Event::Start(Tag::Link { .. }) | Event::Start(Tag::Image { .. }) => {
                push(
                    range.clone(),
                    Style {
                        link: true,
                        ..Default::default()
                    },
                );
                let slice = &text[range.clone()];
                if slice.ends_with(')')
                    && let Some(mid) = slice.rfind("](")
                {
                    let open = if slice.starts_with('!') { 2 } else { 1 };
                    push(range.start..range.start + open, syntax());
                    push(
                        range.start + mid..range.end,
                        Style {
                            url: true,
                            syntax: true,
                            ..Default::default()
                        },
                    );
                }
            }
            Event::Start(Tag::BlockQuote(_)) => {
                push(
                    range.clone(),
                    Style {
                        quote: true,
                        ..Default::default()
                    },
                );
                // Mark every `>` at line starts within the quote.
                let mut line_start = range.start;
                while line_start < range.end {
                    let line_end = text[line_start..range.end]
                        .find('\n')
                        .map(|i| line_start + i)
                        .unwrap_or(range.end);
                    let line = &text[line_start..line_end];
                    let lead = line.len() - line.trim_start().len();
                    if line[lead..].starts_with('>') {
                        push(line_start + lead..line_start + lead + 1, syntax());
                    }
                    line_start = line_end + 1;
                }
            }
            Event::Start(Tag::Item) => {
                let slice = &text[range.clone()];
                let lead = slice.len() - slice.trim_start_matches([' ', '\t']).len();
                let rest = &slice.as_bytes()[lead..];
                let len = match rest.first() {
                    Some(b'-' | b'*' | b'+') => 1,
                    Some(b) if b.is_ascii_digit() => {
                        let digits = rest.iter().take_while(|b| b.is_ascii_digit()).count();
                        digits + usize::from(matches!(rest.get(digits), Some(b'.' | b')')))
                    }
                    _ => 0,
                };
                let start = range.start + lead;
                push(
                    start..start + len,
                    Style {
                        list_marker: true,
                        ..Default::default()
                    },
                );
            }
            Event::TaskListMarker(_) => {
                push(
                    range,
                    Style {
                        list_marker: true,
                        ..Default::default()
                    },
                );
            }
            Event::Rule => push(range, syntax()),
            Event::Html(_) | Event::InlineHtml(_) => {
                push(
                    range,
                    Style {
                        html: true,
                        ..Default::default()
                    },
                );
            }
            Event::End(TagEnd::Paragraph) | Event::Text(_) => {}
            _ => {}
        }
    }

    flatten(bytes.len(), &layers)
}

fn syntax() -> Style {
    Style {
        syntax: true,
        ..Default::default()
    }
}

fn mark_delimiters(push: &mut impl FnMut(Range<usize>, Style), range: &Range<usize>, n: usize) {
    if n == 0 || range.len() < 2 * n {
        return;
    }
    push(range.start..range.start + n, syntax());
    push(range.end - n..range.end, syntax());
}

fn heading_level(level: HeadingLevel) -> u8 {
    match level {
        HeadingLevel::H1 => 1,
        HeadingLevel::H2 => 2,
        HeadingLevel::H3 => 3,
        HeadingLevel::H4 => 4,
        HeadingLevel::H5 => 5,
        HeadingLevel::H6 => 6,
    }
}

/// Sweep overlapping layers into contiguous, non-overlapping runs.
fn flatten(len: usize, layers: &[(Range<usize>, Style)]) -> Vec<Span> {
    let mut bounds: Vec<usize> = Vec::with_capacity(layers.len() * 2 + 2);
    bounds.push(0);
    bounds.push(len);
    for (r, _) in layers {
        bounds.push(r.start);
        bounds.push(r.end);
    }
    bounds.sort_unstable();
    bounds.dedup();

    // Layers sorted by start; maintain an active set while sweeping.
    let mut order: Vec<usize> = (0..layers.len()).collect();
    order.sort_by_key(|&i| layers[i].0.start);
    let mut next = 0;
    let mut active: Vec<usize> = Vec::new();

    let mut spans: Vec<Span> = Vec::new();
    for w in bounds.windows(2) {
        let (start, end) = (w[0], w[1]);
        while next < order.len() && layers[order[next]].0.start <= start {
            active.push(order[next]);
            next += 1;
        }
        active.retain(|&i| layers[i].0.end > start);
        let mut style = Style::default();
        for &i in &active {
            style.merge(&layers[i].1);
        }
        match spans.last_mut() {
            Some(last) if last.style == style && last.range.end == start => last.range.end = end,
            _ => spans.push(Span {
                range: start..end,
                style,
            }),
        }
    }
    if spans.is_empty() {
        spans.push(Span {
            range: 0..0,
            style: Style::default(),
        });
    }
    spans
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OutlineItem {
    pub level: u8,
    pub title: String,
    /// Byte offset of the heading line.
    pub offset: usize,
}

/// Headings in document order, for the sidebar outline.
pub fn outline(text: &str) -> Vec<OutlineItem> {
    let mut items = Vec::new();
    let mut current: Option<OutlineItem> = None;
    for (event, range) in Parser::new_ext(text, options()).into_offset_iter() {
        match event {
            Event::Start(Tag::Heading { level, .. }) => {
                current = Some(OutlineItem {
                    level: heading_level(level),
                    title: String::new(),
                    offset: range.start,
                });
            }
            Event::Text(t) | Event::Code(t) => {
                if let Some(item) = current.as_mut() {
                    item.title.push_str(&t);
                }
            }
            Event::End(TagEnd::Heading(_)) => {
                if let Some(item) = current.take() {
                    items.push(item);
                }
            }
            _ => {}
        }
    }
    items
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub words: usize,
    pub chars: usize,
    pub lines: usize,
}

impl Stats {
    /// Estimated reading time at 238 wpm (average adult silent reading).
    pub fn reading_minutes(&self) -> usize {
        self.words.div_ceil(238).max(1)
    }
}

pub fn stats(text: &str) -> Stats {
    use unicode_segmentation::UnicodeSegmentation;
    Stats {
        words: text.unicode_words().count(),
        chars: text.chars().count(),
        lines: text.lines().count().max(1),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn style_at(spans: &[Span], offset: usize) -> Style {
        spans
            .iter()
            .find(|s| s.range.contains(&offset))
            .map(|s| s.style)
            .unwrap()
    }

    #[test]
    fn spans_are_contiguous_and_cover_input() {
        let text = "# Hi **there**\n\nSome `code` and [link](http://x.y).\n\n- a\n- [ ] b\n";
        let spans = highlight(text);
        assert_eq!(spans.first().unwrap().range.start, 0);
        assert_eq!(spans.last().unwrap().range.end, text.len());
        for w in spans.windows(2) {
            assert_eq!(w[0].range.end, w[1].range.start);
        }
    }

    #[test]
    fn heading_hashes_are_syntax() {
        let text = "## Title";
        let spans = highlight(text);
        let hash = style_at(&spans, 0);
        assert!(hash.syntax && hash.heading == 2);
        let title = style_at(&spans, 3);
        assert!(!title.syntax && title.heading == 2);
    }

    #[test]
    fn nested_strong_in_heading() {
        let text = "# a **b**";
        let s = style_at(&highlight(text), 6);
        assert!(s.strong && s.heading == 1 && !s.syntax);
        let star = style_at(&highlight(text), 4);
        assert!(star.syntax);
    }

    #[test]
    fn inline_code_and_link_url() {
        let text = "x `y` [t](u)";
        let spans = highlight(text);
        assert!(style_at(&spans, 2).syntax);
        assert!(style_at(&spans, 3).code);
        assert!(style_at(&spans, 7).link);
        let url = style_at(&spans, 10);
        assert!(url.url && url.syntax);
    }

    #[test]
    fn list_markers() {
        let text = "1. one\n2. two\n";
        let spans = highlight(text);
        assert!(style_at(&spans, 0).list_marker);
        assert!(style_at(&spans, 1).list_marker);
        assert!(!style_at(&spans, 3).list_marker);
    }

    #[test]
    fn fenced_code_block() {
        let text = "```rust\nlet x = 1;\n```\n";
        let spans = highlight(text);
        assert!(style_at(&spans, 0).syntax);
        let body = style_at(&spans, 9);
        assert!(body.code_block && !body.syntax);
        assert!(style_at(&spans, 20).syntax);
    }

    #[test]
    fn empty_input() {
        assert_eq!(highlight("").len(), 1);
    }

    #[test]
    fn outline_collects_headings() {
        let text = "# One\n\ntext\n\n## Two `code`\n\nSetext\n---\n";
        let items = outline(text);
        assert_eq!(items.len(), 3);
        assert_eq!(items[1].title, "Two code");
        assert_eq!(items[1].level, 2);
        assert_eq!(items[2].title, "Setext");
        assert_eq!(&text[items[1].offset..items[1].offset + 2], "##");
    }

    #[test]
    fn word_stats() {
        let s = stats("Hello, world! It's fast.");
        assert_eq!(s.words, 4);
        assert_eq!(s.reading_minutes(), 1);
    }
}
