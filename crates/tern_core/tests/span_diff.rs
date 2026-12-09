//! Differential check: `analyze` spans against the frozen HEAD highlighter
//! over generated documents. A byte's style may differ only in one of the
//! deliberately changed places:
//!
//! - in `syntax`, for a `>` byte, the last line of a fenced code block or a
//!   heading, and only toward what pulldown-cmark says: syntax exactly when
//!   no Text, Code or Html event covers the byte. A `>` in the line prefix of
//!   a code span or inline HTML continued from the line before is the
//!   exception: the event covers it but pulldown drops it from the event's
//!   string, so it is now syntax.
//! - in `list_marker`, for the marker of a tab-indented list item. pulldown
//!   starts such an item's range before its line's indentation (at the
//!   previous line ending or the quote's `>`), where HEAD looked for the
//!   marker and found none.
//! - in `syntax`, now set, for markup the Formatted view hides because
//!   pulldown drops it from every event string: the backslash of an escape
//!   or a hard break, an autolink's `<` and `>`, a reference link's brackets
//!   and label, and a link reference definition.
//!
//! HEAD had no front matter, so a document that opens with it is not
//! compared with HEAD. Instead its front matter must be fence lines of
//! syntax around `meta`, and everything after it must be styled and
//! structured exactly as the same text alone, shifted by the front matter's
//! length. Every generated document is also checked that way with front
//! matter put in front of it.
//!
//! The outline and word count must equal HEAD's with deliberate
//! differences: both read only the text after any front matter, a line
//! break inside a heading adds a space to its title, and a line-break
//! character decoded from an entity in a title becomes a space. The corpus
//! has no such entity heading; `outline_titles_stay_on_one_line` in
//! `markdown.rs` covers that rule.
//!
//! This test shares `analyze`'s reading of event ranges; `shown_oracle.rs`
//! checks the Formatted view against pulldown's strings independently.

use std::ops::Range;

use pulldown_cmark::{CodeBlockKind, Event, LinkType, Parser, Tag};
use tern_core::markdown::{Entity, OutlineItem, Style, analyze, front_matter, stats};

#[allow(dead_code)]
#[path = "head/markdown.rs"]
mod head;

const FRAGMENTS: &[&str] = &[
    "# Title\n",
    "#hashtag\n",
    "#5 priority\n",
    "===\n",
    "Setext\n---\n",
    "plain *em* **strong** `code` ~~del~~ text\n",
    "[link](https://x.y) and ![img](a.png)\n",
    "[the reference manual]\n",
    "[the reference manual]: https://example.com\n",
    "[the reference manual][] and ![alt][the reference manual]\n",
    "[][the reference manual] and ![][the reference manual]\n",
    "> [quoted]: /def 'title'\n",
    "Use \\*lit\\* 1\\. \\\\ AT&amp;T &copy; <https://x.y> <me@x.y> <a:b>\n",
    "Hard break\\\n",
    "> quote line\n",
    "> > nested quote\n",
    "> > second nested line\n",
    "> > > triple\n",
    "> > print(x)\n",
    "> >>> 1 + 1\n",
    "> > ```\n",
    "> <div>\n",
    "    > indented gt\n",
    ">\ttab quote\n",
    "> \t> spaced tab nested\n",
    ">     > code in quote\n",
    ">    > four spaces nested\n",
    "lazy continuation\n",
    "- > quoted item\n",
    "  > list quote continuation\n",
    "> - > deep\n",
    ">   > deeper\n",
    "- item\n",
    "  - nested item\n",
    "1. ordered\n",
    "- [ ] task\n",
    "\t- tab item\n",
    "\t- [ ] tab task\n",
    ">\t- quoted tab item\n",
    "1. > ordered\n",
    "\t1. tab ordered\n",
    "```\n",
    "````\n",
    "~~~\n",
    "```rust\n",
    "`````  \n",
    "    ```\n",
    "let x = 1;\n",
    "> ```\n",
    "> code\n",
    "> a `multi\n",
    "> line` b\n",
    ">\t> x `tab\n",
    "> <span\n",
    "> class=\"q\">t</span>\n",
    "    indented code\n",
    "| a | b |\n|---|---|\n| [the reference manual] | 2 |\n",
    "---\n",
    "<div>html</div>\n",
    "text[^1]\n",
    "[^1]: note\n",
    "\n",
    "\n",
    "\n",
];

