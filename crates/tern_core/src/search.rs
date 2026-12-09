//! Find in a document: every case-insensitive match of a query, and stepping
//! from one match to the next.

use std::ops::Range;

use crate::Buffer;

/// Every match of a query in one version of a buffer: sorted, non-empty,
/// non-overlapping byte ranges on grapheme boundaries.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Matches {
    ranges: Vec<Range<usize>>,
}

impl Matches {
    /// Find `query` in `buffer`, ignoring case. An empty query matches
    /// nothing. Matches don't overlap: "aa" occurs twice in "aaaa". A match
    /// never splits a grapheme, so "e" doesn't match the "e" of "e" plus a
    /// combining accent.
    pub fn find(buffer: &Buffer, query: &str) -> Self {
        let mut needle = String::with_capacity(query.len());
        for c in query.chars() {
            fold(c, &mut needle);
        }
        let Some(first) = needle.chars().next() else {
            return Self::default();
        };
        let folded = Folded::new(buffer);
        let mut ranges: Vec<Range<usize>> = Vec::new();
        let mut from = 0;
        while let Some(found) = folded.text[from..].find(needle.as_str()) {
            let at = from + found;
            let end = at + needle.len();
            let range = folded.source(at, false)..folded.source(end, true);
            let fits = ranges.last().is_none_or(|last| last.end <= range.start)
                && folded.is_boundary(buffer, at, range.start)
                && folded.is_boundary(buffer, end, range.end);
            if fits {
                ranges.push(range);
                from = end;
            } else {
                from = at + first.len_utf8();
            }
        }
        Self { ranges }
    }

    pub fn len(&self) -> usize {
        self.ranges.len()
    }

    pub fn is_empty(&self) -> bool {
        self.ranges.is_empty()
    }

    pub fn get(&self, ix: usize) -> Option<Range<usize>> {
        self.ranges.get(ix).cloned()
    }

    /// Index of the match that is exactly `range`.
    pub fn index_of(&self, range: &Range<usize>) -> Option<usize> {
        let ix = self.ranges.partition_point(|r| r.start < range.start);
        (self.ranges.get(ix) == Some(range)).then_some(ix)
    }

    /// The first match starting at or after `offset`, wrapping around to the
    /// first match in the document.
    pub fn next(&self, offset: usize) -> Option<usize> {
        if self.ranges.is_empty() {
            return None;
        }
        let ix = self.ranges.partition_point(|r| r.start < offset);
        Some(if ix == self.ranges.len() { 0 } else { ix })
    }

    /// The last match ending at or before `offset`, wrapping around to the
    /// last match in the document.
    pub fn previous(&self, offset: usize) -> Option<usize> {
        let ix = self.ranges.partition_point(|r| r.end <= offset);
        ix.checked_sub(1).or(self.ranges.len().checked_sub(1))
    }

    /// The matches that share at least one byte with `range`.
    pub fn overlapping(&self, range: Range<usize>) -> &[Range<usize>] {
        let start = self.ranges.partition_point(|r| r.end <= range.start);
        let end = self.ranges.partition_point(|r| r.start < range.end);
        &self.ranges[start..end.max(start)]
    }

    /// The find bar's count: "3 of 12" when `selection` is a match,
    /// otherwise how many matches there are.
    pub fn label(&self, selection: &Range<usize>) -> String {
        match (self.index_of(selection), self.len()) {
            (_, 0) => "No matches".into(),
            (Some(ix), total) => format!("{} of {}", grouped(ix + 1), grouped(total)),
            (None, 1) => "1 match".into(),
            (None, total) => format!("{} matches", grouped(total)),
        }
    }
}

/// Append the case-folded form of `c`. Lowercasing is context-free here, so
/// final sigma is folded by hand to match the other sigmas.
fn fold(c: char, out: &mut String) {
    match c {
        c if c.is_ascii() => out.push(c.to_ascii_lowercase()),
        'ς' => out.push('σ'),
        c => out.extend(c.to_lowercase()),
    }
}

/// A buffer's text, case-folded, with the way back to buffer offsets.
struct Folded {
    text: String,
    /// The chars whose folded form has a different byte length than their
    /// source (such as "ẞ" to "ß", or "İ" to "i̇"), in text order. Between
    /// them, folded and source offsets differ by a constant.
    shifts: Vec<Shift>,
}

struct Shift {
    folded: usize,
    folded_len: usize,
    source: usize,
    source_len: usize,
}

impl Folded {
    fn new(buffer: &Buffer) -> Self {
        let mut text = String::with_capacity(buffer.len());
        let mut shifts = Vec::new();
        let mut base = 0;
        for chunk in buffer.rope().chunks() {
            if chunk.is_ascii() {
                let at = text.len();
                text.push_str(chunk);
                text[at..].make_ascii_lowercase();
            } else {
                for (ix, c) in chunk.char_indices() {
                    let at = text.len();
                    fold(c, &mut text);
                    if text.len() - at != c.len_utf8() {
                        shifts.push(Shift {
                            folded: at,
                            folded_len: text.len() - at,
                            source: base + ix,
                            source_len: c.len_utf8(),
                        });
                    }
                }
            }
            base += chunk.len();
        }
        Self { text, shifts }
    }

