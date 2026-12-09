//! Independent oracle for the Formatted view. For generated documents, the
//! non-whitespace characters drawn for every non-table line, with no block
//! active, must equal the non-whitespace characters of pulldown-cmark's own
//! event strings on that line. pulldown has already removed container
//! prefixes, markup, delimiters, backslash escapes and reference definitions
//! from those strings, and decoded entities, so this check does not share
//! `analyze`'s rules for which bytes are syntax.
//!
//! The comparison is per line: each event string counts on the line its
//! range starts on, and lines joined by a multi-line event (a code span or
//! inline HTML across lines) compare as one group.
//!
//! The view adds a few things pulldown has no string for, and the oracle adds
//! them from the event stream: `•` for an unordered item, `☐`/`☑` for a task
//! box (replacing the bullet before it), the ordered item number as written,
//! footnote labels, and an ATX heading's closing hashes, which stay visible.
//!
//! Front matter is the leading block pulldown reads as YAML metadata with
//! that option on; its body lines show as written, and the rest of the
//! document is parsed on its own, without the option, since a later `---`
//! block is not front matter.
//!
//! Known, accepted divergences are skipped (see `accepted`).
//!
//! `TERN_ORACLE_DOCS=200000 cargo test -p tern_core --release --test
//! shown_oracle -- --nocapture` runs a larger sample.

use std::ops::Range;

use pulldown_cmark::{Event, Options, Parser, Tag, TagEnd};
use tern_core::Buffer;
use tern_core::live::{DisplayLine, LineKind, Live};
use tern_core::markdown::analyze;

fn options() -> Options {
    Options::ENABLE_STRIKETHROUGH
        | Options::ENABLE_TABLES
        | Options::ENABLE_TASKLISTS
        | Options::ENABLE_FOOTNOTES
}

fn visible(s: &str) -> impl Iterator<Item = char> + '_ {
    s.chars().filter(|c| !c.is_whitespace())
}

/// Per buffer line, what pulldown-cmark says the reader sees there, and per
/// line whether a multi-line event joins it to the line before.
fn oracle(text: &str) -> (Vec<String>, Vec<bool>) {
    let buffer = Buffer::from(text);
    let line_of = |at: usize| buffer.line_for_offset(at);
    // The line of the first byte at or after `at` that is not whitespace or
    // a quote marker.
    let first_line = |range: &Range<usize>| {
        let slice = &text[range.clone()];
        let rest = slice.trim_start_matches(|c: char| c.is_whitespace() || c == '>');
        line_of(range.start + slice.len() - rest.len())
    };
    let mut lines = vec![String::new(); buffer.line_count()];
    let mut joined = vec![false; buffer.line_count()];
    let mut tables = 0;
    let mut ordered: Vec<bool> = Vec::new();
    let mut heading: Option<Range<usize>> = None;
    let mut bullet: Option<usize> = None;
    let mut events = Vec::new();
    let yaml = options() | Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    let mut leading = Parser::new_ext(text, yaml).into_offset_iter().peekable();
    if leading
        .peek()
        .is_some_and(|(e, r)| matches!(e, Event::Start(Tag::MetadataBlock(_))) && r.start == 0)
    {
        for (event, range) in leading.by_ref() {
            let done = matches!(event, Event::End(TagEnd::MetadataBlock(_)));
            events.push((event, range));
            if done {
                break;
            }
        }
    }
    let body = events.last().map_or(0, |(_, r)| r.end);
    events.extend(
        Parser::new_ext(&text[body..], options())
            .into_offset_iter()
            .map(|(e, r)| (e, r.start + body..r.end + body)),
    );
    for (event, range) in events {
        match event {
            Event::Start(Tag::Table(_)) => tables += 1,
            Event::End(TagEnd::Table) => tables -= 1,
            _ if tables > 0 => {}
            Event::Text(s) | Event::Code(s) | Event::Html(s) | Event::InlineHtml(s) => {
                let (first, last) = (line_of(range.start), line_of(range.end.max(1) - 1));
                for j in &mut joined[first + 1..=last.max(first)] {
                    *j = true;
                }
                lines[first].extend(visible(&s))
            }
            Event::Start(Tag::List(start)) => ordered.push(start.is_some()),
            Event::End(TagEnd::List(_)) => {
                ordered.pop();
            }
            Event::Start(Tag::Item) if ordered.last() == Some(&true) => {
                // The number as written: the first digit run in the item and
                // its delimiter.
                let item = &text[range.clone()];
                let at = item.find(|c: char| c.is_ascii_digit()).unwrap();
                let digits = item[at..].bytes().take_while(u8::is_ascii_digit).count();
                lines[line_of(range.start + at)].push_str(&item[at..at + digits + 1]);
            }
            Event::Start(Tag::Item) => {
                let line = first_line(&range);
                lines[line].push('•');
                bullet = Some(line);
            }
            Event::TaskListMarker(checked) => {
                if let Some(line) = bullet.take()
                    && lines[line].ends_with('•')
                {
                    lines[line].pop();
                }
                lines[line_of(range.start)].push(if checked { '☑' } else { '☐' });
            }
            Event::FootnoteReference(label) => {
                lines[line_of(range.start)].extend(visible(&format!("[^{label}]")))
            }
            Event::Start(Tag::FootnoteDefinition(label)) => {
                lines[first_line(&range)].extend(visible(&format!("[^{label}]:")))
            }
            Event::Start(Tag::Heading { .. }) => heading = Some(range),
            Event::End(TagEnd::Heading(_)) => {
                if let Some(range) = heading.take() {
                    lines[first_line(&range)].push_str(closing_hashes(&text[range]));
                }
            }
            _ => {}
        }
    }
    (lines, joined)
}