const HEADINGS: &[&str] = &[
    "# Title with `code`, *em* and **strong**\n",
    "## [link](https://x.y) &amp; ![img](a.png) <b>html</b> <https://x.y>\n",
    "### Closing hashes ###\n",
    "#\n",
    "#### \\# escaped [^1] &copy; [the reference manual]\n",
    "> # Quoted heading\n",
    "- ## Heading in a list item\n",
    "Two line\nsetext title\n===\n",
    "###### Six\n",
    "####### Seven is a paragraph\n",
    "  ## Indented\n",
    "#\tTab heading\n",
    "Trailing spaces   \n---\n",
    "# Emoji 👍🏽 and 中文 ~~del~~\n",
];

fn bytes_styles(
    len: usize,
    spans: impl Iterator<Item = (std::ops::Range<usize>, Style)>,
) -> Vec<Style> {
    let mut out = vec![Style::default(); len];
    for (range, style) in spans {
        for s in &mut out[range] {
            *s = style;
        }
    }
    out
}

/// What pulldown-cmark says about a document: the byte ranges of content
/// events, the continuation lines of code spans and inline HTML, the last
/// line of each fenced code block, each heading, and the first line of each
/// tab-indented list item.
struct Oracle {
    content: Vec<Range<usize>>,
    continued: Vec<Range<usize>>,
    fence_last_lines: Vec<Range<usize>>,
    headings: Vec<Range<usize>>,
    tab_items: Vec<Range<usize>>,
    /// Escape and hard-break backslashes, and autolink `<` `>`.
    marks: Vec<usize>,
    references: Vec<Range<usize>>,
}

impl Oracle {
    fn new(text: &str) -> Self {
        let mut oracle = Oracle {
            content: Vec::new(),
            continued: Vec::new(),
            fence_last_lines: Vec::new(),
            headings: Vec::new(),
            tab_items: Vec::new(),
            marks: Vec::new(),
            references: Vec::new(),
        };
        let bytes = text.as_bytes();
        for (event, range) in Parser::new_ext(text, tern_options()).into_offset_iter() {
            match event {
                Event::Code(_) | Event::InlineHtml(_) => {
                    if let Some(nl) = text[range.clone()].find('\n') {
                        oracle.continued.push(range.start + nl..range.end);
                    }
                    oracle.content.push(range)
                }
                Event::Text(_) => {
                    if range.start > 0 && bytes[range.start - 1] == b'\\' {
                        oracle.marks.push(range.start - 1);
                    }
                    oracle.content.push(range)
                }
                Event::Html(_) => oracle.content.push(range),
                Event::HardBreak => oracle.marks.push(range.start),
                Event::Start(Tag::Link { link_type, .. } | Tag::Image { link_type, .. }) => {
                    match link_type {
                        LinkType::Autolink | LinkType::Email => {
                            oracle.marks.extend([range.start, range.end - 1])
                        }
                        LinkType::Inline => {}
                        _ => {
                            let end = if text[range.end..].starts_with("[]") {
                                range.end + 2
                            } else {
                                range.end
                            };
                            oracle.references.push(range.start..end)
                        }
                    }
                }
                Event::Start(Tag::Item) => {
                    let slice = &text[range.clone()];
                    let rest = slice.trim_start_matches(['\r', '\n']);
                    let start = range.start + slice.len() - rest.len();
                    let line = rest.split('\n').next().unwrap_or("");
                    let lead = line.len() - line.trim_start_matches([' ', '\t', '>']).len();
                    if line[..lead].contains('\t') {
                        oracle.tab_items.push(start..start + line.len());
                    }
                }
                Event::Start(Tag::CodeBlock(CodeBlockKind::Fenced(_))) => {
                    let end = range.start + text[range].trim_end_matches('\n').len();
                    let start = text[..end].rfind('\n').map_or(0, |i| i + 1);
                    oracle.fence_last_lines.push(start..end);
                }
                Event::Start(Tag::Heading { .. }) => oracle.headings.push(range),
                _ => {}
            }
        }
        oracle
    }

    fn is_content(&self, at: usize) -> bool {
        self.content.iter().any(|r| r.contains(&at))
    }
}