    /// Whether folded offset `at`, which maps to buffer offset `source`, is a
    /// grapheme boundary in the buffer. An ASCII byte outside a shift is the
    /// buffer's own char, and two ASCII chars always have a boundary between
    /// them unless they are "\r\n", so only the rest asks the buffer.
    fn is_boundary(&self, buffer: &Buffer, at: usize, source: usize) -> bool {
        let bytes = self.text.as_bytes();
        let plain = |ix: usize| bytes.get(ix).is_some_and(u8::is_ascii) && !self.shifted(ix);
        if at > 0 && plain(at - 1) && plain(at) {
            return (bytes[at - 1], bytes[at]) != (b'\r', b'\n');
        }
        buffer.is_grapheme_boundary(source)
    }

    /// Whether folded byte `ix` belongs to a char whose fold changed length.
    fn shifted(&self, ix: usize) -> bool {
        let next = self
            .shifts
            .partition_point(|s| s.folded + s.folded_len <= ix);
        self.shifts.get(next).is_some_and(|s| s.folded <= ix)
    }

    /// Buffer offset for folded offset `at`. Inside a char that folded to
    /// several chars, a start maps to the char's start and an end to its end,
    /// so a match always covers whole source chars.
    fn source(&self, at: usize, end: bool) -> usize {
        let ix = self.shifts.partition_point(|s| s.folded < at);
        let Some(shift) = ix.checked_sub(1).map(|ix| &self.shifts[ix]) else {
            return at;
        };
        let folded_end = shift.folded + shift.folded_len;
        if at >= folded_end {
            shift.source + shift.source_len + (at - folded_end)
        } else if end {
            shift.source + shift.source_len
        } else {
            shift.source
        }
    }
}

