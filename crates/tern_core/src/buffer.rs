//! A rope-backed text buffer addressed by UTF-8 byte offsets.
//!
//! All public offsets are byte offsets into the document, matching what the UI
//! layer (GPUI) uses for text layout. Offsets passed in are clipped to the
//! nearest valid `char` boundary, so callers can never split a code point.

use std::ops::Range;

use ropey::Rope;
use unicode_segmentation::{GraphemeCursor, GraphemeIncomplete, UnicodeSegmentation};

#[derive(Clone, Default, Debug)]
pub struct Buffer {
    rope: Rope,
}

impl Buffer {
    pub fn new() -> Self {
        Self::default()
    }

    /// Length of the document in bytes.
    pub fn len(&self) -> usize {
        self.rope.len_bytes()
    }

    pub fn is_empty(&self) -> bool {
        self.rope.len_bytes() == 0
    }

    /// Number of lines. An empty document has one (empty) line, and a trailing
    /// newline starts a new empty line.
    pub fn line_count(&self) -> usize {
        self.rope.len_lines()
    }

    pub fn text(&self) -> String {
        self.rope.to_string()
    }

    pub fn rope(&self) -> &Rope {
        &self.rope
    }

    pub fn slice(&self, range: Range<usize>) -> String {
        let range = self.clip_range(range);
        let start = self.rope.byte_to_char(range.start);
        let end = self.rope.byte_to_char(range.end);
        self.rope.slice(start..end).to_string()
    }

    /// Byte range of line `ix`, excluding its line terminator.
    pub fn line_range(&self, ix: usize) -> Range<usize> {
        let ix = ix.min(self.line_count().saturating_sub(1));
        let start = self.rope.line_to_byte(ix);
        let line = self.rope.line(ix);
        let mut len = line.len_bytes();
        // Strip "\n" or "\r\n".
        let chars = line.len_chars();
        if chars > 0 && line.char(chars - 1) == '\n' {
            len -= 1;
            if chars > 1 && line.char(chars - 2) == '\r' {
                len -= 1;
            }
        }
        start..start + len
    }

    /// Text of line `ix`, excluding its line terminator.
    pub fn line(&self, ix: usize) -> String {
        self.slice(self.line_range(ix))
    }

    /// The line containing `offset`.
    pub fn line_for_offset(&self, offset: usize) -> usize {
        self.rope.byte_to_line(self.clip(offset))
    }

    /// Clip `offset` into the document and back to the previous char boundary.
    pub fn clip(&self, offset: usize) -> usize {
        let offset = offset.min(self.len());
        let char_ix = self.rope.byte_to_char(offset);
        self.rope.char_to_byte(char_ix)
    }

    pub fn clip_range(&self, range: Range<usize>) -> Range<usize> {
        let start = self.clip(range.start);
        let end = self.clip(range.end).max(start);
        start..end
    }

    /// Replace `range` with `text`, returning the text that was removed.
    pub fn replace(&mut self, range: Range<usize>, text: &str) -> String {
        let range = self.clip_range(range);
        let start = self.rope.byte_to_char(range.start);
        let end = self.rope.byte_to_char(range.end);
        let removed = self.rope.slice(start..end).to_string();
        if start != end {
            self.rope.remove(start..end);
        }
        if !text.is_empty() {
            self.rope.insert(start, text);
        }
        removed
    }

    /// Convert a byte offset to a UTF-16 code-unit offset (what macOS text
    /// input APIs speak). O(log n) thanks to the rope's indexes.
    pub fn offset_to_utf16(&self, offset: usize) -> usize {
        let char_ix = self.rope.byte_to_char(self.clip(offset));
        self.rope.char_to_utf16_cu(char_ix)
    }

    pub fn offset_from_utf16(&self, utf16: usize) -> usize {
        let utf16 = utf16.min(self.rope.len_utf16_cu());
        let char_ix = self.rope.utf16_cu_to_char(utf16);
        self.rope.char_to_byte(char_ix)
    }

    /// Whether `offset` falls between two grapheme clusters. An offset inside
    /// a char, or past the end, is not a boundary.
    pub fn is_grapheme_boundary(&self, offset: usize) -> bool {
        if offset > self.len() {
            return false;
        }
        let (chunk, start, _, _) = self.rope.chunk_at_byte(offset);
        if !chunk.is_char_boundary(offset - start) {
            return false;
        }
        let mut cursor = GraphemeCursor::new(offset, self.len(), true);
        loop {
            match cursor.is_boundary(chunk, start) {
                Ok(boundary) => return boundary,
                Err(GraphemeIncomplete::PreContext(end)) => {
                    let (chunk, start, _, _) = self.rope.chunk_at_byte(end - 1);
                    cursor.provide_context(chunk, start);
                }
                Err(_) => unreachable!("the cursor's chunk holds the offset"),
            }
        }
    }

