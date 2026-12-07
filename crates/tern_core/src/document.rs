//! A Markdown document: buffer + selection + history + file binding.
//!
//! Everything here is UI-agnostic so editing behavior can be unit tested
//! without a window. Visual motions (up/down across wrapped lines, page
//! up/down) live in the UI layer because they depend on layout.

use std::fs;
use std::io::{self, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use crate::Buffer;
use crate::history::{Edit, EditKind, History};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Selection {
    /// Where the selection started; stays put while extending.
    pub anchor: usize,
    /// Where the cursor is; moves while extending.
    pub head: usize,
}

impl Selection {
    pub fn cursor(offset: usize) -> Self {
        Self {
            anchor: offset,
            head: offset,
        }
    }

    pub fn range(&self) -> Range<usize> {
        self.anchor.min(self.head)..self.anchor.max(self.head)
    }

    pub fn is_empty(&self) -> bool {
        self.anchor == self.head
    }

    pub fn reversed(&self) -> bool {
        self.head < self.anchor
    }
}

/// The file as this document last read or wrote it. A different stamp at
/// save time means another app wrote the file in between.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct DiskStamp {
    len: u64,
    modified: Option<SystemTime>,
    #[cfg(unix)]
    dev: u64,
    #[cfg(unix)]
    ino: u64,
}

impl DiskStamp {
    fn of(meta: &fs::Metadata) -> Self {
        #[cfg(unix)]
        use std::os::unix::fs::MetadataExt as _;
        Self {
            len: meta.len(),
            modified: meta.modified().ok(),
            #[cfg(unix)]
            dev: meta.dev(),
            #[cfg(unix)]
            ino: meta.ino(),
        }
    }

    fn read(path: &Path) -> io::Result<Self> {
        fs::metadata(path).map(|meta| Self::of(&meta))
    }
}

/// The document written to a temp file beside `path`, ready to replace it.
struct Staged {
    tmp: PathBuf,
    path: PathBuf,
    stamp: DiskStamp,
}

#[derive(Debug)]
pub enum SaveError {
    /// Another app changed the file since this document opened or saved it.
    ChangedOnDisk,
    Io(io::Error),
}

impl From<io::Error> for SaveError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

#[derive(Default, Debug)]
pub struct Document {
    buffer: Buffer,
    selection: Selection,
    history: History,
    path: Option<PathBuf>,
    disk: Option<DiskStamp>,
    /// Incremented on every content change; lets views cache derived data.
    version: u64,
    saved_version: u64,
}