/// `n` with thousands separators: 12,345.
fn grouped(n: usize) -> String {
    let digits = n.to_string();
    let mut out = String::with_capacity(digits.len() + digits.len() / 3);
    for (ix, digit) in digits.chars().enumerate() {
        if ix > 0 && (digits.len() - ix).is_multiple_of(3) {
            out.push(',');
        }
        out.push(digit);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(text: &str, query: &str) -> Vec<String> {
        let buffer = Buffer::from(text);
        let matches = Matches::find(&buffer, query);
        (0..matches.len())
            .map(|ix| buffer.slice(matches.get(ix).unwrap()))
            .collect()
    }

    fn ranges(text: &str, query: &str) -> Vec<Range<usize>> {
        let matches = Matches::find(&Buffer::from(text), query);
        (0..matches.len())
            .map(|ix| matches.get(ix).unwrap())
            .collect()
    }

    #[test]
    fn ignores_case_both_ways() {
        assert_eq!(
            ranges("Tern tern TERN tErN", "tern"),
            [0..4, 5..9, 10..14, 15..19]
        );
        assert_eq!(found("Tern tern TERN", "TeRn"), ["Tern", "tern", "TERN"]);
    }

    #[test]
    fn empty_or_missing_query_matches_nothing() {
        assert!(Matches::find(&Buffer::from("text"), "").is_empty());
        assert!(Matches::find(&Buffer::from("text"), "absent").is_empty());
        assert!(Matches::find(&Buffer::from(""), "a").is_empty());
    }

    #[test]
    fn matches_do_not_overlap() {
        assert_eq!(ranges("aaaaa", "aa"), [0..2, 2..4]);
    }

    #[test]
    fn finds_matches_across_rope_chunk_boundaries() {
        let text: String = (0..4000).map(|i| format!("word{i} ")).collect();
        let buffer = Buffer::from(text.as_str());
        let boundaries: Vec<usize> = buffer
            .rope()
            .chunks()
            .scan(0, |end, chunk| {
                *end += chunk.len();
                Some(*end)
            })
            .collect();
        assert!(boundaries.len() > 10, "the text spans many chunks");

        let mut straddling = 0;
        for &boundary in &boundaries[..boundaries.len() - 1] {
            let start = text[..boundary].rfind(' ').map_or(0, |ix| ix + 1);
            let end = boundary + text[boundary..].find(' ').unwrap();
            if start == boundary || end == boundary {
                continue;
            }
            let word = &text[start..end];
            let matches = Matches::find(&buffer, &word.to_uppercase());
            let exact = (0..matches.len()).any(|ix| matches.get(ix) == Some(start..end));
            assert!(exact, "{word} straddles byte {boundary}");
            straddling += 1;
        }
        assert!(straddling > 0, "some word straddles a chunk boundary");
    }

    #[test]
    fn offsets_stay_on_char_boundaries_in_multibyte_text() {
        let text = "café 👍🏽 CAFÉ naïve NAÏVE";
        assert_eq!(found(text, "Café"), ["café", "CAFÉ"]);
        assert_eq!(found(text, "naïve"), ["naïve", "NAÏVE"]);
        assert_eq!(found(text, "👍🏽"), ["👍🏽"]);
        assert_eq!(ranges(text, "café"), [0..5, 15..20]);
    }

    #[test]
    fn folds_that_change_byte_length_map_back_to_whole_chars() {
        // "ẞ" (3 bytes) folds to "ß" (2), and the Kelvin sign (3) to "k" (1).
        assert_eq!(found("GROẞ groß Groß", "groß"), ["GROẞ", "groß", "Groß"]);
        assert_eq!(ranges("GROẞ groß", "GROSS"), []);
        assert_eq!(found("5 \u{212A} and 5 k", "5 k"), ["5 \u{212A}", "5 k"]);
        // "İ" (2 bytes) folds to "i̇" (3): matches stay on whole chars after it.
        assert_eq!(
            found("İstanbul İSTANBUL", "İstanbul"),
            ["İstanbul", "İSTANBUL"]
        );
        assert_eq!(found("İz", "i"), ["İ"]);
        assert_eq!(ranges("ẞ İ ẞ x", "x").first(), Some(&(11..12)));
    }

    #[test]
    fn matches_start_and_end_between_graphemes() {
        // "e" plus a combining acute is one grapheme, so typing over a match
        // never strands the accent on the new text.
        assert_eq!(ranges("cafe\u{301} cafe cafe", "cafe"), [7..11, 12..16]);
        assert_eq!(found("cafe\u{301}", "CAFE\u{301}"), ["cafe\u{301}"]);
        assert_eq!(found("👍🏽 👍", "👍"), ["👍"]);
        assert_eq!(ranges("👨\u{200d}👩\u{200d}👧", "👩"), []);
        // Flags pair regional indicators from the start of the run: 🇺🇸 then 🇸🇸.
        assert_eq!(ranges("🇺🇸🇸🇸 🇸🇸", "🇸🇸"), [8..16, 17..25]);
        assert_eq!(ranges("🇺🇸🇸🇪", "🇸🇸"), []);
        assert_eq!(ranges("a\r\nb", "\r"), []);
        assert_eq!(ranges("a\r\nb a\r\n", "A\r\n"), [0..3, 5..8]);
    }

    #[test]
    fn multi_char_folds_never_make_matches_overlap() {
        // Each "İ" folds to "i" plus a combining dot, so the folded text has
        // two matches that map back onto the same middle "İ".
        let found = ranges("İAİAİ", "\u{307}ai");
        assert!(!found.is_empty());
        assert!(
            found.windows(2).all(|w| w[0].end <= w[1].start),
            "{found:?}"
        );
    }

    #[test]
    fn final_sigma_matches_other_sigmas() {
        assert_eq!(found("ΟΔΟΣ οδος", "οδοσ"), ["ΟΔΟΣ", "οδος"]);
        assert_eq!(found("ΟΔΟΣ οδος", "ΟΔΟΣ"), ["ΟΔΟΣ", "οδος"]);
    }

    #[test]
    fn next_and_previous_wrap_around() {
        let matches = Matches::find(&Buffer::from("ab ab ab"), "ab");
        assert_eq!(matches.next(0), Some(0), "a match at the offset counts");
        assert_eq!(matches.next(1), Some(1));
        assert_eq!(matches.next(7), Some(0), "wraps to the first");
        assert_eq!(
            matches.previous(8),
            Some(2),
            "a match ending at the offset counts"
        );
        assert_eq!(matches.previous(5), Some(1));
        assert_eq!(matches.previous(4), Some(0));
        assert_eq!(matches.previous(1), Some(2), "wraps to the last");

        let none = Matches::find(&Buffer::from("ab"), "x");
        assert_eq!(none.next(0), None);
        assert_eq!(none.previous(0), None);
    }

    #[test]
    fn index_of_needs_the_exact_range() {
        let matches = Matches::find(&Buffer::from("ab ab"), "ab");
        assert_eq!(matches.index_of(&(3..5)), Some(1));
        assert_eq!(matches.index_of(&(3..4)), None);
        assert_eq!(matches.index_of(&(2..2)), None);
    }

    #[test]
    fn overlapping_returns_matches_touching_a_range() {
        let matches = Matches::find(&Buffer::from("ab\nxab ab\nab"), "ab");
        assert_eq!(matches.overlapping(3..9), [4..6, 7..9]);
        assert_eq!(matches.overlapping(5..8), [4..6, 7..9]);
        assert_eq!(matches.overlapping(2..4), []);
        assert_eq!(matches.overlapping(6..6), []);
    }

    #[test]
    fn label_counts_matches_and_names_the_selected_one() {
        let buffer = Buffer::from("ab ab ab");
        let matches = Matches::find(&buffer, "ab");
        assert_eq!(matches.label(&(3..5)), "2 of 3");
        assert_eq!(matches.label(&(0..0)), "3 matches");
        assert_eq!(Matches::find(&buffer, "ab a").label(&(0..0)), "1 match");
        assert_eq!(Matches::find(&buffer, "x").label(&(0..0)), "No matches");

        let many = Matches::find(&Buffer::from("a".repeat(12_345).as_str()), "a");
        assert_eq!(many.label(&(1233..1234)), "1,234 of 12,345");
        assert_eq!(many.label(&(0..2)), "12,345 matches");
    }
}