/// An ATX heading's closing `#` run: after a space or tab, or the whole
/// content.
fn closing_hashes(heading: &str) -> &str {
    let line = heading.trim_end();
    if line.contains('\n') {
        return "";
    }
    let content = line.trim_start().trim_start_matches('#');
    let body = content.trim_end_matches('#');
    let hashes = &content[body.len()..];
    if body.is_empty() || body.ends_with([' ', '\t']) {
        hashes
    } else {
        ""
    }
}

/// Per buffer line, what the Formatted view draws, as the editor does.
fn shown(text: &str) -> Vec<String> {
    let (spans, structure) = analyze(text);
    let buffer = Buffer::from(text);
    let live = Live::new(&buffer, &spans, &structure);
    (0..buffer.line_count())
        .map(|ix| {
            let raw = buffer.line(ix);
            match live.line(ix, &(0..0)) {
                None => visible(&raw).collect(),
                Some(plan) if plan.kind == LineKind::Text => {
                    visible(&DisplayLine::new(&raw, &plan.replace).text).collect()
                }
                Some(_) => String::new(),
            }
        })
        .collect()
}

/// Lines grouped where a multi-line event joins them, as
/// (first line, pulldown, shown) for every group that differs.
fn mismatches(text: &str) -> Vec<(usize, String, String)> {
    let (want, joined) = oracle(text);
    let got = shown(text);
    let mut out = Vec::new();
    let mut ix = 0;
    while ix < want.len() {
        let end = (ix + 1..want.len())
            .find(|&j| !joined[j])
            .unwrap_or(want.len());
        let (w, g): (String, String) = (want[ix..end].concat(), got[ix..end].concat());
        if w != g {
            out.push((ix, w, g));
        }
        ix = end;
    }
    out
}

/// Divergences the review accepted, each skipped as a whole document: an
/// ATX heading whose closing `#` run follows a tab, because only spaces are
/// treated as part of the opening delimiter's run.
fn accepted(text: &str) -> bool {
    Parser::new_ext(text, options())
        .into_offset_iter()
        .any(|(event, range)| {
            matches!(event, Event::Start(Tag::Heading { .. }))
                && !text[range.clone()].trim_end().contains('\n')
                && text[range].contains('\t')
        })
}

fn check(text: &str) -> bool {
    accepted(text) || mismatches(text).is_empty()
}

/// Smallest failing document reachable by deleting one character at a time.
fn shrink(mut text: String) -> String {
    loop {
        let smaller = text
            .char_indices()
            .map(|(i, c)| {
                let mut t = text.clone();
                t.replace_range(i..i + c.len_utf8(), "");
                t
            })
            .find(|t| !check(t));
        match smaller {
            Some(t) => text = t,
            None => return text,
        }
    }
}