impl Document {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn from_text(text: &str) -> Self {
        Self {
            buffer: Buffer::from(text),
            ..Self::default()
        }
    }

    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let path = path.as_ref();
        // Stamp before reading, so a write in between reads as a conflict
        // at save time instead of slipping through.
        let disk = DiskStamp::read(path).ok();
        let text = fs::read_to_string(path)?;
        Ok(Self {
            path: Some(path.to_path_buf()),
            disk,
            ..Self::from_text(&text)
        })
    }

    /// Save to the document's path, unless another app changed the file
    /// since it was opened or last saved. [`Self::save_force`] overwrites.
    pub fn save(&mut self) -> Result<(), SaveError> {
        let staged = self.stage()?;
        if self
            .disk
            .is_some_and(|then| DiskStamp::read(&staged.path).is_ok_and(|now| now != then))
        {
            fs::remove_file(&staged.tmp).ok();
            return Err(SaveError::ChangedOnDisk);
        }
        Ok(self.commit(staged)?)
    }

    /// Atomically write the document to its path (write temp file + rename),
    /// so a crash mid-save can never truncate the user's file.
    pub fn save_force(&mut self) -> io::Result<()> {
        let staged = self.stage()?;
        self.commit(staged)
    }

    fn stage(&self) -> io::Result<Staged> {
        let path = self
            .path
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "document has no path"))?;
        let dir = path.parent().filter(|p| !p.as_os_str().is_empty());
        let dir = dir.unwrap_or(Path::new("."));
        let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("doc");
        let tmp = dir.join(format!(".{file_name}.tern-tmp"));
        let mut file = fs::File::create(&tmp)?;
        for chunk in self.buffer.rope().chunks() {
            file.write_all(chunk.as_bytes())?;
        }
        file.sync_all()?;
        // Stamp our own write. A stat of `path` after the rename could pick
        // up another app's write instead.
        let stamp = DiskStamp::of(&file.metadata()?);
        Ok(Staged { tmp, path, stamp })
    }

    fn commit(&mut self, staged: Staged) -> io::Result<()> {
        fs::rename(&staged.tmp, &staged.path)?;
        self.saved_version = self.version;
        self.disk = Some(staged.stamp);
        Ok(())
    }

    /// Save to `path` without the outside-change check, because the save
    /// panel already asked before replacing a file there.
    pub fn save_as(&mut self, path: impl Into<PathBuf>) -> io::Result<()> {
        self.path = Some(path.into());
        self.save_force()
    }

    // ---- accessors -------------------------------------------------------

    pub fn buffer(&self) -> &Buffer {
        &self.buffer
    }

    pub fn text(&self) -> String {
        self.buffer.text()
    }

    pub fn selection(&self) -> Selection {
        self.selection
    }

    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn is_dirty(&self) -> bool {
        self.version != self.saved_version
    }

    pub fn title(&self) -> String {
        self.path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled".into())
    }

    /// (line, column) of the cursor, both 0-based; column counts chars.
    pub fn cursor_position(&self) -> (usize, usize) {
        let head = self.selection.head;
        let line = self.buffer.line_for_offset(head);
        let start = self.buffer.line_range(line).start;
        let col = self.buffer.slice(start..head).chars().count();
        (line, col)
    }

    // ---- selection -------------------------------------------------------

    pub fn set_selection(&mut self, selection: Selection) {
        let anchor = self.buffer.clip(selection.anchor);
        let head = self.buffer.clip(selection.head);
        if self.selection != (Selection { anchor, head }) {
            self.history.seal();
        }
        self.selection = Selection { anchor, head };
    }

    /// Move the cursor to `offset`, extending the selection if `extend`.
    pub fn move_to(&mut self, offset: usize, extend: bool) {
        let anchor = if extend {
            self.selection.anchor
        } else {
            offset
        };
        self.set_selection(Selection {
            anchor,
            head: offset,
        });
    }

    pub fn move_left(&mut self, extend: bool) {
        let sel = self.selection;
        if !extend && !sel.is_empty() {
            return self.move_to(sel.range().start, false);
        }
        self.move_to(self.buffer.prev_grapheme(sel.head), extend);
    }

    pub fn move_right(&mut self, extend: bool) {
        let sel = self.selection;
        if !extend && !sel.is_empty() {
            return self.move_to(sel.range().end, false);
        }
        self.move_to(self.buffer.next_grapheme(sel.head), extend);
    }

    pub fn move_word_left(&mut self, extend: bool) {
        self.move_to(self.buffer.prev_word(self.selection.head), extend);
    }

    pub fn move_word_right(&mut self, extend: bool) {
        self.move_to(self.buffer.next_word(self.selection.head), extend);
    }

    pub fn move_line_start(&mut self, extend: bool) {
        let line = self.buffer.line_for_offset(self.selection.head);
        self.move_to(self.buffer.line_range(line).start, extend);
    }

    pub fn move_line_end(&mut self, extend: bool) {
        let line = self.buffer.line_for_offset(self.selection.head);
        self.move_to(self.buffer.line_range(line).end, extend);
    }

    pub fn move_doc_start(&mut self, extend: bool) {
        self.move_to(0, extend);
    }

    pub fn move_doc_end(&mut self, extend: bool) {
        self.move_to(self.buffer.len(), extend);
    }

    pub fn select_all(&mut self) {
        self.set_selection(Selection {
            anchor: 0,
            head: self.buffer.len(),
        });
    }

    pub fn selected_text(&self) -> String {
        self.buffer.slice(self.selection.range())
    }

    // ---- editing ---------------------------------------------------------

    /// The single primitive every edit goes through.
    pub fn edit(&mut self, range: Range<usize>, text: &str, kind: EditKind, cursor: Selection) {
        self.edit_at(range, text, kind, cursor, Instant::now());
    }

    fn edit_at(
        &mut self,
        range: Range<usize>,
        text: &str,
        kind: EditKind,
        selection_after: Selection,
        now: Instant,
    ) {
        let range = self.buffer.clip_range(range);
        let old_text = self.buffer.replace(range.clone(), text);
        let selection_before = self.selection;
        self.selection = Selection {
            anchor: self.buffer.clip(selection_after.anchor),
            head: self.buffer.clip(selection_after.head),
        };
        if old_text == text {
            return;
        }
        self.version += 1;
        self.history.record(
            Edit {
                range,
                old_text,
                new_text: text.to_owned(),
            },
            kind,
            selection_before,
            self.selection,
            now,
        );
    }

    /// Replace the selection with `text` (typing, IME commit, paste).
    pub fn insert(&mut self, text: &str) {
        let range = self.selection.range();
        let kind = if text.chars().count() == 1 && text != "\n" {
            EditKind::Typing
        } else {
            EditKind::Other
        };
        let end = range.start + text.len();
        self.edit(range, text, kind, Selection::cursor(end));
    }

    pub fn backspace(&mut self) {
        let sel = self.selection;
        let range = if sel.is_empty() {
            self.buffer.prev_grapheme(sel.head)..sel.head
        } else {
            sel.range()
        };
        if range.is_empty() {
            return;
        }
        self.edit(
            range.clone(),
            "",
            EditKind::Deleting,
            Selection::cursor(range.start),
        );
    }

    pub fn delete(&mut self) {
        let sel = self.selection;
        let range = if sel.is_empty() {
            sel.head..self.buffer.next_grapheme(sel.head)
        } else {
            sel.range()
        };
        if range.is_empty() {
            return;
        }
        self.edit(
            range.clone(),
            "",
            EditKind::Deleting,
            Selection::cursor(range.start),
        );
    }

    pub fn delete_word_left(&mut self) {
        if self.selection.is_empty() {
            let head = self.selection.head;
            self.selection.anchor = self.buffer.prev_word(head);
        }
        self.backspace();
    }

    pub fn delete_to_line_start(&mut self) {
        if self.selection.is_empty() {
            let line = self.buffer.line_for_offset(self.selection.head);
            self.selection.anchor = self.buffer.line_range(line).start;
        }
        self.backspace();
    }

    /// Enter key: continues lists, task lists, and block quotes; pressing
    /// Enter on an empty list item ends the list instead.
    pub fn newline(&mut self) {
        let head = self.selection.range().start;
        let line_ix = self.buffer.line_for_offset(head);
        let line_range = self.buffer.line_range(line_ix);
        let before_cursor = self.buffer.slice(line_range.start..head);

        if self.selection.is_empty()
            && let Some(marker) = list_marker(&before_cursor)
        {
            if before_cursor.trim_end() == marker.text.trim_end() && head == line_range.end {
                // Empty item: remove the marker and end the list.
                self.edit(
                    line_range.start..head,
                    "",
                    EditKind::Other,
                    Selection::cursor(line_range.start),
                );
                return;
            }
            let continuation = format!("\n{}", marker.next);
            return self.insert(&continuation);
        }
        self.insert("\n");
    }

    /// Tab key: indents list items and multi-line selections, otherwise
    /// inserts spaces.
    pub fn tab(&mut self) {
        let range = self.selection.range();
        let line = self.buffer.line_for_offset(range.start);
        let multi_line = line != self.buffer.line_for_offset(range.end);
        if multi_line || list_marker(&self.buffer.line(line)).is_some() {
            self.indent(false);
        } else {
            self.insert("    ");
        }
    }

    /// Indent (or outdent) every line touched by the selection.
    pub fn indent(&mut self, outdent: bool) {
        const INDENT: &str = "  ";
        let sel = self.selection;
        let range = sel.range();
        let first = self.buffer.line_for_offset(range.start);
        let last = self.buffer.line_for_offset(range.end);
        let block = self.buffer.line_range(first).start..self.buffer.line_range(last).end;
        let text = self.buffer.slice(block.clone());

        let mut out = String::with_capacity(text.len() + INDENT.len() * (last - first + 1));
        let mut delta_first: isize = 0;
        let mut delta_total: isize = 0;
        for (ix, line) in text.split('\n').enumerate() {
            if ix > 0 {
                out.push('\n');
            }
            let delta = if outdent {
                let strip = line.len() - line.trim_start_matches(' ').len();
                let strip = strip.min(INDENT.len());
                out.push_str(&line[strip..]);
                -(strip as isize)
            } else {
                out.push_str(INDENT);
                out.push_str(line);
                INDENT.len() as isize
            };
            if ix == 0 {
                delta_first = delta;
            }
            delta_total += delta;
        }

        let shift = |offset: usize, delta: isize| {
            (offset as isize + delta).max(block.start as isize) as usize
        };
        let (start_delta, end_delta) = (delta_first, delta_total);
        let new_sel = if sel.reversed() {
            Selection {
                anchor: shift(sel.anchor, end_delta),
                head: shift(sel.head, start_delta),
            }
        } else {
            Selection {
                anchor: shift(sel.anchor, start_delta),
                head: shift(sel.head, end_delta),
            }
        };
        self.edit(block, &out, EditKind::Other, new_sel);
    }

    /// Wrap the selection in `marker` (e.g. `**`), or unwrap it if it is
    /// already wrapped. With an empty selection, inserts a pair and places
    /// the cursor between them.
    pub fn toggle_wrap(&mut self, marker: &str) {
        let range = self.selection.range();
        let m = marker.len();
        let len = self.buffer.len();

        // Already wrapped from outside: **|text|**
        if range.start >= m
            && range.end + m <= len
            && self.buffer.slice(range.start - m..range.start) == marker
            && self.buffer.slice(range.end..range.end + m) == marker
        {
            let inner = self.buffer.slice(range.clone());
            let outer = range.start - m..range.end + m;
            let sel = Selection {
                anchor: range.start - m,
                head: range.end - m,
            };
            return self.edit(outer, &inner, EditKind::Other, sel);
        }

        // Selection includes the markers: |**text**|
        let selected = self.buffer.slice(range.clone());
        if selected.len() >= 2 * m && selected.starts_with(marker) && selected.ends_with(marker) {
            let inner = &selected[m..selected.len() - m];
            let sel = Selection {
                anchor: range.start,
                head: range.start + inner.len(),
            };
            return self.edit(range, inner, EditKind::Other, sel);
        }

        let wrapped = format!("{marker}{selected}{marker}");
        let sel = Selection {
            anchor: range.start + m,
            head: range.end + m,
        };
        self.edit(range, &wrapped, EditKind::Other, sel);
    }

    /// Set the current line's heading level (0 = paragraph). Applying the
    /// level the line already has toggles it off.
    pub fn set_heading(&mut self, level: usize) {
        let head = self.selection.head;
        let line_ix = self.buffer.line_for_offset(head);
        let range = self.buffer.line_range(line_ix);
        let line = self.buffer.slice(range.clone());
        let existing = line.chars().take_while(|c| *c == '#').count();
        let has_heading = existing > 0 && line[existing..].starts_with(' ')
            || existing == line.len() && existing > 0;
        let (current, body) = if has_heading {
            (existing, line[existing..].trim_start())
        } else {
            (0, line.as_str())
        };
        let level = if level == current { 0 } else { level.min(6) };
        let prefix = if level == 0 {
            String::new()
        } else {
            format!("{} ", "#".repeat(level))
        };
        let new_line = format!("{prefix}{body}");
        let col_in_body = head
            .saturating_sub(range.start + (line.len() - body.len()))
            .min(body.len());
        let cursor = range.start + prefix.len() + col_in_body;
        self.edit(range, &new_line, EditKind::Other, Selection::cursor(cursor));
    }

    /// Wrap the selection as a link and put the cursor in the URL slot.
    pub fn insert_link(&mut self) {
        let range = self.selection.range();
        let text = self.buffer.slice(range.clone());
        let link = format!("[{text}]()");
        let cursor = range.start + link.len() - 1;
        self.edit(range, &link, EditKind::Other, Selection::cursor(cursor));
    }

    pub fn undo(&mut self) -> bool {
        let Some(tx) = self.history.pop_undo() else {
            return false;
        };
        for edit in tx.edits.iter().rev() {
            self.buffer.replace(edit.new_range(), &edit.old_text);
        }
        self.selection = tx.selection_before;
        self.version += 1;
        true
    }

    pub fn redo(&mut self) -> bool {
        let Some(tx) = self.history.pop_redo() else {
            return false;
        };
        for edit in &tx.edits {
            self.buffer.replace(edit.range.clone(), &edit.new_text);
        }
        self.selection = tx.selection_after;
        self.version += 1;
        true
    }

    #[cfg(test)]
    fn insert_at_time(&mut self, text: &str, now: Instant) {
        let range = self.selection.range();
        let end = range.start + text.len();
        self.edit_at(range, text, EditKind::Typing, Selection::cursor(end), now);
    }
}

