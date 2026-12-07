//! `front_matter` against pulldown-cmark's own metadata block parser, for
//! documents whose first event pulldown reads as YAML metadata at byte 0.

use proptest::prelude::*;
use pulldown_cmark::{Event, Options, Parser, Tag};
use tern_core::markdown::front_matter;

fn pulldown(text: &str) -> Option<std::ops::Range<usize>> {
    let options = Options::ENABLE_YAML_STYLE_METADATA_BLOCKS;
    match Parser::new_ext(text, options).into_offset_iter().next() {
        Some((Event::Start(Tag::MetadataBlock(_)), range)) if range.start == 0 => Some(range),
        _ => None,
    }
}

const LINES: &[&str] = &[
    "---", "--- ", "---\t", "----", "...", "... ", "..", " ---", "---x", "title: x", "", " ", "\t",
    "# h", "- a",
];

proptest! {
    #![proptest_config(ProptestConfig::with_cases(20_000))]
    #[test]
    fn matches_pulldown(
        lines in prop::collection::vec(prop::sample::select(LINES), 0..7),
        crlf: bool,
        trailing: bool,
    ) {
        let ending = if crlf { "\r\n" } else { "\n" };
        let mut text = lines.join(ending);
        if trailing {
            text.push_str(ending);
        }
        prop_assert_eq!(front_matter(&text), pulldown(&text), "{:?}", text);
    }
}