const FRAGMENTS: &[&str] = &[
    "# Title\n",
    "## Closed ##\n",
    "#hashtag\n",
    "===\n",
    "Setext\n---\n",
    "plain *em* **strong** `code` ~~del~~ text\n",
    "[link](https://x.y) and ![img](a.png)\n",
    "> quote line\n",
    "> > nested quote\n",
    "> > > triple\n",
    "> > print(x)\n",
    "> >>> 1 + 1\n",
    "> > ```\n",
    "> <div>\n",
    "    > indented gt\n",
    ">\ttab quote\n",
    "> \t> spaced tab nested\n",
    ">\t> tab nested\n",
    ">     > code in quote\n",
    ">    > four spaces nested\n",
    "lazy continuation\n",
    "- > quoted item\n",
    "  > list quote continuation\n",
    "> - > deep\n",
    ">   > deeper\n",
    "- item\n",
    "  - nested item\n",
    "\t- tab item\n",
    "\t- [ ] tab task\n",
    ">\t- quoted tab item\n",
    "1. ordered\n",
    "2) other ordered\n",
    "- [ ] task\n",
    "> - [x] done\n",
    "1. > q\n",
    "   > r\n",
    "```\n",
    "````\n",
    "~~~\n",
    "```rust\n",
    "  ```\n",
    "    ```\n",
    "- ```\n",
    "let x = 1;\n",
    "> ```\n",
    "> ~~~\n",
    "> code\n",
    "    indented code\n",
    "| a | b |\n|---|---|\n| c | 2 |\n",
    "---\n",
    "* * *\n",
    "<div>html</div>\n",
    "<!--\n",
    "-->\n",
    "> <!--\n",
    "> -->\n",
    "text[^1]\n",
    "[^1]: note\n",
    "> a `multi\n",
    "> line` b\n",
    ">\t> x `tab\n",
    "x `span\n",
    "  > x `y\n",
    "> <span\n",
    "> class=\"q\">t</span>\n",
    "> a <!-- c\n",
    "> # h\n",
    ">\n",
    ">a\n",
    "Use \\*literal\\* and 1\\. or \\\\ and \\a\n",
    "\\# not a heading \\> \\- \\[x\\]\n",
    "Hard break\\\n",
    "> quoted hard\\\n",
    "AT&amp;T &copy; &#169; &#xA9; &bogus; & &amp\n",
    "# Caf&eacute; &lt;h&gt;\n",
    "See <https://example.com> and <me@example.com> and <a:b>\n",
    "> <mailto:x@y.z> &quot;q&quot;\n",
    "Read [the manual][docs] or [docs] or [docs][].\n",
    "![alt][img] and ![img][] and ![img] and [*em* \\]][docs] and [][docs]\n",
    "[undefined] and [x][undefined]\n",
    "- [docs] item\n",
    "[docs]: https://example.com\n",
    "[img]: a.png \"Title\"\n",
    "> [q]: /quoted 'title'\n",
    "[multi]:\n",
    "  /dest\n",
    "  \"title\"\n",
    "- [item-def]: /x\n",
    "\n",
    "\n",
    "\n",
];

const CHARS: &[&str] = &[
    ">",
    " ",
    " ",
    "\t",
    "-",
    "`",
    "~",
    "#",
    "=",
    "a",
    "b",
    "\n",
    "\n",
    "*",
    "[",
    "]",
    "(",
    ")",
    "<",
    ">",
    "1",
    ".",
    "|",
    "x",
    "\\",
    "\\",
    "&",
    "&",
    "amp;",
    "copy;",
    "#169;",
    "#x41;",
    "#10;",
    "#1;",
    ";",
    "https://e.c",
    "m@e.c",
    ":",
    "!",
    "\"",
    "\r\n",
    "[d]",
    "[d]: /u",
    "]:",
];

struct Rng(u64);

impl Rng {
    fn below(&mut self, n: usize) -> usize {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        (self.0 % n as u64) as usize
    }
}

fn fragment_doc(rng: &mut Rng) -> String {
    let n = 1 + rng.below(8);
    let mut text: String = (0..n)
        .map(|_| FRAGMENTS[rng.below(FRAGMENTS.len())])
        .collect();
    if rng.below(5) == 0 {
        text = text.replace('\n', "\r\n");
    }
    if rng.below(7) == 0 {
        let ending = if text.ends_with("\r\n") { 2 } else { 1 };
        text.truncate(text.len() - ending);
    }
    text
}

const LINES: &[&str] = &[
    "---", "--- ", "----", "...", " ---", "title: x", "", " ", "# h", "Setext", "===", "- a",
    "```", "> q",
];

/// Whole lines, so `---` blocks land at the start and in the middle.
fn line_doc(rng: &mut Rng) -> String {
    let n = 1 + rng.below(8);
    let ending = if rng.below(4) == 0 { "\r\n" } else { "\n" };
    let mut text: String = (0..n)
        .map(|_| format!("{}{ending}", LINES[rng.below(LINES.len())]))
        .collect();
    if rng.below(7) == 0 {
        text.truncate(text.len() - ending.len());
    }
    text
}

fn char_doc(rng: &mut Rng) -> String {
    let n = 1 + rng.below(24);
    (0..n).map(|_| CHARS[rng.below(CHARS.len())]).collect()
}

#[test]
fn formatted_view_shows_what_pulldown_says() {
    let docs: usize = std::env::var("TERN_ORACLE_DOCS")
        .ok()
        .and_then(|n| n.parse().ok())
        .unwrap_or(20_000);
    let mut rng = Rng(0x1234_5678_9abc_def1);
    let (mut failures, mut skipped) = (0, 0);
    let mut examples = std::collections::BTreeSet::new();
    for i in 0..docs {
        let text = match i % 3 {
            0 => fragment_doc(&mut rng),
            1 => char_doc(&mut rng),
            _ => line_doc(&mut rng),
        };
        if accepted(&text) {
            skipped += 1;
        } else if !mismatches(&text).is_empty() {
            failures += 1;
            if examples.len() < 10 {
                examples.insert(shrink(text));
            }
        }
    }
    println!("{docs} docs, {skipped} skipped as accepted, {failures} failures");
    for text in &examples {
        println!("  {text:?}");
        for (line, want, got) in mismatches(text) {
            println!("    line {line}: pulldown {want:?}, shown {got:?}");
        }
    }
    assert_eq!(failures, 0);
}