struct ListMarker {
    /// The marker as it appears on the current line, including indentation.
    text: String,
    /// The marker to start the next line with.
    next: String,
}

/// Recognize a Markdown list / task / quote marker at the start of `line`.
fn list_marker(line: &str) -> Option<ListMarker> {
    let indent_len = line.len() - line.trim_start_matches([' ', '\t']).len();
    let (indent, rest) = line.split_at(indent_len);

    if let Some(after) = rest.strip_prefix("> ") {
        let _ = after;
        return Some(ListMarker {
            text: format!("{indent}> "),
            next: format!("{indent}> "),
        });
    }

    for bullet in ["- ", "* ", "+ "] {
        if let Some(after) = rest.strip_prefix(bullet) {
            for task in ["[ ] ", "[x] ", "[X] "] {
                if after.starts_with(task) {
                    return Some(ListMarker {
                        text: format!("{indent}{bullet}{task}"),
                        next: format!("{indent}{bullet}[ ] "),
                    });
                }
            }
            return Some(ListMarker {
                text: format!("{indent}{bullet}"),
                next: format!("{indent}{bullet}"),
            });
        }
    }

    let digits = rest.chars().take_while(|c| c.is_ascii_digit()).count();
    if (1..=9).contains(&digits) {
        let delim = &rest[digits..];
        for d in [". ", ") "] {
            if delim.starts_with(d) {
                let n: u64 = rest[..digits].parse().ok()?;
                return Some(ListMarker {
                    text: format!("{indent}{n}{d}"),
                    next: format!("{indent}{}{d}", n + 1),
                });
            }
        }
    }
    None
}