/// Whether `at` is in a link reference definition: its line, without the
/// container prefix, parses alone as one that spans the byte.
fn in_definition(text: &str, at: usize) -> bool {
    let start = text[..at].rfind('\n').map_or(0, |i| i + 1);
    let end = text[at..].find('\n').map_or(text.len(), |i| at + i);
    let line = &text[start..end];
    let body = line.trim_start_matches([' ', '\t', '>']);
    let Some(offset) = (at - start).checked_sub(line.len() - body.len()) else {
        return false;
    };
    let parser = Parser::new_ext(body, tern_options()).into_offset_iter();
    let defs = parser.reference_definitions();
    defs.iter().any(|(_, def)| def.span.contains(&offset))
}

fn tern_options() -> pulldown_cmark::Options {
    use pulldown_cmark::Options;
    Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
}

#[derive(Default)]
struct Counts {
    quote_on: usize,
    quote_off: usize,
    continued_quote_on: usize,
    tab_item_marker: usize,
    backslash: usize,
    autolink: usize,
    reference: usize,
    definition: usize,
    fence_on: usize,
    fence_off: usize,
    heading_on: usize,
    heading_off: usize,
}

fn documents(fragments: Vec<&'static str>) -> impl Iterator<Item = String> {
    let mut seed: u64 = 0x5eed_1234_abcd_0001;
    let mut next = move || {
        seed ^= seed << 13;
        seed ^= seed >> 7;
        seed ^= seed << 17;
        seed
    };
    (0..5000).map(move |_| {
        let n = 2 + next() % 10;
        (0..n)
            .map(|_| fragments[(next() % fragments.len() as u64) as usize])
            .collect()
    })
}

const FIXTURE: &str = r#"# Live preview fixture