    /// Offset of the previous grapheme boundary (never crosses into the
    /// previous line except to step over the newline itself).
    pub fn prev_grapheme(&self, offset: usize) -> usize {
        let offset = self.clip(offset);
        let line_ix = self.line_for_offset(offset);
        let range = self.line_range(line_ix);
        if offset <= range.start {
            return if line_ix == 0 {
                0
            } else {
                self.line_range(line_ix - 1).end
            };
        }
        let text = self.slice(range.start..offset);
        text.grapheme_indices(true)
            .next_back()
            .map(|(ix, _)| range.start + ix)
            .unwrap_or(range.start)
    }

    pub fn next_grapheme(&self, offset: usize) -> usize {
        let offset = self.clip(offset);
        let line_ix = self.line_for_offset(offset);
        let range = self.line_range(line_ix);
        if offset >= range.end {
            return if line_ix + 1 >= self.line_count() {
                self.len()
            } else {
                self.rope.line_to_byte(line_ix + 1)
            };
        }
        let text = self.slice(offset..range.end);
        text.graphemes(true)
            .next()
            .map(|g| offset + g.len())
            .unwrap_or(range.end)
    }

    /// Start of the word before `offset` (macOS ⌥← semantics).
    pub fn prev_word(&self, offset: usize) -> usize {
        let offset = self.clip(offset);
        let line_ix = self.line_for_offset(offset);
        let range = self.line_range(line_ix);
        if offset <= range.start {
            return self.prev_grapheme(offset);
        }
        let text = self.slice(range.start..offset);
        text.unicode_word_indices()
            .next_back()
            .map(|(ix, _)| range.start + ix)
            .unwrap_or(range.start)
    }

    /// End of the word after `offset` (macOS ⌥→ semantics).
    pub fn next_word(&self, offset: usize) -> usize {
        let offset = self.clip(offset);
        let line_ix = self.line_for_offset(offset);
        let range = self.line_range(line_ix);
        if offset >= range.end {
            return self.next_grapheme(offset);
        }
        let text = self.slice(offset..range.end);
        text.unicode_word_indices()
            .next()
            .map(|(ix, word)| offset + ix + word.len())
            .unwrap_or(range.end)
    }

    /// Byte range of the word touching `offset`, used for double-click.
    pub fn word_range_at(&self, offset: usize) -> Range<usize> {
        let offset = self.clip(offset);
        let range = self.line_range(self.line_for_offset(offset));
        let text = self.slice(range.clone());
        for (ix, word) in text.split_word_bound_indices() {
            let start = range.start + ix;
            let end = start + word.len();
            if offset >= start && offset < end || offset == end && end == range.end {
                return start..end;
            }
        }
        offset..offset
    }
}

impl From<&str> for Buffer {
    fn from(text: &str) -> Self {
        Self {
            rope: Rope::from_str(text),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lines_and_ranges() {
        let b = Buffer::from("# Title\r\n\nbody");
        assert_eq!(b.line_count(), 3);
        assert_eq!(b.line(0), "# Title");
        assert_eq!(b.line(1), "");
        assert_eq!(b.line(2), "body");
        assert_eq!(b.line_for_offset(b.len()), 2);
    }

    #[test]
    fn replace_returns_removed() {
        let mut b = Buffer::from("hello world");
        assert_eq!(b.replace(0..5, "goodbye"), "hello");
        assert_eq!(b.text(), "goodbye world");
    }

    #[test]
    fn graphemes_do_not_split_clusters() {
        let b = Buffer::from("a👍🏽b");
        let after_a = 1;
        let after_emoji = b.next_grapheme(after_a);
        assert_eq!(&b.text()[after_emoji..], "b");
        assert_eq!(b.prev_grapheme(after_emoji), after_a);
    }

    #[test]
    fn grapheme_boundaries_agree_with_the_whole_text_across_chunks() {
        let text = "cafe\u{301} 👍🏽 🇺🇸🇸🇪 👨\u{200d}👩\u{200d}👧 a\r\nb ".repeat(300);
        let b = Buffer::from(text.as_str());
        assert!(b.rope().chunks().count() > 10, "the text spans many chunks");
        let boundaries: Vec<usize> = text
            .grapheme_indices(true)
            .map(|(ix, _)| ix)
            .chain([text.len()])
            .collect();
        for offset in 0..=text.len() + 1 {
            assert_eq!(
                b.is_grapheme_boundary(offset),
                boundaries.binary_search(&offset).is_ok(),
                "offset {offset}"
            );
        }
    }

    #[test]
    fn clip_snaps_to_char_boundary() {
        let b = Buffer::from("é");
        assert_eq!(b.clip(1), 0);
        assert_eq!(b.clip(99), 2);
    }

    #[test]
    fn utf16_round_trip() {
        let b = Buffer::from("a😀b");
        assert_eq!(b.offset_to_utf16(5), 3);
        assert_eq!(b.offset_from_utf16(3), 5);
    }

    #[test]
    fn word_motion() {
        let b = Buffer::from("foo bar-baz");
        assert_eq!(b.next_word(0), 3);
        assert_eq!(b.next_word(3), 7);
        assert_eq!(b.prev_word(11), 8);
        assert_eq!(b.word_range_at(5), 4..7);
    }
}