#[cfg(test)]
#[path = "undo_props.rs"]
mod undo_props;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::COALESCE_WINDOW;

    fn doc(text: &str, cursor: usize) -> Document {
        let mut d = Document::from_text(text);
        d.set_selection(Selection::cursor(cursor));
        d
    }

    #[test]
    fn no_op_edit_keeps_the_caret_inside_the_text() {
        let mut d = Document::new();
        d.edit(1..1, "", EditKind::Typing, Selection::cursor(1));
        assert_eq!(d.selection(), Selection::cursor(0));
    }

    #[test]
    fn typing_coalesces_into_one_undo_step() {
        let mut d = Document::new();
        let t0 = Instant::now();
        d.insert_at_time("a", t0);
        d.insert_at_time("b", t0);
        d.insert_at_time("c", t0 + COALESCE_WINDOW * 2);
        assert_eq!(d.text(), "abc");
        d.undo();
        assert_eq!(d.text(), "ab");
        d.undo();
        assert_eq!(d.text(), "");
        d.redo();
        assert_eq!(d.text(), "ab");
        assert_eq!(d.selection(), Selection::cursor(2));
    }

    #[test]
    fn moving_cursor_breaks_coalescing() {
        let mut d = Document::new();
        let t0 = Instant::now();
        d.insert_at_time("a", t0);
        d.move_left(false);
        d.move_right(false);
        d.insert_at_time("b", t0);
        d.undo();
        assert_eq!(d.text(), "a");
    }

    #[test]
    fn dirty_tracking() {
        let mut d = Document::new();
        assert!(!d.is_dirty());
        d.insert("x");
        assert!(d.is_dirty());
    }

    #[test]
    fn newline_continues_bullets_and_numbers() {
        let mut d = doc("- one", 5);
        d.newline();
        assert_eq!(d.text(), "- one\n- ");

        let mut d = doc("  9. nine", 9);
        d.newline();
        assert_eq!(d.text(), "  9. nine\n  10. ");

        let mut d = doc("- [x] done", 10);
        d.newline();
        assert_eq!(d.text(), "- [x] done\n- [ ] ");

        let mut d = doc("> quote", 7);
        d.newline();
        assert_eq!(d.text(), "> quote\n> ");
    }

    #[test]
    fn newline_on_empty_item_ends_list() {
        let mut d = doc("- one\n- ", 8);
        d.newline();
        assert_eq!(d.text(), "- one\n");
        assert_eq!(d.selection(), Selection::cursor(6));
    }

    #[test]
    fn toggle_bold_round_trips() {
        let mut d = Document::from_text("make bold");
        d.set_selection(Selection { anchor: 5, head: 9 });
        d.toggle_wrap("**");
        assert_eq!(d.text(), "make **bold**");
        assert_eq!(d.selected_text(), "bold");
        d.toggle_wrap("**");
        assert_eq!(d.text(), "make bold");
        assert_eq!(d.selected_text(), "bold");
    }

    #[test]
    fn toggle_wrap_empty_selection_places_cursor_inside() {
        let mut d = doc("", 0);
        d.toggle_wrap("`");
        assert_eq!(d.text(), "``");
        assert_eq!(d.selection(), Selection::cursor(1));
    }

    #[test]
    fn headings_set_change_and_toggle() {
        let mut d = doc("Title", 2);
        d.set_heading(2);
        assert_eq!(d.text(), "## Title");
        assert_eq!(d.selection(), Selection::cursor(5));
        d.set_heading(1);
        assert_eq!(d.text(), "# Title");
        d.set_heading(1);
        assert_eq!(d.text(), "Title");
    }

    #[test]
    fn indent_and_outdent_lines() {
        let mut d = Document::from_text("- a\n- b");
        d.select_all();
        d.indent(false);
        assert_eq!(d.text(), "  - a\n  - b");
        d.indent(true);
        assert_eq!(d.text(), "- a\n- b");
    }

    #[test]
    fn tab_indents_list_items_but_inserts_spaces_in_prose() {
        let mut d = doc("- item", 6);
        d.tab();
        assert_eq!(d.text(), "  - item");
        assert_eq!(d.selection(), Selection::cursor(8));

        let mut d = doc("prose", 5);
        d.tab();
        assert_eq!(d.text(), "prose    ");
    }

    #[test]
    fn insert_link_puts_cursor_in_url() {
        let mut d = Document::from_text("tern");
        d.select_all();
        d.insert_link();
        assert_eq!(d.text(), "[tern]()");
        assert_eq!(d.selection(), Selection::cursor(7));
    }

    /// A fresh directory holding `note.md` with `text`.
    fn scratch(test: &str, text: &str) -> (PathBuf, PathBuf) {
        let dir = std::env::temp_dir().join(format!("tern-{test}-{}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        fs::write(&path, text).unwrap();
        (dir, path)
    }

    fn append(d: &mut Document, text: &str) {
        d.move_doc_end(false);
        d.insert(text);
    }

    #[test]
    fn save_refuses_to_overwrite_a_file_changed_on_disk() {
        let (dir, path) = scratch("changed-on-disk", "original\n");
        let mut d = Document::open(&path).unwrap();
        fs::write(&path, "original\nadded elsewhere\n").unwrap();
        append(&mut d, "my edit\n");

        assert!(matches!(d.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "original\nadded elsewhere\n"
        );
        assert_eq!(fs::read_dir(&dir).unwrap().count(), 1, "no temp file left");
        assert!(d.is_dirty());

        d.save_force().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "original\nmy edit\n");
        assert!(!d.is_dirty());
        append(&mut d, "next\n");
        d.save().unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "original\nmy edit\nnext\n"
        );
        fs::remove_dir_all(dir).ok();
    }

    #[cfg(unix)]
    #[test]
    fn save_notices_a_same_size_file_swapped_in_by_rename() {
        let (dir, path) = scratch("swapped-on-disk", "one\n");
        let mut d = Document::open(&path).unwrap();
        let opened = fs::metadata(&path).unwrap().modified().unwrap();
        let other = dir.join("other.md");
        fs::write(&other, "two\n").unwrap();
        let file = fs::File::options().write(true).open(&other).unwrap();
        file.set_modified(opened).unwrap();
        drop(file);
        fs::rename(&other, &path).unwrap();
        append(&mut d, "mine\n");

        assert!(matches!(d.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "two\n");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn save_notices_a_same_size_write_in_place() {
        let (dir, path) = scratch("rewritten-in-place", "teh cat\n");
        let mut d = Document::open(&path).unwrap();
        let opened = fs::metadata(&path).unwrap().modified().unwrap();
        let mut file = fs::File::options().write(true).open(&path).unwrap();
        file.write_all(b"the").unwrap();
        // A write one second later, without depending on the clock's resolution.
        file.set_modified(opened + std::time::Duration::from_secs(1))
            .unwrap();
        drop(file);
        append(&mut d, "mine\n");

        assert!(matches!(d.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "the cat\n");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn saving_twice_without_outside_changes_succeeds() {
        let (dir, path) = scratch("save-twice", "a\n");
        let mut d = Document::open(&path).unwrap();
        append(&mut d, "b\n");
        d.save().unwrap();
        append(&mut d, "c\n");
        d.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nb\nc\n");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn save_as_replaces_an_existing_file_then_saves_normally() {
        let (dir, path) = scratch("save-as-existing", "old\n");
        let other = dir.join("other.md");
        fs::write(&other, "someone else's file\n").unwrap();
        let mut d = Document::open(&path).unwrap();
        d.save_as(&other).unwrap();
        append(&mut d, "more\n");
        d.save().unwrap();
        assert_eq!(fs::read_to_string(&other).unwrap(), "old\nmore\n");
        fs::remove_dir_all(dir).ok();
    }

    #[test]
    fn save_is_atomic_and_clears_dirty() {
        let dir = std::env::temp_dir().join(format!("tern-test-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        let mut d = Document::from_text("hello");
        d.save_as(&path).unwrap();
        assert!(!d.is_dirty());
        assert_eq!(fs::read_to_string(&path).unwrap(), "hello");
        let reopened = Document::open(&path).unwrap();
        assert_eq!(reopened.text(), "hello");
        assert_eq!(reopened.title(), "note.md");
        fs::remove_dir_all(dir).ok();
    }
}