Some **bold**, *italic*, `code`, ~~strike~~ and a [link](https://example.com).

- bullet one
- bullet **two**
  - nested bullet
1. first
2. second

- [ ] open task
- [x] done task

> A quoted line with *emphasis*
> and a second line.

---

Setext heading
--------------

| Left | Center | Right |
|:-----|:------:|------:|
| a | **bold** | 1 |
| longer cell text | `code` | 12345 |

```rust
fn main() {}
```

end
"#;

/// The line breaks pulldown reports inside each heading of `body`.
fn heading_breaks(body: &str) -> Vec<usize> {
    let mut breaks = Vec::new();
    let mut open = false;
    for event in Parser::new_ext(body, tern_options()) {
        match event {
            Event::Start(Tag::Heading { .. }) => {
                open = true;
                breaks.push(0);
            }
            Event::End(pulldown_cmark::TagEnd::Heading(_)) => open = false,
            Event::SoftBreak | Event::HardBreak if open => *breaks.last_mut().unwrap() += 1,
            _ => {}
        }
    }
    breaks
}

/// Whether deleting exactly `spaces` spaces from `title` gives `head`.
fn adds_spaces(title: &str, head: &str, spaces: usize) -> bool {
    let mut head = head.chars().peekable();
    let mut skipped = 0;
    for c in title.chars() {
        if head.peek() == Some(&c) {
            head.next();
        } else if c == ' ' {
            skipped += 1;
        } else {
            return false;
        }
    }
    head.next().is_none() && skipped == spaces
}

/// Checks the outline and word count against HEAD's, returning the number
/// of headings and whether a line break added a space to a title.
fn assert_outline_and_words_equal_head(text: &str) -> (usize, bool) {
    let start = front_matter(text).map_or(0, |f| f.end);
    let body = &text[start..];
    let headings = analyze(text).1.headings;
    let expected = head::outline(body);
    let breaks = heading_breaks(body);
    assert_eq!(headings.len(), expected.len(), "{text:?}");
    assert_eq!(breaks.len(), expected.len(), "{text:?}");
    for ((got, want), &spaces) in headings.iter().zip(&expected).zip(&breaks) {
        assert_eq!(
            (got.level, got.offset),
            (want.level, start + want.offset),
            "{text:?}"
        );
        assert!(
            adds_spaces(&got.title, &want.title, spaces),
            "{:?} from {:?} with {spaces} breaks in {text:?}",
            got.title,
            want.title
        );
    }
    let (words, expected_words) = (stats(text), head::stats(body));
    assert_eq!(words.words, expected_words.words, "{text:?}");
    assert_eq!(words.reading_minutes(), expected_words.reading_minutes());
    (expected.len(), breaks.iter().any(|&b| b > 0))
}

#[test]
fn analyze_headings_and_stats_equal_head() {
    let documents: Vec<String> = documents([FRAGMENTS, HEADINGS].concat()).collect();
    let (mut with_headings, mut with_breaks, mut with_front) = (0, 0, 0);
    for text in &documents {
        let (headings, breaks) = assert_outline_and_words_equal_head(text);
        with_headings += usize::from(headings > 0);
        with_breaks += usize::from(breaks);
        with_front += usize::from(front_matter(text).is_some_and(|f| f.end < text.len()));
    }
    assert!(
        with_headings > 2500,
        "{with_headings} documents have headings"
    );
    assert!(with_breaks > 100, "{with_breaks} titles span lines");
    assert!(
        with_front > 5,
        "{with_front} documents open with front matter"
    );
    assert_eq!(assert_outline_and_words_equal_head(FIXTURE).0, 2);
    let large: String = "---\ntitle: Large # not a heading\nwords: one two three\n---\n"
        .chars()
        .chain(HEADINGS.iter().cycle().take(10_000).flat_map(|heading| {
            format!("{heading}\nSome *prose* with `code` and a [link](u).\n\n")
                .chars()
                .collect::<Vec<_>>()
        }))
        .collect();
    assert!(large.len() > 500_000);
    assert!(front_matter(&large).is_some());
    assert!(assert_outline_and_words_equal_head(&large).0 > 5000);
}

/// Asserts that `text`'s front matter, `front`, is fence lines of syntax
/// around `meta`, and that the rest of `text` reads as it would alone.
fn assert_front_matter_then_body_alone(text: &str, front: Range<usize>) {
    let (spans, structure) = analyze(text);
    let styles = bytes_styles(text.len(), spans.iter().map(|s| (s.range.clone(), s.style)));
    let open_end = text.find('\n').unwrap() + 1;
    let close = text[..front.end].rfind('\n').unwrap() + 1;
    for (at, style) in styles[..front.end].iter().enumerate() {
        let fence = at < open_end || at >= close;
        let expected = Style {
            code_block: true,
            syntax: fence,
            meta: !fence,
            ..Style::default()
        };
        assert_eq!(*style, expected, "byte {at} of {text:?}");
    }

    let body = front.end;
    let (alone_spans, alone) = analyze(&text[body..]);
    let alone_styles = bytes_styles(
        text.len() - body,
        alone_spans.iter().map(|s| (s.range.clone(), s.style)),
    );
    assert_eq!(styles[body..], alone_styles[..], "{text:?}");
    let shift = |offsets: &[usize]| offsets.iter().map(|o| o + body).collect::<Vec<_>>();
    assert_eq!(structure.rules, shift(&alone.rules), "{text:?}");
    let mut collapsed = vec![0, close];
    collapsed.extend(shift(&alone.collapsed));
    assert_eq!(structure.collapsed, collapsed, "{text:?}");
    let mut blocks = vec![front];
    blocks.extend(alone.blocks.iter().map(|b| b.start + body..b.end + body));
    assert_eq!(structure.blocks, blocks, "{text:?}");
    let headings: Vec<_> = alone
        .headings
        .into_iter()
        .map(|h| OutlineItem {
            offset: h.offset + body,
            ..h
        })
        .collect();
    assert_eq!(structure.headings, headings, "{text:?}");
    let shift_range = |r: &Range<usize>| r.start + body..r.end + body;
    let tables: Vec<_> = alone
        .tables
        .into_iter()
        .map(|mut table| {
            table.range = shift_range(&table.range);
            for cell in table.head.iter_mut().chain(table.rows.iter_mut().flatten()) {
                cell.range = shift_range(&cell.range);
            }
            table
        })
        .collect();
    assert_eq!(structure.tables, tables, "{text:?}");
    let entities: Vec<_> = alone
        .entities
        .into_iter()
        .map(|entity| Entity {
            range: shift_range(&entity.range),
            ..entity
        })
        .collect();
    assert_eq!(structure.entities, entities, "{text:?}");
}

#[test]
fn analyze_spans_differ_from_head_only_where_intended() {
    let (mut docs, mut changed_docs, mut front) = (0, 0, 0);
    let mut counts = Counts::default();
    let mut unexpected = Vec::new();
    let mut examples = Vec::new();
    for text in documents(FRAGMENTS.to_vec()) {
        docs += 1;
        let fronted = format!("---\ntitle: {}\n---\n{text}", "x".repeat(docs % 37 + 1));
        assert_front_matter_then_body_alone(&fronted, front_matter(&fronted).unwrap());
        if let Some(range) = front_matter(&text) {
            front += 1;
            assert_front_matter_then_body_alone(&text, range);
            continue;
        }
        let new = analyze(&text).0;
        let old = head::highlight(&text);
        let new_styles = bytes_styles(text.len(), new.iter().map(|s| (s.range.clone(), s.style)));
        let old_styles = bytes_styles(
            text.len(),
            old.iter().map(|s| {
                let st = s.style;
                (
                    s.range.clone(),
                    Style {
                        heading: st.heading,
                        strong: st.strong,
                        emphasis: st.emphasis,
                        strikethrough: st.strikethrough,
                        code: st.code,
                        code_block: st.code_block,
                        link: st.link,
                        url: st.url,
                        quote: st.quote,
                        syntax: st.syntax,
                        list_marker: st.list_marker,
                        html: st.html,
                        meta: false,
                    },
                )
            }),
        );
        let oracle = Oracle::new(&text);
        let mut doc_changed = false;
        for (at, (a, b)) in new_styles.iter().zip(&old_styles).enumerate() {
            if a == b {
                continue;
            }
            doc_changed = true;
            let same_but_syntax = Style {
                syntax: b.syntax,
                ..*a
            } == *b;
            let in_any = |ranges: &[Range<usize>]| ranges.iter().any(|r| r.contains(&at));
            let same_but_marker = Style {
                list_marker: b.list_marker,
                ..*a
            } == *b;
            if same_but_marker && a.list_marker && in_any(&oracle.tab_items) {
                counts.tab_item_marker += 1;
                continue;
            }
            let dropped = if oracle.marks.contains(&at) {
                Some(if text.as_bytes()[at] == b'\\' {
                    &mut counts.backslash
                } else {
                    &mut counts.autolink
                })
            } else if in_any(&oracle.references) {
                Some(&mut counts.reference)
            } else if in_definition(&text, at) {
                Some(&mut counts.definition)
            } else {
                None
            };
            if let Some(count) = dropped
                && same_but_syntax
                && a.syntax
                && !oracle.is_content(at)
            {
                *count += 1;
                continue;
            }
            let gt = text.as_bytes()[at] == b'>';
            if gt && same_but_syntax && a.syntax && in_any(&oracle.continued) {
                let line = text[..at].rfind('\n').map_or(0, |i| i + 1);
                if text[line..at]
                    .bytes()
                    .all(|b| matches!(b, b' ' | b'\t' | b'>'))
                {
                    counts.continued_quote_on += 1;
                    continue;
                }
            }
            let (on, off) = if gt {
                (&mut counts.quote_on, &mut counts.quote_off)
            } else if a.code_block && in_any(&oracle.fence_last_lines) {
                (&mut counts.fence_on, &mut counts.fence_off)
            } else if in_any(&oracle.headings) {
                (&mut counts.heading_on, &mut counts.heading_off)
            } else {
                unexpected.push((text.clone(), at));
                continue;
            };
            if same_but_syntax && a.syntax != oracle.is_content(at) {
                *if a.syntax { on } else { off } += 1;
            } else {
                unexpected.push((text.clone(), at));
            }
        }
        if doc_changed && examples.len() < 3 && text.len() < 60 {
            examples.push(text.clone());
        }
        changed_docs += usize::from(doc_changed);
    }
    let c = &counts;
    println!(
        "{docs} docs, {changed_docs} with differences (now syntax / no longer syntax): \
         `>` {}/{}, `>` continuing a code span or inline HTML {}/0, \
         fenced-block last line {}/{}, heading {}/{}; tab-indented item markers {} now marked; \
         now syntax: escape and hard-break backslashes {}, autolink brackets {}, reference \
         link brackets and labels {}, reference definitions {}; {} open with front matter; \
         {} unexpected",
        c.quote_on,
        c.quote_off,
        c.continued_quote_on,
        c.fence_on,
        c.fence_off,
        c.heading_on,
        c.heading_off,
        c.tab_item_marker,
        c.backslash,
        c.autolink,
        c.reference,
        c.definition,
        front,
        unexpected.len()
    );
    if let Some(example) = examples.first() {
        println!("example change: {example:?}");
    }
    for (text, at) in unexpected.iter().take(5) {
        println!("unexpected at {at} in {text:?}");
    }
    assert!(unexpected.is_empty());
}
