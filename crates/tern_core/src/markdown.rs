//! Markdown analysis: syntax highlighting spans, document outline, stats.
//!
//! Highlighting runs pulldown-cmark over the document after any leading front
//! matter and flattens the nested element ranges into a contiguous list of
//! styled runs. pulldown-cmark parses hundreds of MB/s, so a full re-parse
//! per edit is well under a millisecond for typical notes. Incremental
//! (block-level) re-highlighting is on the roadmap for very large files.

use std::borrow::Cow;
use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, HeadingLevel, LinkType, Options, Parser, Tag, TagEnd};

use crate::table::{Table, TableBuilder};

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
    /// The body of a front matter block.
    pub meta: bool,
}

impl Style {
    pub(crate) fn merge(&mut self, other: &Style) {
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
        self.meta |= other.meta;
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

/// The YAML front matter block at the start of `text`, from its opening
/// `---` to the end of its closing `---` or `...` line, before the line
/// break. Follows pulldown-cmark's metadata block rules, but only at byte 0
/// or right after a byte order mark, which the range then includes: its own
/// option also takes `---` blocks later in a document, which would turn a
/// rule followed by a setext heading into metadata.
pub fn front_matter(text: &str) -> Option<Range<usize>> {
    let bytes = text.as_bytes();
    let run = |at: usize, c: u8| bytes[at..].iter().take_while(|&&b| b == c).count();
    let next_line = |at: usize| {
        bytes[at..]
            .iter()
            .position(|&b| b == b'\n')
            .map_or(bytes.len(), |i| at + i + 1)
    };
    let eol = |at: usize| matches!(bytes.get(at), None | Some(b'\n' | b'\r'));
    let closing = |at: usize| {
        if run(at, b'-') != 3 && run(at, b'.') != 3 {
            return None;
        }
        let end = at + 3 + run(at + 3, b' ');
        eol(end).then_some(end)
    };
    let open = if text.starts_with('\u{feff}') { 3 } else { 0 };
    if run(open, b'-') != 3
        || !bytes[open + 3..next_line(open + 3)]
            .iter()
            .all(u8::is_ascii_whitespace)
    {
        return None;
    }
    let mut at = next_line(open + 3);
    let blank = bytes[at..]
        .iter()
        .take_while(|&&b| matches!(b, b' ' | b'\t' | 0x0b | 0x0c))
        .count();
    if at >= bytes.len() || closing(at).is_some() || eol(at + blank) {
        return None;
    }
    while at < bytes.len() {
        if let Some(end) = closing(at) {
            return Some(0..end);
        }
        at = next_line(at);
    }
    None
}

/// Block structure the Formatted view needs beyond the spans, collected from
/// the same parse.
#[derive(Clone, Debug, Default)]
pub struct Structure {
    /// Byte range of each top-level block, in order.
    pub blocks: Vec<Range<usize>>,
    /// Start offsets of thematic breaks at any depth, sorted.
    pub rules: Vec<usize>,
    /// Offsets inside lines that are pure markup with nothing to show:
    /// setext underlines, the fences of code blocks that have a body,
    /// and front matter fences.
    /// Sorted.
    pub collapsed: Vec<usize>,
    pub tables: Vec<Table>,
    /// Character references pulldown-cmark decodes, sorted.
    pub entities: Vec<Entity>,
    /// Headings in document order, for the outline.
    pub headings: Vec<OutlineItem>,
}

/// A character reference such as `&copy;` and the text it stands for.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Entity {
    pub range: Range<usize>,
    pub text: String,
}

pub fn highlight(text: &str) -> Vec<Span> {
    analyze(text).0
}

/// Highlight spans plus block structure, from one parse.
pub fn analyze(text: &str) -> (Vec<Span>, Structure) {
    let mut structure = Structure::default();
    let mut table: Option<TableBuilder> = None;
    let mut depth = 0usize;
    // Bytes that are syntax unless a content event covers them: `>` in quote
    // line prefixes (a `>` inside code, HTML or a lazy line is text), and the
    // backslash of an escape.
    let mut marks: Vec<usize> = Vec::new();
    // Ranges of every event except containers, plus list markers and
    // footnote labels. What lies outside them is container prefixes and
    // link reference definitions, which pulldown-cmark consumes silently.
    let mut covered: Vec<Range<usize>> = Vec::new();
    // Per open link or image: its type and the end of its content so far.
    let mut links: Vec<(LinkType, usize)> = Vec::new();
    let mut quote_depth = 0usize;
    let mut content: Vec<Range<usize>> = Vec::new();
    // The open fenced block's range and its body so far.
    let mut fence: Option<(Range<usize>, Range<usize>)> = None;
    let mut heading: Option<OutlineItem> = None;
    let mut layers: Vec<(Range<usize>, Style)> = Vec::new();
    let mut push = |range: Range<usize>, style: Style| {
        if !range.is_empty() && range.end <= text.len() {
            layers.push((range, style));
        }
    };
    let bytes = text.as_bytes();
    let front = front_matter(text);
    let body = front.as_ref().map_or(0, |f| f.end);
    if let Some(front) = &front {
        let open_end = text.find('\n').map_or(front.end, |i| i + 1);
        let close = text[..front.end].rfind('\n').map_or(front.end, |i| i + 1);
        push(
            front.clone(),
            Style {
                code_block: true,
                ..Default::default()
            },
        );
        push(
            open_end..close,
            Style {
                meta: true,
                ..Default::default()
            },
        );
        push(0..open_end, syntax());
        push(close..front.end, syntax());
        structure.blocks.push(front.clone());
        structure.collapsed.extend([0, close]);
        covered.push(front.clone());
    }
    let events = Parser::new_ext(&text[body..], options()).into_offset_iter();
    // A document without a defined label has no definitions, not even
    // duplicate ones, so it needs no `covered`.
    let defs = events.reference_definitions().iter().next().is_some();

    for (event, range) in events {
        let range = range.start + body..range.end + body;
        match &event {
            Event::End(TagEnd::Link | TagEnd::Image) => {}
            _ => {
                if let Some((_, end)) = links.last_mut() {
                    *end = (*end).max(range.end);
                }
            }
        }
        match &event {
            Event::End(_)
            | Event::Start(
                Tag::BlockQuote(_) | Tag::List(_) | Tag::Item | Tag::FootnoteDefinition(_),
            ) => {}
            _ if defs => match covered.last_mut() {
                // Events nest and follow source order, so most extend or sit
                // inside the last range, which keeps `covered` near one
                // range per block.
                Some(last) if (last.start..=last.end).contains(&range.start) => {
                    last.end = last.end.max(range.end)
                }
                _ => covered.push(range.clone()),
            },
            _ => {}
        }
        match &event {
            Event::Start(_) => {
                if depth == 0 {
                    structure.blocks.push(range.clone());
                }
                depth += 1;
            }
            Event::End(_) => depth = depth.saturating_sub(1),
            _ if depth == 0 => structure.blocks.push(range.clone()),
            _ => {}
        }
        if let Event::Text(_) | Event::Code(_) | Event::Html(_) | Event::InlineHtml(_) = event {
            match &event {
                Event::Code(s) => content.extend(content_lines(text, range.clone(), s, true)),
                Event::InlineHtml(s) => {
                    content.extend(content_lines(text, range.clone(), s, false))
                }
                Event::Text(s) => {
                    let source = &text[range.clone()];
                    if source.len() > 2
                        && source.starts_with('&')
                        && source.ends_with(';')
                        && source != &**s
                    {
                        structure.entities.push(Entity {
                            range: range.clone(),
                            text: unbreak(s).into_owned(),
                        });
                    }
                    if range.start > 0
                        && bytes[range.start - 1] == b'\\'
                        && bytes.get(range.start).is_some_and(u8::is_ascii_punctuation)
                    {
                        marks.push(range.start - 1);
                    }
                    content.push(range.clone())
                }
                _ => content.push(range.clone()),
            }
            if let Some((_, body)) = &mut fence {
                body.end = range.end;
            }
        }
        match &event {
            Event::Text(t) | Event::Code(t) => {
                if let Some(heading) = &mut heading {
                    // Entities like `&#10;` decode to line breaks; the sidebar
                    // rows are fixed height, so a title must stay on one line.
                    heading.title.extend(t.chars().map(|c| match c {
                        '\n' | '\r' | '\u{0B}' | '\u{0C}' | '\u{85}' | '\u{2028}' | '\u{2029}' => {
                            ' '
                        }
                        c => c,
                    }));
                }
            }
            Event::SoftBreak | Event::HardBreak => {
                if let Some(heading) = &mut heading {
                    heading.title.push(' ');
                }
            }
            Event::End(TagEnd::Heading(_)) => structure.headings.extend(heading.take()),
            _ => {}
        }
        if let Some(builder) = &mut table
            && builder.push(&event, range.clone())
            && let Some(done) = table.take()
        {
            structure.tables.push(done.finish());
        }
        match event {
            Event::Start(Tag::Table(align)) => table = Some(TableBuilder::new(&align, range)),
            Event::Start(Tag::Heading { level, .. }) => {
                let lvl = heading_level(level);
                heading = Some(OutlineItem {
                    level: lvl,
                    title: String::new(),
                    offset: range.start,
                });
                push(
                    range.clone(),
                    Style {
                        heading: lvl,
                        ..Default::default()
                    },
                );
                let slice = &text[range.clone()];
                if let Some(nl) = slice.trim_end().rfind('\n') {
                    // Setext: the underline is syntax.
                    push(range.start + nl + 1..range.end, syntax());
                    structure.collapsed.push(range.start + nl + 1);
                } else {
                    // ATX: mark leading hashes (and following space) as syntax.
                    let lead = slice.len() - slice.trim_start().len();
                    let hashes = slice[lead..].bytes().take_while(|b| *b == b'#').count();
                    let spaces = slice[lead + hashes..]
                        .bytes()
                        .take_while(|b| *b == b' ')
                        .count();
                    let start = range.start + lead;
                    push(start..start + hashes + spaces, syntax());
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
                    let first_nl = text[range.clone()]
                        .find('\n')
                        .map_or(range.end, |i| range.start + i + 1);
                    push(range.start..first_nl, syntax());
                    fence = Some((range, first_nl..first_nl));
                }
            }
            Event::End(TagEnd::CodeBlock) => {
                if let Some((range, body)) = fence.take() {
                    // Whatever follows the last body line is the closing fence
                    // with its indentation, after any quote markers.
                    let close = text[body.end..range.end].trim_end_matches('\n');
                    let closed = close.find(['`', '~']);
                    if let Some(at) = closed {
                        let indent = close[..at].trim_end_matches([' ', '\t']).len();
                        push(body.end + indent..body.end + close.len(), syntax());
                    }
                    // An empty block keeps its fences visible so it can be seen
                    // and clicked.
                    if !body.is_empty() {
                        structure.collapsed.push(range.start);
                        if closed.is_some() {
                            structure.collapsed.push(body.end);
                        }
                    }
                }
            }
            Event::Start(Tag::Link { link_type, .. } | Tag::Image { link_type, .. }) => {
                push(
                    range.clone(),
                    Style {
                        link: true,
                        ..Default::default()
                    },
                );
                let slice = &text[range.clone()];
                let open = if slice.starts_with('!') { 2 } else { 1 };
                match link_type {
                    LinkType::Inline => {
                        if slice.ends_with(')')
                            && let Some(mid) = slice.rfind("](")
                        {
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
                    LinkType::Autolink | LinkType::Email => {
                        push(range.start..range.start + 1, syntax());
                        push(range.end - 1..range.end, syntax());
                    }
                    _ => {}
                }
                links.push((link_type, range.start + open));
            }
            Event::End(TagEnd::Link | TagEnd::Image) => {
                // A reference link shows only its text: the brackets and the
                // label after it are syntax. pulldown-cmark's range for a
                // collapsed reference stops before its `[]`.
                if let Some((kind, text_end)) = links.pop()
                    && matches!(
                        kind,
                        LinkType::Reference
                            | LinkType::Collapsed
                            | LinkType::Shortcut
                            | LinkType::ReferenceUnknown
                            | LinkType::CollapsedUnknown
                            | LinkType::ShortcutUnknown
                    )
                {
                    let open = if bytes[range.start] == b'!' { 2 } else { 1 };
                    push(range.start..range.start + open, syntax());
                    push(text_end..range.end, syntax());
                    if kind == LinkType::Collapsed
                        && !text[range.clone()].ends_with("][]")
                        && text[range.end..].starts_with("[]")
                    {
                        push(range.end..range.end + 2, syntax());
                        covered.push(range.end..range.end + 2);
                    }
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
                // An enclosing quote already scans every later line from its
                // start; only this quote's first line can hold new markers.
                let stop = if quote_depth > 0 {
                    text[range.clone()]
                        .find('\n')
                        .map_or(range.end, |i| range.start + i + 1)
                } else {
                    range.end
                };
                quote_depth += 1;
                let mut line_start = range.start;
                while line_start < stop {
                    let line_end = text[line_start..range.end]
                        .find('\n')
                        .map_or(range.end, |i| line_start + i);
                    marks.extend(
                        quote_prefix_gts(&text[line_start..line_end]).map(|at| line_start + at),
                    );
                    line_start = line_end + 1;
                }
            }
            Event::End(TagEnd::BlockQuote(_)) => quote_depth -= 1,
            Event::Start(Tag::Item) => {
                // A tab-indented item's range can start at the end of the
                // previous line, or at the `>` of its quote.
                let slice = &text[range.clone()];
                let lead =
                    slice.len() - slice.trim_start_matches([' ', '\t', '\r', '\n', '>']).len();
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
                covered.push(start..start + len);
                push(
                    start..start + len,
                    Style {
                        list_marker: true,
                        ..Default::default()
                    },
                );
            }
            Event::Start(Tag::FootnoteDefinition(_)) => {
                let slice = &text[range.clone()];
                let lead = slice.len() - slice.trim_start().len();
                if let Some(label) = slice[lead..].find("]:") {
                    covered.push(range.start + lead..range.start + lead + label + 2);
                }
            }
            Event::HardBreak if bytes.get(range.start) == Some(&b'\\') => {
                push(range.start..range.start + 1, syntax());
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
            Event::Rule => {
                structure.rules.push(range.start);
                push(range, syntax());
            }
            Event::Html(_) | Event::InlineHtml(_) => {
                push(
                    range,
                    Style {
                        html: true,
                        ..Default::default()
                    },
                );
            }
            _ => {}
        }
    }

    // A nested quote rescans its first line.
    marks.sort_unstable();
    marks.dedup();
    content.retain(|r| !r.is_empty());
    content.sort_unstable_by_key(|r| (r.start, r.end));
    for at in marks {
        let i = content.partition_point(|r| r.start <= at);
        if i == 0 || content[i - 1].end <= at {
            push(at..at + 1, syntax());
        }
    }

    if defs {
        // Top-level block edges split runs, so a run lies in one top-level
        // block or between them.
        let edges = structure
            .blocks
            .iter()
            .flat_map(|b| [b.start..b.start, b.end..b.end]);
        covered.extend(edges);
        let mut top = Vec::new();
        for def in definitions(text, covered) {
            // Line by line, past any container prefix.
            let mut at = def.start;
            for line in text[def.clone()].split_inclusive('\n') {
                let body = line.trim_start_matches(|c: char| c.is_whitespace() || c == '>');
                let start = at + line.len() - body.len();
                push(start..start + body.trim_end().len(), syntax());
                at += line.len();
            }
            let blocks = &structure.blocks;
            let i = blocks.partition_point(|b| b.end <= def.start);
            if blocks.get(i).is_none_or(|b| b.start >= def.end) {
                top.push(def);
            }
        }
        if !top.is_empty() {
            // One merge of two sorted runs, not an insert per definition.
            structure.blocks.extend(top);
            structure.blocks.sort_by_key(|b| b.start);
        }
    }

    structure.rules.sort_unstable();
    structure.collapsed.sort_unstable();
    (flatten(bytes.len(), &layers), structure)
}

/// `text` with each line-breaking char as a space, so decoded text such as
/// `&#10;` cannot break the drawn line. Other whitespace (`&nbsp;`,
/// `&emsp;`) keeps its width and wrapping behavior.
pub(crate) fn unbreak(text: &str) -> Cow<'_, str> {
    let breaks = |c: char| matches!(c, '\n' | '\r' | '\u{85}' | '\u{2028}' | '\u{2029}');
    if text.contains(breaks) {
        Cow::Owned(text.replace(breaks, " "))
    } else {
        Cow::Borrowed(text)
    }
}

/// Runs of link reference definitions: the stretches between `covered`
/// ranges holding anything but whitespace and quote markers, from their
/// first such byte.
fn definitions(text: &str, mut covered: Vec<Range<usize>>) -> Vec<Range<usize>> {
    // Event ranges arrive nearly sorted, then the sorted block edges; a
    // stable sort detects and merges such runs in near-linear time.
    covered.sort_by_key(|r| r.start);
    let mut out = Vec::new();
    let mut at = 0;
    for r in covered
        .into_iter()
        .chain(std::iter::once(text.len()..text.len()))
    {
        if r.start > at {
            let gap = &text[at..r.start];
            if let Some(first) = gap.find(|c: char| !c.is_whitespace() && c != '>') {
                let end = gap.trim_end().len();
                out.push(at + first..at + end);
            }
        }
        at = at.max(r.end);
    }
    out
}

/// Line-relative offsets of every `>` in `line`'s leading run of spaces,
/// tabs and `>`: the candidate quote markers.
fn quote_prefix_gts(line: &str) -> impl Iterator<Item = usize> + '_ {
    line.bytes()
        .take_while(|b| matches!(b, b' ' | b'\t' | b'>'))
        .enumerate()
        .filter(|(_, b)| *b == b'>')
        .map(|(i, _)| i)
}

/// The parts of a Code or InlineHtml event's `range` that are content. Both
/// can span lines, and pulldown-cmark drops each continuation line's
/// container prefix (quote markers, list indentation) from the event string
/// `event`. Aligning the source lines against that string recovers how many
/// bytes it dropped per line, so pulldown's own prefix rule decides, tabs
/// included.
fn content_lines(text: &str, range: Range<usize>, event: &str, code: bool) -> Vec<Range<usize>> {
    let src = &text[range.clone()];
    // Without a continuation line that starts with a prefix byte, nothing
    // was dropped.
    let prefixed = src
        .as_bytes()
        .windows(2)
        .any(|w| matches!(w[0], b'\n' | b'\r') && matches!(w[1], b' ' | b'\t' | b'>'));
    if !prefixed {
        return vec![range];
    }
    // A code span's string is the text between its backtick runs with each
    // line-ending byte turned into a space, then one space trimmed from each
    // end if both ends have one. Inline HTML keeps its line endings.
    let ticks = if code {
        src.bytes().take_while(|b| *b == b'`').count()
    } else {
        0
    };
    let inner = range.start + ticks..range.end - ticks;
    let bytes = text.as_bytes();
    let mut lines: Vec<(Range<usize>, &[u8])> = Vec::new();
    let mut start = inner.start;
    let mut at = inner.start;
    while at < inner.end {
        let eol = match bytes[at] {
            b'\r' if !code && bytes.get(at + 1) == Some(&b'\n') => 2,
            b'\r' | b'\n' => 1,
            _ => {
                at += 1;
                continue;
            }
        };
        let sep: &[u8] = if code { b" " } else { &bytes[at..at + eol] };
        lines.push((start..at, sep));
        at += eol;
        start = at;
    }
    lines.push((start..inner.end, b""));

    // The untrimmed string is `event` itself or `event` with its two spaces
    // back, whichever pulldown's trim rule agrees with.
    let trims = |s: &str| s.starts_with(' ') && s.ends_with(' ') && s.contains(|c| c != ' ');
    let padded = format!(" {event} ");
    let mut targets = Vec::new();
    if !(code && trims(event)) {
        targets.push(event);
    }
    if code && trims(&padded) {
        targets.push(&padded);
    }
    let skips = targets
        .iter()
        .find_map(|t| align_prefixes(bytes, &lines, t.as_bytes()));
    let Some(skips) = skips else {
        return vec![range];
    };
    let mut out = Vec::with_capacity(lines.len());
    for (j, ((line, _), skip)) in lines.iter().zip(&skips).enumerate() {
        let from = if j == 0 {
            range.start
        } else {
            line.start + skip
        };
        let to = lines.get(j + 1).map_or(range.end, |(next, _)| next.start);
        out.push(from..to);
    }
    out
}

/// Per line, how many leading prefix bytes (spaces, tabs, `>`) to drop so
/// that the remaining pieces, each followed by its separator, spell `target`.
/// The first line keeps all its bytes. Gives up (`None`) when more than
/// `MAX_STATES` alignments stay possible after a line, which only lines of
/// nothing but prefix bytes cause, so the work stays linear.
const MAX_STATES: usize = 8;

fn align_prefixes(
    bytes: &[u8],
    lines: &[(Range<usize>, &[u8])],
    target: &[u8],
) -> Option<Vec<usize>> {
    // levels[j]: distinct (position in target after line j, bytes skipped,
    // index of the state on line j - 1 it extends).
    let mut levels: Vec<Vec<(usize, usize, usize)>> = Vec::with_capacity(lines.len());
    for (j, (line, sep)) in lines.iter().enumerate() {
        let line = &bytes[line.clone()];
        let most = if j == 0 {
            0
        } else {
            line.iter()
                .take_while(|b| matches!(b, b' ' | b'\t' | b'>'))
                .count()
        };
        let starts: Vec<usize> = levels
            .last()
            .map_or_else(|| vec![0], |prev| prev.iter().map(|s| s.0).collect());
        let mut next: Vec<(usize, usize, usize)> = Vec::new();
        for (from, pos) in starts.into_iter().enumerate() {
            for skip in (0..=most).rev() {
                let piece = &line[skip..];
                let end = pos + piece.len() + sep.len();
                if target.get(pos..pos + piece.len()) == Some(piece)
                    && target.get(pos + piece.len()..end) == Some(*sep)
                    && !next.iter().any(|s| s.0 == end)
                {
                    if next.len() == MAX_STATES {
                        return None;
                    }
                    next.push((end, skip, from));
                }
            }
        }
        if next.is_empty() {
            return None;
        }
        levels.push(next);
    }
    let mut at = levels.last()?.iter().position(|s| s.0 == target.len())?;
    let mut skips = vec![0; lines.len()];
    for (j, level) in levels.iter().enumerate().rev() {
        let (_, skip, from) = level[at];
        skips[j] = skip;
        at = from;
    }
    Some(skips)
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
    analyze(text).1.headings
}

/// Index of the heading whose section holds `offset`: the last heading that
/// starts at or before it. `outline` must be in document order.
pub fn heading_at(outline: &[OutlineItem], offset: usize) -> Option<usize> {
    outline
        .partition_point(|item| item.offset <= offset)
        .checked_sub(1)
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Stats {
    pub words: usize,
}

impl Stats {
    /// Estimated reading time at 238 wpm (average adult silent reading).
    pub fn reading_minutes(&self) -> usize {
        self.words.div_ceil(238).max(1)
    }
}

pub fn stats(text: &str) -> Stats {
    use unicode_segmentation::UnicodeSegmentation;
    let body = front_matter(text).map_or(0, |f| f.end);
    Stats {
        words: text[body..].unicode_words().count(),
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

    fn syntax_text(text: &str) -> Vec<&str> {
        highlight(text)
            .into_iter()
            .filter(|s| s.style.syntax)
            .map(|s| &text[s.range])
            .collect()
    }

    #[test]
    fn every_marker_of_a_nested_quote_is_syntax() {
        let text = "> > nested quote\n> > second nested line\n";
        assert_eq!(syntax_text(text), [">", ">", ">", ">"]);
        assert!(highlight(text).iter().all(|s| s.style.quote));
    }

    #[test]
    fn quote_markers_inside_a_list_are_syntax() {
        let text = "- > quoted item\n  > second line\n";
        assert_eq!(syntax_text(text), [">", ">"]);
        let text = "> - > deep\n>   > deeper\n";
        assert_eq!(syntax_text(text), [">", ">", ">", ">"]);
    }

    #[test]
    fn lazy_quote_continuation_has_no_marker() {
        let text = "> first line\nlazy continuation\n";
        let spans = highlight(text);
        assert_eq!(syntax_text(text), [">"]);
        assert!(style_at(&spans, 13).quote && !style_at(&spans, 13).syntax);
    }

    #[test]
    fn gt_in_code_indented_inside_a_quote_is_content() {
        let text = ">     > code\n";
        assert_eq!(syntax_text(text), [">"]);
    }

    #[test]
    fn gt_inside_a_quoted_fence_or_html_block_is_content() {
        let text = "> ```\n> > x\n> ```\n";
        assert_eq!(syntax_text(text), [">", "```\n>", "> ```"]);
        let spans = highlight(text);
        assert!(!style_at(&spans, 8).syntax && style_at(&spans, 8).code_block);
        let text = "> ```r\n> >>> 1 + 1\n> ```\n";
        let spans = highlight(text);
        assert!((9..12).all(|at| !style_at(&spans, at).syntax));
        let text = "> <div>\n> > x\n> </div>\n";
        assert_eq!(syntax_text(text), [">", ">", ">"]);
        let text = "> > ```\n> > > x\n> > ```\n";
        assert_eq!(syntax_text(text), [">", ">", "```\n>", ">", ">", "> ```"]);
        assert!(!style_at(&highlight(text), 12).syntax);
    }

    #[test]
    fn gt_on_a_lazy_line_indented_four_columns_is_content() {
        assert_eq!(syntax_text("> a\n    > b\n"), [">"]);
        assert_eq!(syntax_text("- > a\n      > b\n"), [">"]);
        assert_eq!(syntax_text("> a\n   > b\n"), [">", ">"]);
    }

    fn syntax_gts(text: &str) -> Vec<usize> {
        let spans = highlight(text);
        (0..text.len())
            .filter(|&at| text.as_bytes()[at] == b'>' && style_at(&spans, at).syntax)
            .collect()
    }

    #[test]
    fn quote_prefix_inside_a_multi_line_code_span_or_inline_html_is_syntax() {
        assert_eq!(syntax_gts("> a `code\n> span` b\n"), [0, 10]);
        assert_eq!(syntax_gts("> a `code\r\n> span` b\r\n"), [0, 11]);
        assert_eq!(syntax_gts("> a <span\n> class=\"x\">t</span>\n"), [0, 10]);
        assert_eq!(syntax_gts("> > a `x\n> > y` z\n"), [0, 2, 9, 11]);
    }

    #[test]
    fn continuation_prefix_follows_pulldown_for_tabs_and_lists() {
        // A tab after `>` leaves columns that still count as indentation.
        assert_eq!(syntax_gts(">\t> a `x\n>\t> y` z\n"), [0, 2, 9, 11]);
        assert_eq!(syntax_gts("> \t> a `x\n> \t> y` z\n"), [0, 3, 10, 13]);
        // Four columns past the list content indent, not past the margin.
        assert_eq!(syntax_gts("- - > a `x\n    > y` z\n"), [4, 15]);
        // A lazy line: the inner quote's marker is too far in, so it is text.
        assert_eq!(syntax_gts("> > a `x\n> \t    > y` z\n"), [0, 2, 9]);
        // pulldown keeps the prefix inside an inline comment.
        assert_eq!(syntax_gts("> a <!-- x\n> y --> b\n"), [0]);
    }

    #[test]
    fn tab_indented_list_items_have_markers() {
        let marked = |text: &str| -> Vec<usize> {
            let spans = highlight(text);
            (0..text.len())
                .filter(|&at| style_at(&spans, at).list_marker)
                .collect()
        };
        assert_eq!(marked("- a\n\t- child\n"), [0, 5]);
        assert_eq!(marked("- a\n\t- [ ] task\n"), [0, 5, 7, 8, 9]);
        assert_eq!(marked(">\t- a\n"), [2]);
        assert_eq!(marked("1. a\n\t1) b\n"), [0, 1, 6, 7]);
    }

    #[test]
    fn setext_heading_text_may_start_with_a_hash() {
        let (spans, structure) = analyze("#hashtag\n===\n");
        assert!(!style_at(&spans, 0).syntax && style_at(&spans, 0).heading == 1);
        assert!(style_at(&spans, 9).syntax);
        assert_eq!(structure.collapsed, [9]);
        let text = "#5 priority\n---\n";
        assert_eq!(syntax_text(text), ["---\n"]);
        assert_eq!(style_at(&highlight(text), 0).heading, 2);
    }

    #[test]
    fn closing_fence_allows_at_most_three_columns_of_indent() {
        let (spans, structure) = analyze("```\ncode\n    ```\n");
        assert_eq!(syntax_text("```\ncode\n    ```\n"), ["```\n"]);
        assert!(!style_at(&spans, 13).syntax);
        assert_eq!(structure.collapsed, [0]);
        assert_eq!(syntax_text("```\ncode\n   ```\n"), ["```\n", "   ```"]);
        assert_eq!(syntax_text("> ```\n> x\n>     ```\n"), [">", "```\n>", ">"]);
    }

    #[test]
    fn closing_fence_must_match_the_opening_one() {
        let text = "````\ncode\n```\n";
        assert_eq!(syntax_text(text), ["````\n"]);
        let text = "~~~\ncode\n```\n";
        assert_eq!(syntax_text(text), ["~~~\n"]);
        let text = "```\ncode\n`````  \n";
        assert_eq!(syntax_text(text), ["```\n", "`````  "]);
    }

    #[test]
    fn escape_and_hard_break_backslashes_are_syntax() {
        assert_eq!(
            syntax_text("\\*lit\\* 1\\. \\\\ \\a"),
            ["\\", "\\", "\\", "\\"]
        );
        assert_eq!(syntax_text("line\\\nnext"), ["\\"]);
        assert!(syntax_text("`\\*`").iter().all(|s| *s == "`"));
    }

    #[test]
    fn autolink_brackets_are_syntax() {
        assert_eq!(syntax_text("<https://x.y> <me@x.y>"), ["<", ">", "<", ">"]);
        assert!(style_at(&highlight("<https://x.y>"), 1).link);
        assert!(syntax_text("<a:b").is_empty());
    }

    #[test]
    fn reference_link_shows_only_its_text() {
        let defs = "\n\n[d]: /u\n[i]: a.png\n";
        let refs = |text: &str| -> Vec<String> {
            let doc = format!("{text}{defs}");
            let n = text.len();
            highlight(&doc)
                .into_iter()
                .filter(|s| s.style.syntax && s.range.start < n)
                .map(|s| doc[s.range].to_string())
                .collect()
        };
        assert_eq!(refs("[the text][d]"), ["[", "][d]"]);
        assert_eq!(refs("[d][]"), ["[", "]", "[]"]);
        assert_eq!(refs("[d]"), ["[", "]"]);
        assert_eq!(refs("![alt][i]"), ["![", "][i]"]);
        assert_eq!(refs("[*a* \\]][d]"), ["[", "*", "*", "\\", "][d]"]);
        assert!(refs("[unknown]").is_empty());
        let doc = format!("[the text][d]{defs}");
        assert!(style_at(&highlight(&doc), 1).link);
    }

    #[test]
    fn reference_definitions_are_syntax_and_blocks() {
        let text = "para\n\n[d]: /u 'title'\n[d]: /dup\n> [q]:\n> /quoted\n";
        assert_eq!(
            syntax_text(text),
            ["[d]: /u 'title'", "[d]: /dup", ">", "[q]:", ">", "/quoted"]
        );
        let (_, structure) = analyze(text);
        let def = text.find("[d]").unwrap();
        assert!(structure.blocks.iter().any(|b| b.start == def));
        assert!(structure.blocks.windows(2).all(|w| w[0].end <= w[1].start));
    }

    #[test]
    fn footnote_labels_and_list_markers_are_not_definitions() {
        let text = "x[^1]\n\n[^1]: note\n\n- [d]: /u\n";
        assert_eq!(syntax_text(text), ["[d]: /u"]);
    }

    #[test]
    fn entities_decode_and_stay_content() {
        let text =
            "AT&amp;T &copy; &#169; &#xA9; &#10; &#13; &#x2028; &nbsp; &emsp; &bogus; `&amp;`";
        let (spans, structure) = analyze(text);
        let found: Vec<(&str, &str)> = structure
            .entities
            .iter()
            .map(|e| (&text[e.range.clone()], e.text.as_str()))
            .collect();
        assert_eq!(
            found,
            [
                ("&amp;", "&"),
                ("&copy;", "©"),
                ("&#169;", "©"),
                ("&#xA9;", "©"),
                ("&#10;", " "),
                ("&#13;", " "),
                ("&#x2028;", " "),
                ("&nbsp;", "\u{a0}"),
                ("&emsp;", "\u{2003}"),
            ]
        );
        assert!(!style_at(&spans, 2).syntax);
    }

    #[test]
    fn prefix_only_lines_in_a_code_span_stay_fast() {
        let text = format!("`a\n{}b`", "    >  >  >\n".repeat(3000));
        let started = std::time::Instant::now();
        let (spans, _) = analyze(&text);
        assert!(started.elapsed() < std::time::Duration::from_millis(100));
        assert!(style_at(&spans, 3).code);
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

    const FRONT: &str = "---\ntitle: Hello\ntags: [a, b]\n---\n\n# Real heading\n\nBody text.\n";

    #[test]
    fn front_matter_is_not_a_heading() {
        let titles: Vec<_> = outline(FRONT).into_iter().map(|i| i.title).collect();
        assert_eq!(titles, ["Real heading"]);
        assert_eq!(style_at(&highlight(FRONT), 5).heading, 0);
        assert!(analyze(FRONT).1.rules.is_empty());
    }

    #[test]
    fn front_matter_is_one_quiet_block() {
        let (spans, structure) = analyze(FRONT);
        let fence = style_at(&spans, 0);
        assert!(fence.syntax && fence.code_block);
        let body = style_at(&spans, 4);
        assert!(body.meta && body.code_block && !body.syntax);
        assert!(!style_at(&spans, 37).meta);
        assert_eq!(structure.blocks[0], 0..33);
    }

    #[test]
    fn front_matter_stays_meta_beside_a_reference_definition() {
        let text = "---\ntitle: Hello\n---\n\nSee [docs][d].\n\n[d]: https://x.y\n";
        let spans = highlight(text);
        let yaml = style_at(&spans, 4);
        assert!(yaml.meta && !yaml.syntax);
        assert!(style_at(&spans, 38).syntax);
    }

    #[test]
    fn front_matter_is_not_counted_as_words() {
        assert_eq!(stats(FRONT).words, 4);
        assert_eq!(stats("---\ntitle: Hello\n---").words, 0);
    }

    #[test]
    fn front_matter_with_crlf_endings() {
        let text = FRONT.replace('\n', "\r\n");
        let items = outline(&text);
        assert_eq!(items.len(), 1);
        assert_eq!(&text[items[0].offset..items[0].offset + 6], "# Real");
        assert_eq!(stats(&text).words, 4);
    }

    #[test]
    fn dashes_after_the_first_byte_are_not_front_matter() {
        let text = "intro\n\n---\ntitle: x\n---\n";
        assert_eq!(analyze(text).1.rules, [7]);
        assert_eq!(outline(text)[0].title, "title: x");
        let indented = " ---\ntitle: x\n---\n";
        assert_eq!(analyze(indented).1.rules, [1]);
    }

    #[test]
    fn unterminated_front_matter_stays_markdown() {
        let text = "---\ntitle: x\n";
        assert_eq!(analyze(text).1.rules, [0]);
        assert_eq!(stats(text).words, 2);
    }

    #[test]
    fn front_matter_after_a_byte_order_mark() {
        let text = format!("\u{feff}{FRONT}");
        assert_eq!(front_matter(&text), Some(0..36));
        let titles: Vec<_> = outline(&text).into_iter().map(|i| i.title).collect();
        assert_eq!(titles, ["Real heading"]);
        assert_eq!(stats(&text).words, 4);
        let (spans, structure) = analyze(&text);
        let fence = style_at(&spans, 3);
        assert!(fence.syntax && fence.code_block);
        assert!(style_at(&spans, 7).meta);
        assert_eq!(structure.blocks[0], 0..36);
        assert!(structure.rules.is_empty());
    }

    #[test]
    fn multi_line_setext_title_keeps_the_line_break_as_a_space() {
        for text in ["Foo\nbar\n===\n", "Foo  \nbar\n===\n", "Foo\\\nbar\n===\n"] {
            assert_eq!(outline(text)[0].title, "Foo bar", "{text:?}");
        }
    }

    #[test]
    fn outline_titles_stay_on_one_line() {
        let items = outline("# a&#10;b&#13;c\n\n## d&#x2028;e\n");
        assert_eq!(items[0].title, "a b c");
        assert_eq!(items[1].title, "d e");
        let items = outline("# f&#11;g&#12;h&#x85;i&#x2029;j\n");
        assert_eq!(items[0].title, "f g h i j");
    }

    #[test]
    fn outline_title_after_front_matter_folds_breaks_and_break_entities() {
        let text = "---\ntitle: x\n---\n\nFoo&#10;x\nbar  \nbaz\n===\n";
        let items = outline(text);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].title, "Foo x bar baz");
        assert_eq!(items[0].offset, text.find("Foo").unwrap());
    }

    #[test]
    fn caret_in_front_matter_has_no_current_heading() {
        let items = outline(FRONT);
        assert_eq!(heading_at(&items, FRONT.find("Hello").unwrap()), None);
        assert_eq!(heading_at(&items, FRONT.find("---\n\n").unwrap()), None);
        assert_eq!(heading_at(&items, FRONT.find("# Real").unwrap()), Some(0));
        assert_eq!(heading_at(&items, FRONT.len()), Some(0));
    }

    #[test]
    fn heading_at_finds_the_section_holding_the_offset() {
        let text = "intro\n\n# One\n\nbody\n\n## Two\n\nend\n";
        let items = outline(text);
        let one = text.find("# One").unwrap();
        let two = text.find("## Two").unwrap();
        assert_eq!(heading_at(&items, 0), None, "before the first heading");
        assert_eq!(heading_at(&items, one), Some(0));
        assert_eq!(heading_at(&items, text.find("body").unwrap()), Some(0));
        assert_eq!(heading_at(&items, two - 1), Some(0));
        assert_eq!(heading_at(&items, two), Some(1));
        assert_eq!(heading_at(&items, text.len()), Some(1));
        assert_eq!(heading_at(&[], 5), None);
    }

    #[test]
    fn word_stats() {
        let s = stats("Hello, world! It's fast.");
        assert_eq!(s, Stats { words: 4 });
        assert_eq!(s.reading_minutes(), 1);
        assert_eq!(stats("").reading_minutes(), 1);
        assert_eq!(Stats { words: 238 }.reading_minutes(), 1);
        assert_eq!(Stats { words: 239 }.reading_minutes(), 2);
    }
}
