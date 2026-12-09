//! A Markdown document: buffer + selection + history + file binding.
//!
//! Everything here is UI-agnostic so editing behavior can be unit tested
//! without a window. Visual motions (up/down across wrapped lines, page
//! up/down) live in the UI layer because they depend on layout.

use std::fs;
use std::io::{self, Write as _};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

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
pub(crate) struct DiskStamp {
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

    pub(crate) fn read(path: &Path) -> io::Result<Self> {
        fs::metadata(path).map(|meta| Self::of(&meta))
    }

    /// Whether `now` is still the file this stamp describes after Tern
    /// restarted, perhaps with the machine. The device number is left out
    /// because it can change when volumes mount in another order.
    pub(crate) fn unchanged_since_restart(&self, now: &Self) -> bool {
        Self {
            #[cfg(unix)]
            dev: now.dev,
            ..*self
        } == *now
    }

    /// "<mtime_ns>:<len>:<dev>:<ino>", or `None` when the modification time
    /// can't be stored exactly.
    pub(crate) fn encode(&self) -> Option<String> {
        let modified = self.modified?.duration_since(UNIX_EPOCH).ok()?.as_nanos();
        #[cfg(unix)]
        return Some(format!("{modified}:{}:{}:{}", self.len, self.dev, self.ino));
        #[cfg(not(unix))]
        Some(format!("{modified}:{}", self.len))
    }

    pub(crate) fn decode(field: &str) -> Option<Self> {
        let mut parts = field.split(':');
        let modified: u128 = parts.next()?.parse().ok()?;
        let secs = u64::try_from(modified / 1_000_000_000).ok()?;
        let modified =
            UNIX_EPOCH.checked_add(Duration::new(secs, (modified % 1_000_000_000) as u32))?;
        let stamp = Self {
            len: parts.next()?.parse().ok()?,
            modified: Some(modified),
            #[cfg(unix)]
            dev: parts.next()?.parse().ok()?,
            #[cfg(unix)]
            ino: parts.next()?.parse().ok()?,
        };
        parts.next().is_none().then_some(stamp)
    }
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
    /// For a document recovered as an unbound "(recovered)" copy, for any
    /// `CopyReason`: the file it came from. It names the window and seeds
    /// Save As; ⌘S never writes it.
    recovered_from: Option<PathBuf>,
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

    /// Unsaved text found in a recovery snapshot, bound to `path` (or an
    /// unbound copy of `recovered_from`) but not read from it: dirty until
    /// saved, and the file is untouched until then. `disk` is the base a save
    /// checks the file against, as if this document had opened it.
    pub(crate) fn recovered(
        path: Option<PathBuf>,
        recovered_from: Option<PathBuf>,
        disk: Option<DiskStamp>,
        text: &str,
    ) -> Self {
        Self {
            path,
            recovered_from,
            disk,
            version: 1,
            ..Self::from_text(text)
        }
    }

    /// Write the document to its path without changing which file that path
    /// names: symlinks are followed, hard links stay shared, and the file
    /// keeps its permissions and group. On macOS it also keeps its extended
    /// attributes, hidden and nodump flags, creation date, and on local
    /// volumes its ACL. Refuses when another app changed the file since it
    /// was opened or last saved; [`Self::save_force`] overwrites.
    pub fn save(&mut self) -> Result<(), SaveError> {
        let path = self.require_path()?;
        write_file(&path, &self.buffer, Existing::Keep, &mut self.disk, true)?;
        self.saved_version = self.version;
        Ok(())
    }

    /// `save` without the outside-change check.
    pub fn save_force(&mut self) -> io::Result<()> {
        let path = self.require_path()?;
        write_unchecked(&path, &self.buffer, Existing::Keep, &mut self.disk)?;
        self.saved_version = self.version;
        Ok(())
    }

    fn require_path(&self) -> io::Result<PathBuf> {
        self.path
            .clone()
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "document has no path"))
    }

    /// Like `save`, except that a different file already at `path` is
    /// replaced by a new file, as Save As does in other Mac apps: its hard
    /// links keep the old text, and none of its metadata carries over. The
    /// document moves to `path` only once the write succeeds. There is no
    /// outside-change check, because the save panel already asked before
    /// replacing a file there.
    pub fn save_as(&mut self, path: impl Into<PathBuf>) -> io::Result<()> {
        let path = path.into();
        let existing = match &self.path {
            Some(current) if same_file(current, &path) => Existing::Keep,
            _ => Existing::Replace,
        };
        write_unchecked(&path, &self.buffer, existing, &mut self.disk)?;
        self.path = Some(path);
        self.recovered_from = None;
        self.saved_version = self.version;
        Ok(())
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

    /// The file as this document last read or wrote it.
    pub(crate) fn disk(&self) -> Option<DiskStamp> {
        self.disk
    }

    pub fn recovered_from(&self) -> Option<&Path> {
        self.recovered_from.as_deref()
    }

    pub fn version(&self) -> u64 {
        self.version
    }

    pub fn is_dirty(&self) -> bool {
        self.version != self.saved_version
    }

    pub fn title(&self) -> String {
        let name = |path: &Path| path.file_name().map(|n| n.to_string_lossy().into_owned());
        match (self.path(), self.recovered_from()) {
            (Some(path), _) => name(path),
            (None, Some(from)) => name(from).map(|name| format!("{name} (recovered)")),
            (None, None) => None,
        }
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

/// What a save does with a file that already exists at its target.
#[derive(Clone, Copy)]
enum Existing {
    /// Write the new text into it and keep its links and metadata.
    Keep,
    /// Replace it with a new file.
    Replace,
}

/// Whether `a` and `b` name one file, through symlinks, `..`, firmlinks or
/// hard links. Equal resolved paths count even when the file's metadata
/// cannot be read, so that file is never replaced.
fn same_file(a: &Path, b: &Path) -> bool {
    let (Ok(a), Ok(b)) = (resolve_symlinks(a), resolve_symlinks(b)) else {
        return false;
    };
    a == b || same_inode(&a, &b)
}

#[cfg(unix)]
fn same_inode(a: &Path, b: &Path) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    matches!(
        (fs::metadata(a), fs::metadata(b)),
        (Ok(a), Ok(b)) if (a.dev(), a.ino()) == (b.dev(), b.ino())
    )
}

#[cfg(not(unix))]
fn same_inode(_: &Path, _: &Path) -> bool {
    false
}

/// Writes the buffer to the file `path` names. A file with one link gets a
/// complete temp file renamed over it, so a crash leaves either the old or the
/// new text. A rename would detach a file with other hard links, so that file
/// is overwritten in place after a complete copy of the new text is written
/// beside it. If the overwrite fails, the copy stays and the error names it.
///
/// With `check`, the write stops with [`SaveError::ChangedOnDisk`] when the
/// file no longer matches `disk`, checked just before the file is replaced or
/// overwritten. Each write to the file updates `disk` from the open handle,
/// since a stat of the path could see another app's later write. The stamp is
/// taken last because FAT32 and exFAT give an empty file a new inode number
/// when it is renamed or its hidden flag is set.
fn write_file(
    path: &Path,
    buffer: &Buffer,
    existing: Existing,
    disk: &mut Option<DiskStamp>,
    check: bool,
) -> Result<(), SaveError> {
    let expected = disk.filter(|_| check);
    let target = resolve_symlinks(path)?;
    let original = match existing {
        Existing::Replace => None,
        Existing::Keep => match fs::metadata(&target) {
            Ok(meta) => Some(meta),
            Err(err) if err.kind() == io::ErrorKind::NotFound => None,
            Err(err) => return Err(err.into()),
        },
    };
    let mut temp = TempFile::create_beside(&target, original.is_some())?;
    #[cfg(target_os = "macos")]
    let inherited_acl = macos::take_acl(&temp.file, &temp.path);
    write_text(&mut temp.file, buffer)?;
    let Some(meta) = &original else {
        temp.file.sync_all()?;
        temp.rename_to(&target)?;
        #[cfg(target_os = "macos")]
        macos::set_acl(inherited_acl, &temp.file, &target);
        *disk = temp.file.metadata().ok().map(|meta| DiskStamp::of(&meta));
        return Ok(());
    };
    if has_other_hard_links(meta) {
        temp.file.sync_all()?;
        ensure_unchanged(&target, expected)?;
        return Ok(overwrite_in_place(&target, buffer, temp, disk)?);
    }
    #[cfg(target_os = "macos")]
    let acl = macos::copy_attributes(meta, &temp.file, &target);
    // After the attributes, because a read-only mode blocks writing xattrs.
    copy_group_and_mode(meta, &temp.file, &target);
    temp.file.sync_all()?;
    ensure_unchanged(&target, expected)?;
    temp.rename_to(&target)?;
    #[cfg(target_os = "macos")]
    macos::copy_flags_and_acl(meta, acl, &temp.file, &target);
    *disk = temp.file.metadata().ok().map(|meta| DiskStamp::of(&meta));
    Ok(())
}

/// `write_file` for saves that overwrite whatever is on disk.
fn write_unchecked(
    path: &Path,
    buffer: &Buffer,
    existing: Existing,
    disk: &mut Option<DiskStamp>,
) -> io::Result<()> {
    write_file(path, buffer, existing, disk, false).map_err(|err| match err {
        SaveError::Io(err) => err,
        SaveError::ChangedOnDisk => unreachable!("nothing to compare without a stamp"),
    })
}

/// A file that is gone counts as unchanged, so the save writes it again.
fn ensure_unchanged(target: &Path, expected: Option<DiskStamp>) -> Result<(), SaveError> {
    if expected.is_some_and(|then| DiskStamp::read(target).is_ok_and(|now| now != then)) {
        return Err(SaveError::ChangedOnDisk);
    }
    Ok(())
}

/// Follows symlinks to the file a save writes, even when the last link
/// dangles, so the save creates the link's target instead of replacing the link.
fn resolve_symlinks(path: &Path) -> io::Result<PathBuf> {
    const MAX_SYMLINKS: usize = 32;
    if let Ok(target) = fs::canonicalize(path) {
        return Ok(target);
    }
    let mut target = path.to_path_buf();
    for _ in 0..MAX_SYMLINKS {
        if !fs::symlink_metadata(&target).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Ok(target);
        }
        let next = fs::read_link(&target)?;
        target = match target.parent() {
            Some(dir) => dir.join(next),
            None => next,
        };
    }
    Err(io::Error::other("too many levels of symbolic links"))
}

fn overwrite_in_place(
    target: &Path,
    buffer: &Buffer,
    copy: TempFile,
    disk: &mut Option<DiskStamp>,
) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().write(true).open(target)?;
    let result = (|| {
        #[cfg(test)]
        tests::in_place_fail_point(tests::InPlaceStage::BeforeWrite)?;
        write_text(&mut file, buffer)?;
        #[cfg(test)]
        tests::in_place_fail_point(tests::InPlaceStage::AfterWrite)?;
        file.set_len(buffer.len() as u64)?;
        #[cfg(target_os = "macos")]
        macos::mark_utf8(&file, target);
        file.sync_all()
    })();
    // The inode stays the same, so only the new size and mtime tell this
    // write apart from another app's. A failed write may have changed the
    // file too, and the retry must not take that for another app's write.
    if let Ok(meta) = file.metadata() {
        *disk = Some(DiskStamp::of(&meta));
    }
    match result {
        Ok(()) => Ok(()),
        Err(err) => {
            let copy = copy.keep();
            let message = format!("{err}. The new text is saved in {}", copy.display());
            Err(io::Error::new(err.kind(), message))
        }
    }
}

fn write_text(file: &mut fs::File, buffer: &Buffer) -> io::Result<()> {
    for chunk in buffer.rope().chunks() {
        file.write_all(chunk.as_bytes())?;
    }
    Ok(())
}

/// A new file beside a save target, removed on drop unless renamed or kept.
struct TempFile {
    path: PathBuf,
    file: fs::File,
    remove_on_drop: bool,
}

impl TempFile {
    /// A private temp file starts readable only by its owner, so the text is
    /// never exposed before the original's group and mode are copied.
    fn create_beside(target: &Path, private: bool) -> io::Result<Self> {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let dir = target.parent().filter(|p| !p.as_os_str().is_empty());
        let dir = dir.unwrap_or(Path::new("."));
        // 48 characters leave room for the suffix within the 255-byte name limit.
        let name: String = target
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .chars()
            .take(48)
            .collect();
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        if private {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        #[cfg(not(unix))]
        let _ = private;
        const MAX_ATTEMPTS: usize = 1000;
        for _ in 0..MAX_ATTEMPTS {
            let n = NEXT.fetch_add(1, Ordering::Relaxed);
            let path = dir.join(format!(".{name}.{}-{n}.tern-tmp", std::process::id()));
            match options.open(&path) {
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                result => {
                    return result.map(|file| Self {
                        path,
                        file,
                        remove_on_drop: true,
                    });
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "{MAX_ATTEMPTS} temp file names in {} were taken",
                dir.display()
            ),
        ))
    }

    fn rename_to(&mut self, target: &Path) -> io::Result<()> {
        fs::rename(&self.path, target)?;
        self.remove_on_drop = false;
        Ok(())
    }

    fn keep(mut self) -> PathBuf {
        self.remove_on_drop = false;
        self.path.clone()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        if !self.remove_on_drop {
            return;
        }
        let Err(err) = fs::remove_file(&self.path) else {
            return;
        };
        eprintln!("tern: could not remove {}: {err}", self.path.display());
        // A folder that denies deleting files keeps the temp file, so at
        // least the text must not pile up there. Any other error may mean the
        // path no longer names this file.
        if err.kind() == io::ErrorKind::PermissionDenied
            && let Err(err) = self.file.set_len(0)
        {
            eprintln!("tern: could not empty {}: {err}", self.path.display());
        }
    }
}

fn warn_not_kept(what: &str, target: &Path, err: &io::Error) {
    eprintln!(
        "tern: could not keep the {what} of {}: {err}",
        target.display()
    );
}

#[cfg(unix)]
fn has_other_hard_links(meta: &fs::Metadata) -> bool {
    use std::os::unix::fs::MetadataExt as _;
    meta.nlink() > 1
}

#[cfg(not(unix))]
fn has_other_hard_links(_meta: &fs::Metadata) -> bool {
    false
}

#[cfg(unix)]
fn copy_group_and_mode(meta: &fs::Metadata, file: &fs::File, target: &Path) {
    use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
    let mut mode = meta.permissions().mode() & 0o7777;
    let same_group = file.metadata().is_ok_and(|new| new.gid() == meta.gid());
    if !same_group && let Err(err) = std::os::unix::fs::fchown(file, None, Some(meta.gid())) {
        warn_not_kept("group", target, &err);
        // The new file belongs to a different group, which must not inherit the old group's access.
        mode &= !0o070;
    }
    if let Err(err) = file.set_permissions(fs::Permissions::from_mode(mode)) {
        warn_not_kept("permissions", target, &err);
    }
}

#[cfg(not(unix))]
fn copy_group_and_mode(meta: &fs::Metadata, file: &fs::File, target: &Path) {
    if let Err(err) = file.set_permissions(meta.permissions()) {
        warn_not_kept("permissions", target, &err);
    }
}

#[cfg(target_os = "macos")]
mod macos {
    use std::ffi::{c_int, c_void};
    use std::fs;
    use std::io;
    use std::os::fd::AsRawFd as _;
    use std::os::macos::fs::{FileTimesExt as _, MetadataExt as _};
    use std::path::Path;

    use super::warn_not_kept;

    /// Hidden hides the file in Finder and nodump keeps it out of backups.
    /// Immutable and append-only are left out because they would block the
    /// next save.
    const KEPT_FLAGS: u32 = libc::UF_HIDDEN | libc::UF_NODUMP;

    // The libc crate does not declare the ACL functions.
    unsafe extern "C" {
        fn acl_init(count: c_int) -> *mut c_void;
        fn acl_get_fd(fd: c_int) -> *mut c_void;
        fn acl_set_fd(fd: c_int, acl: *mut c_void) -> c_int;
        fn acl_free(acl: *mut c_void) -> c_int;
    }

    /// The `statfs` flags of the volume that holds `file`.
    pub(super) fn volume_flags(file: &fs::File) -> io::Result<u32> {
        let mut volume = std::mem::MaybeUninit::<libc::statfs>::uninit();
        if unsafe { libc::fstatfs(file.as_raw_fd(), volume.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let flags = unsafe { volume.assume_init() }.f_flags;
        #[cfg(test)]
        let flags = super::tests::volume_flags_override(flags);
        Ok(flags)
    }

    /// Saves rewrite ACLs only on local volumes. On a network volume, smbfs
    /// can map an empty ACL to an empty DACL, which Windows reads as deny-all.
    pub(super) fn manages_acls(volume_flags: u32) -> bool {
        volume_flags & libc::MNT_LOCAL as u32 != 0
    }

    /// A file's ACL, entries marked inherited included.
    pub(super) struct Acl(*mut c_void);

    impl Acl {
        /// `None` when the file has no ACL or sits on a volume where saves
        /// leave ACLs alone.
        fn read_if_managed(file: &fs::File) -> io::Result<Option<Self>> {
            if !manages_acls(volume_flags(file)?) {
                return Ok(None);
            }
            let acl = unsafe { acl_get_fd(file.as_raw_fd()) };
            if !acl.is_null() {
                return Ok(Some(Self(acl)));
            }
            let err = io::Error::last_os_error();
            match err.raw_os_error() {
                Some(libc::ENOENT) => Ok(None),
                _ => Err(err),
            }
        }

        fn empty() -> io::Result<Self> {
            let acl = unsafe { acl_init(0) };
            if acl.is_null() {
                return Err(io::Error::last_os_error());
            }
            Ok(Self(acl))
        }

        fn write_to(&self, file: &fs::File) -> io::Result<()> {
            if unsafe { acl_set_fd(file.as_raw_fd(), self.0) } != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }
    }

    impl Drop for Acl {
        fn drop(&mut self) {
            unsafe { acl_free(self.0) };
        }
    }

    /// Removes the ACL a new file inherited from its folder and returns it.
    /// An inherited deny-delete entry would stop the save from renaming the
    /// temp file, and a failed save from removing it.
    pub(super) fn take_acl(file: &fs::File, path: &Path) -> Option<Acl> {
        let inherited = Acl::read_if_managed(file)
            .inspect_err(|err| {
                eprintln!("tern: could not read the ACL of {}: {err}", path.display());
            })
            .ok()
            .flatten()?;
        if let Err(err) = Acl::empty().and_then(|empty| empty.write_to(file)) {
            eprintln!("tern: could not clear the ACL of {}: {err}", path.display());
        }
        Some(inherited)
    }

    pub(super) fn set_acl(acl: Option<Acl>, file: &fs::File, target: &Path) {
        if let Some(acl) = acl
            && let Err(err) = acl.write_to(file)
        {
            warn_not_kept("ACL", target, &err);
        }
    }

    /// Copies the creation date and the extended attributes (Finder tags
    /// among them), and returns the original's ACL. Not `COPYFILE_METADATA`:
    /// it also copies the old mtime. Not `COPYFILE_ACL`: it drops the entries
    /// the original inherited from its folder.
    pub(super) fn copy_attributes(
        meta: &fs::Metadata,
        file: &fs::File,
        target: &Path,
    ) -> Option<Acl> {
        if let Ok(created) = meta.created()
            && let Err(err) = file.set_times(fs::FileTimes::new().set_created(created))
        {
            warn_not_kept("creation date", target, &err);
        }
        let source = fs::File::open(target)
            .inspect_err(|err| warn_not_kept("extended attributes and ACL", target, err))
            .ok()?;
        let rc = unsafe {
            libc::fcopyfile(
                source.as_raw_fd(),
                file.as_raw_fd(),
                std::ptr::null_mut(),
                libc::COPYFILE_XATTR,
            )
        };
        if rc != 0 {
            warn_not_kept("extended attributes", target, &io::Error::last_os_error());
        }
        mark_utf8(file, target);
        Acl::read_if_managed(&source)
            .inspect_err(|err| warn_not_kept("ACL", target, err))
            .ok()
            .flatten()
    }

    /// Runs after the rename. exFAT and FAT32 drop the hidden flag on rename,
    /// and a deny-delete entry in the ACL would block the rename.
    pub(super) fn copy_flags_and_acl(
        meta: &fs::Metadata,
        acl: Option<Acl>,
        file: &fs::File,
        target: &Path,
    ) {
        let flags = meta.st_flags() & KEPT_FLAGS;
        if flags != 0
            && let Err(err) = add_flags(file, flags)
        {
            warn_not_kept("flags", target, &err);
        }
        set_acl(acl, file, target);
    }

    /// Keeps the flags the file already has: the rename gives it the
    /// original's tracked flag, which holds its document ID.
    fn add_flags(file: &fs::File, flags: u32) -> io::Result<()> {
        let current = file.metadata()?.st_flags();
        if unsafe { libc::fchflags(file.as_raw_fd(), current | flags) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    /// A `com.apple.TextEncoding` tag describes the old bytes, and saves
    /// always write UTF-8.
    pub(super) fn mark_utf8(file: &fs::File, target: &Path) {
        const UTF8: &[u8] = b"utf-8;134217984";
        let rc = unsafe {
            libc::fsetxattr(
                file.as_raw_fd(),
                c"com.apple.TextEncoding".as_ptr(),
                UTF8.as_ptr().cast(),
                UTF8.len(),
                0,
                libc::XATTR_REPLACE,
            )
        };
        let err = io::Error::last_os_error();
        if rc != 0 && err.raw_os_error() != Some(libc::ENOATTR) {
            eprintln!(
                "tern: could not update the text encoding of {}: {err}",
                target.display()
            );
        }
    }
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
    fn scratch(test: &str, text: &str) -> (ScratchDir, PathBuf) {
        let dir = scratch_dir(test);
        let path = dir.join("note.md");
        fs::write(&path, text).unwrap();
        (dir, path)
    }

    fn io_error(err: SaveError) -> io::Error {
        match err {
            SaveError::Io(err) => err,
            SaveError::ChangedOnDisk => panic!("expected an I/O error, not a conflict"),
        }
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
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 1, "no temp file left");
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
    }

    #[test]
    fn save_notices_a_same_size_write_in_place() {
        let (_dir, path) = scratch("rewritten-in-place", "teh cat\n");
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
    }

    #[test]
    fn saving_twice_without_outside_changes_succeeds() {
        let (_dir, path) = scratch("save-twice", "a\n");
        let mut d = Document::open(&path).unwrap();
        append(&mut d, "b\n");
        d.save().unwrap();
        append(&mut d, "c\n");
        d.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "a\nb\nc\n");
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
    }

    #[test]
    fn save_as_to_a_new_file_then_saves_normally() {
        let (dir, path) = scratch("save-as-new", "old\n");
        let other = dir.join("other.md");
        let mut d = Document::open(&path).unwrap();
        d.save_as(&other).unwrap();
        append(&mut d, "more\n");
        d.save().unwrap();
        assert_eq!(fs::read_to_string(&other).unwrap(), "old\nmore\n");
    }

    #[test]
    fn save_notices_an_outside_change_after_save_as_to_a_new_file() {
        let (dir, path) = scratch("save-as-new-changed", "old\n");
        let other = dir.join("other.md");
        let mut d = Document::open(&path).unwrap();
        d.save_as(&other).unwrap();
        fs::write(&other, "old\nadded elsewhere\n").unwrap();
        append(&mut d, "more\n");

        assert!(matches!(d.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(
            fs::read_to_string(&other).unwrap(),
            "old\nadded elsewhere\n"
        );
    }

    #[test]
    fn save_notices_a_write_in_place_that_keeps_the_modified_time() {
        let (_dir, path) = scratch("resized-in-place", "one\n");
        let mut d = Document::open(&path).unwrap();
        let opened = fs::metadata(&path).unwrap().modified().unwrap();
        let mut file = fs::File::options().append(true).open(&path).unwrap();
        file.write_all(b"two\n").unwrap();
        file.set_modified(opened).unwrap();
        drop(file);
        append(&mut d, "mine\n");

        assert!(matches!(d.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(fs::read_to_string(&path).unwrap(), "one\ntwo\n");
    }

    #[cfg(unix)]
    #[test]
    fn save_through_a_symlink_notices_an_outside_change_to_the_target() {
        let (dir, target) = scratch("symlink-changed", "a\n");
        let link = dir.join("link.md");
        std::os::unix::fs::symlink("note.md", &link).unwrap();
        let mut d = Document::open(&link).unwrap();
        append(&mut d, "b\n");
        d.save().unwrap();
        fs::write(&target, "a\nb\nadded elsewhere\n").unwrap();
        append(&mut d, "c\n");

        assert!(matches!(d.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(
            fs::read_to_string(&target).unwrap(),
            "a\nb\nadded elsewhere\n"
        );
        assert!(fs::symlink_metadata(&link).unwrap().is_symlink());
    }

    #[cfg(unix)]
    #[test]
    fn saving_a_hard_linked_file_twice_succeeds() {
        let (dir, a) = scratch("hardlink-save-twice", "a\n");
        let b = dir.join("b.md");
        fs::hard_link(&a, &b).unwrap();
        let mut d = Document::open(&a).unwrap();
        append(&mut d, "b\n");
        d.save().unwrap();
        append(&mut d, "c\n");
        d.save().unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "a\nb\nc\n");
    }

    #[cfg(unix)]
    #[test]
    fn save_notices_an_outside_change_made_through_another_hard_link() {
        let (dir, a) = scratch("hardlink-changed", "a\n");
        let b = dir.join("b.md");
        fs::hard_link(&a, &b).unwrap();
        let mut d = Document::open(&a).unwrap();
        append(&mut d, "b\n");
        d.save().unwrap();
        fs::write(&b, "a\nb\nadded elsewhere\n").unwrap();
        append(&mut d, "c\n");

        assert!(matches!(d.save(), Err(SaveError::ChangedOnDisk)));
        assert_eq!(fs::read_to_string(&a).unwrap(), "a\nb\nadded elsewhere\n");
        assert_eq!(fs::read_dir(&*dir).unwrap().count(), 2, "no temp file left");
        d.save_force().unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "a\nb\nc\n");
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

    /// A fresh folder under the temp dir, removed on drop even if the test fails.
    struct ScratchDir(PathBuf);

    impl std::ops::Deref for ScratchDir {
        type Target = Path;
        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            fs::remove_dir_all(&self.0).ok();
        }
    }

    fn scratch_dir(name: &str) -> ScratchDir {
        let dir = std::env::temp_dir().join(format!("tern-test-{}-{name}", std::process::id()));
        fs::remove_dir_all(&dir).ok();
        fs::create_dir_all(&dir).unwrap();
        ScratchDir(dir)
    }

    fn open_append(path: &Path, extra: &str) -> Document {
        let mut d = Document::open(path).unwrap();
        d.set_selection(Selection::cursor(d.buffer().len()));
        d.insert(extra);
        d
    }

    fn open_append_save(path: &Path, extra: &str) {
        open_append(path, extra).save().unwrap();
    }

    fn dir_entries(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        names
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    pub(super) enum InPlaceStage {
        BeforeWrite,
        AfterWrite,
    }

    thread_local! {
        static FAIL_IN_PLACE_AT: std::cell::Cell<Option<InPlaceStage>> =
            const { std::cell::Cell::new(None) };
    }

    /// Makes the next in-place overwrite on this thread fail at `stage` as if
    /// the disk filled up.
    pub(super) fn in_place_fail_point(stage: InPlaceStage) -> io::Result<()> {
        if FAIL_IN_PLACE_AT.get() == Some(stage) {
            FAIL_IN_PLACE_AT.set(None);
            Err(io::ErrorKind::StorageFull.into())
        } else {
            Ok(())
        }
    }

    #[cfg(target_os = "macos")]
    thread_local! {
        static ON_NETWORK_VOLUME: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    /// Makes every volume look like a network volume to saves on this thread
    /// while `ON_NETWORK_VOLUME` is set.
    #[cfg(target_os = "macos")]
    pub(super) fn volume_flags_override(flags: u32) -> u32 {
        if ON_NETWORK_VOLUME.get() {
            flags & !(libc::MNT_LOCAL as u32)
        } else {
            flags
        }
    }

    #[cfg(target_os = "macos")]
    fn set_flags(path: &Path, flags: u32) {
        let rc = unsafe { libc::chflags(c_path(path).as_ptr(), flags) };
        assert_eq!(rc, 0, "chflags failed: {}", io::Error::last_os_error());
    }

    #[cfg(target_os = "macos")]
    fn c_path(path: &Path) -> std::ffi::CString {
        use std::os::unix::ffi::OsStrExt as _;
        std::ffi::CString::new(path.as_os_str().as_bytes()).unwrap()
    }

    #[cfg(target_os = "macos")]
    fn set_xattr(path: &Path, name: &std::ffi::CStr, value: &[u8]) {
        let rc = unsafe {
            libc::setxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                value.as_ptr().cast(),
                value.len(),
                0,
                0,
            )
        };
        assert_eq!(rc, 0, "setxattr failed: {}", io::Error::last_os_error());
    }

    #[cfg(target_os = "macos")]
    fn xattr(path: &Path, name: &std::ffi::CStr) -> Option<Vec<u8>> {
        let mut buf = [0u8; 64];
        let len = unsafe {
            libc::getxattr(
                c_path(path).as_ptr(),
                name.as_ptr(),
                buf.as_mut_ptr().cast(),
                buf.len(),
                0,
                0,
            )
        };
        let len = usize::try_from(len).ok()?;
        Some(buf[..len].to_vec())
    }

    /// The ID that Finder and apps use to find a file again after it moves.
    #[cfg(target_os = "macos")]
    fn document_id(path: &Path) -> u32 {
        let mut attrs: libc::attrlist = unsafe { std::mem::zeroed() };
        attrs.bitmapcount = libc::ATTR_BIT_MAP_COUNT;
        attrs.commonattr = libc::ATTR_CMN_DOCUMENT_ID;
        // The length of the returned data, then the ID.
        let mut buf = [0u32; 2];
        let rc = unsafe {
            libc::getattrlist(
                c_path(path).as_ptr(),
                (&raw mut attrs).cast(),
                buf.as_mut_ptr().cast(),
                std::mem::size_of_val(&buf),
                libc::FSOPT_ATTR_CMN_EXTENDED,
            )
        };
        assert_eq!(rc, 0, "getattrlist failed: {}", io::Error::last_os_error());
        buf[1]
    }

    #[cfg(unix)]
    fn user_groups() -> Vec<libc::gid_t> {
        let count = unsafe { libc::getgroups(0, std::ptr::null_mut()) };
        let mut groups = vec![0; usize::try_from(count).unwrap()];
        unsafe { libc::getgroups(count, groups.as_mut_ptr()) };
        groups.push(unsafe { libc::getegid() });
        groups
    }

    #[cfg(target_os = "macos")]
    fn chmod(args: &[&str], path: &Path) {
        let status = crate::spawning(|| {
            std::process::Command::new("/bin/chmod")
                .args(args)
                .arg(path)
                .status()
        })
        .unwrap();
        assert!(status.success(), "chmod {args:?} failed");
    }

    #[cfg(unix)]
    #[test]
    fn save_through_symlink_updates_the_target_and_keeps_the_link() {
        let dir = scratch_dir("symlink");
        fs::create_dir(dir.join("real")).unwrap();
        let target = dir.join("real/target.md");
        fs::write(&target, "target").unwrap();
        let link = dir.join("link.md");
        std::os::unix::fs::symlink("real/target.md", &link).unwrap();

        open_append_save(&link, " edited");

        assert!(
            fs::symlink_metadata(&link)
                .unwrap()
                .file_type()
                .is_symlink()
        );
        assert_eq!(fs::read_to_string(&target).unwrap(), "target edited");
        assert_eq!(fs::read_to_string(&link).unwrap(), "target edited");
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_hard_links_shared() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = scratch_dir("hardlink");
        let a = dir.join("a.md");
        let b = dir.join("b.md");
        fs::write(&a, "shared").unwrap();
        fs::hard_link(&a, &b).unwrap();

        open_append_save(&a, " via a");

        assert_eq!(fs::read_to_string(&a).unwrap(), "shared via a");
        assert_eq!(fs::read_to_string(&b).unwrap(), "shared via a");
        assert_eq!(fs::metadata(&a).unwrap().nlink(), 2);
        assert_eq!(dir_entries(&dir), ["a.md", "b.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn hard_linked_save_of_shorter_text_leaves_none_of_the_old_bytes() {
        let dir = scratch_dir("hardlink-shrink");
        let a = dir.join("a.md");
        let b = dir.join("b.md");
        fs::write(&a, "a long line of old text that is longer").unwrap();
        fs::hard_link(&a, &b).unwrap();

        let mut d = Document::open(&a).unwrap();
        d.select_all();
        d.insert("héllo ✓");
        d.save().unwrap();

        assert_eq!(fs::read_to_string(&a).unwrap(), "héllo ✓");
        assert_eq!(fs::read_to_string(&b).unwrap(), "héllo ✓");
    }

    #[cfg(unix)]
    #[test]
    fn save_as_creates_a_file_with_the_same_mode_as_any_new_file() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch_dir("new-file-mode");
        let reference = dir.join("reference.md");
        fs::write(&reference, "x").unwrap();
        let expected = fs::metadata(&reference).unwrap().permissions().mode() & 0o7777;
        let path = dir.join("new.md");

        Document::from_text("new").save_as(&path).unwrap();

        let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
        assert_eq!(
            mode, expected,
            "a new file is {mode:o}, fs::write gives {expected:o}"
        );
    }

    #[test]
    fn save_as_of_an_edited_document_leaves_it_clean() {
        let dir = scratch_dir("save-as-clean");
        let path = dir.join("a.md");
        fs::write(&path, "old").unwrap();
        let mut d = Document::open(&path).unwrap();
        d.insert("new ");
        assert!(d.is_dirty());

        d.save_as(dir.join("b.md")).unwrap();

        assert!(!d.is_dirty());
        assert_eq!(fs::read_to_string(dir.join("b.md")).unwrap(), "new old");
    }

    #[test]
    fn save_works_for_the_longest_file_name() {
        let dir = scratch_dir("long-name");
        let path = dir.join(format!("{}.md", "n".repeat(252)));
        fs::write(&path, "text").unwrap();

        open_append_save(&path, " more");

        assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
        assert_eq!(dir_entries(&dir).len(), 1);
    }

    #[test]
    fn save_leaves_temp_files_with_taken_names_alone() {
        let dir = scratch_dir("taken-names");
        let path = dir.join("note.md");
        fs::write(&path, "text").unwrap();
        // Another process with this PID could have left these. The temp name
        // counter starts at 0, and this test binary saves fewer than 300 times.
        let taken = |n: u32| dir.join(format!(".note.md.{}-{n}.tern-tmp", std::process::id()));
        for n in 0..300 {
            fs::write(taken(n), "kept").unwrap();
        }

        open_append_save(&path, " more");

        assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
        for n in 0..300 {
            assert_eq!(fs::read_to_string(taken(n)).unwrap(), "kept", "n={n}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn failed_in_place_save_keeps_the_new_text_in_a_file_named_in_the_error() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = scratch_dir("hardlink-fail");
        let a = dir.join("a.md");
        fs::write(&a, "shared").unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&a, dir.join("b.md")).unwrap();
        let mut d = open_append(&a, " edited");

        FAIL_IN_PLACE_AT.set(Some(InPlaceStage::AfterWrite));
        let err = io_error(d.save().unwrap_err());

        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        let copies: Vec<String> = dir_entries(&dir)
            .into_iter()
            .filter(|name| name != "a.md" && name != "b.md")
            .collect();
        assert_eq!(
            copies.len(),
            1,
            "expected one copy of the new text: {copies:?}"
        );
        assert!(
            err.to_string().contains(&copies[0]),
            "error does not name the copy: {err}"
        );
        let copy = dir.join(&copies[0]);
        assert_eq!(fs::read_to_string(&copy).unwrap(), "shared edited");
        let mode = fs::metadata(&copy).unwrap().mode() & 0o777;
        assert_eq!(mode, 0o600, "the copy of a private file is {mode:o}");
        assert!(d.is_dirty());
        let kept = fs::metadata(&copy).unwrap();

        d.save().unwrap();

        assert_eq!(fs::read_to_string(&a).unwrap(), "shared edited");
        assert_eq!(
            fs::read_to_string(dir.join("b.md")).unwrap(),
            "shared edited"
        );
        let after = fs::metadata(&copy).unwrap();
        assert_eq!(
            (after.ino(), after.mtime(), after.mtime_nsec()),
            (kept.ino(), kept.mtime(), kept.mtime_nsec())
        );
        assert_eq!(fs::read_to_string(&copy).unwrap(), "shared edited");
        assert_eq!(dir_entries(&dir), [copies[0].as_str(), "a.md", "b.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn in_place_save_that_fails_before_writing_keeps_the_old_text() {
        let dir = scratch_dir("hardlink-fail-early");
        let a = dir.join("a.md");
        fs::write(&a, "shared").unwrap();
        fs::hard_link(&a, dir.join("b.md")).unwrap();
        let mut d = open_append(&a, " edited");

        FAIL_IN_PLACE_AT.set(Some(InPlaceStage::BeforeWrite));
        let err = io_error(d.save().unwrap_err());

        assert_eq!(err.kind(), io::ErrorKind::StorageFull);
        assert_eq!(fs::read_to_string(&a).unwrap(), "shared");
        assert_eq!(fs::read_to_string(dir.join("b.md")).unwrap(), "shared");
    }

    #[cfg(unix)]
    #[test]
    fn save_as_onto_a_hard_linked_file_replaces_it_with_a_new_file() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = scratch_dir("save-as-hardlink");
        let reference = dir.join("reference.md");
        fs::write(&reference, "x").unwrap();
        let new_file_mode = fs::metadata(&reference).unwrap().mode() & 0o7777;
        let a = dir.join("a.md");
        let b = dir.join("b.md");
        fs::write(&a, "old").unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&a, &b).unwrap();
        let mut d = Document::from_text("draft");
        d.save_as(dir.join("draft.md")).unwrap();

        d.save_as(&a).unwrap();

        assert_eq!(fs::read_to_string(&a).unwrap(), "draft");
        assert_eq!(fs::read_to_string(&b).unwrap(), "old");
        let meta = fs::metadata(&a).unwrap();
        assert_eq!(meta.nlink(), 1);
        assert_eq!(meta.mode() & 0o7777, new_file_mode);
        assert_eq!(d.path(), Some(a.as_path()));
        assert!(!d.is_dirty());

        let c = dir.join("c.md");
        fs::hard_link(&a, &c).unwrap();
        d.set_selection(Selection::cursor(d.buffer().len()));
        d.insert(" again");
        d.save_as(&a).unwrap();

        assert_eq!(fs::read_to_string(&c).unwrap(), "draft again");
    }

    #[cfg(unix)]
    #[test]
    fn untitled_save_as_onto_a_hard_linked_file_replaces_it_with_a_new_file() {
        use std::os::unix::fs::MetadataExt as _;
        let dir = scratch_dir("untitled-save-as-hardlink");
        let a = dir.join("a.md");
        let b = dir.join("b.md");
        fs::write(&a, "old").unwrap();
        fs::hard_link(&a, &b).unwrap();
        let mut d = Document::from_text("draft");

        d.save_as(&a).unwrap();

        assert_eq!(fs::read_to_string(&a).unwrap(), "draft");
        assert_eq!(fs::read_to_string(&b).unwrap(), "old");
        assert_eq!(fs::metadata(&a).unwrap().nlink(), 1);
        assert_eq!(d.path(), Some(a.as_path()));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_as_to_another_name_of_its_own_file_keeps_the_file() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _, symlink};
        let dir = scratch_dir("save-as-own-file");
        fs::create_dir(dir.join("sub")).unwrap();
        let a = dir.join("a.md");
        let b = dir.join("b.md");
        let link = dir.join("link.md");
        fs::write(&a, "old").unwrap();
        fs::set_permissions(&a, fs::Permissions::from_mode(0o600)).unwrap();
        fs::hard_link(&a, &b).unwrap();
        symlink("a.md", &link).unwrap();
        let name = c"com.example.note";
        set_xattr(&a, name, b"keep me");
        let mut d = Document::open(&a).unwrap();

        for (path, text) in [
            (link.clone(), "via symlink"),
            (dir.join("sub/../a.md"), "via dot-dot"),
            (b.clone(), "via hard link"),
        ] {
            d.set_selection(Selection {
                anchor: 0,
                head: d.buffer().len(),
            });
            d.insert(text);

            d.save_as(&path).unwrap();

            let case = path.display();
            assert_eq!(fs::read_to_string(&a).unwrap(), text, "{case}");
            assert_eq!(fs::read_to_string(&b).unwrap(), text, "{case}");
            let meta = fs::metadata(&a).unwrap();
            assert_eq!(meta.mode() & 0o7777, 0o600, "{case}");
            assert_eq!(meta.nlink(), 2, "{case}");
            assert_eq!(xattr(&a, name).as_deref(), Some(&b"keep me"[..]), "{case}");
            assert!(
                fs::symlink_metadata(&link)
                    .unwrap()
                    .file_type()
                    .is_symlink(),
                "{case}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn failed_save_as_keeps_the_old_path_for_the_next_save() {
        let dir = scratch_dir("save-as-fails");
        let draft = dir.join("draft.md");
        let a = dir.join("a.md");
        let b = dir.join("b.md");
        fs::write(&a, "old").unwrap();
        fs::hard_link(&a, &b).unwrap();
        let mut d = Document::from_text("draft");
        d.save_as(&draft).unwrap();
        d.set_selection(Selection::cursor(d.buffer().len()));
        d.insert(" edited");

        set_flags(&a, libc::UF_IMMUTABLE);
        let failed = d.save_as(&a);
        set_flags(&a, 0);

        assert!(failed.is_err());
        assert!(d.is_dirty());
        d.save().unwrap();
        assert_eq!(fs::read_to_string(&b).unwrap(), "old");
        assert_eq!(fs::read_to_string(&a).unwrap(), "old");
        assert_eq!(fs::read_to_string(&draft).unwrap(), "draft edited");
        assert_eq!(d.path(), Some(draft.as_path()));
    }

    #[cfg(unix)]
    #[test]
    fn save_as_after_the_open_file_is_gone_replaces_the_target() {
        use std::os::unix::fs::{MetadataExt as _, symlink};
        for gone in ["deleted", "self-symlink"] {
            let dir = scratch_dir(&format!("save-as-gone-{gone}"));
            let a = dir.join("a.md");
            let b = dir.join("b.md");
            let c = dir.join("c.md");
            fs::write(&a, "mine").unwrap();
            fs::write(&b, "old").unwrap();
            fs::hard_link(&b, &c).unwrap();
            let mut d = open_append(&a, " edited");
            fs::remove_file(&a).unwrap();
            if gone == "deleted" {
                d.save().unwrap();
                assert_eq!(fs::read_to_string(&a).unwrap(), "mine edited");
                fs::remove_file(&a).unwrap();
            } else {
                symlink("a.md", &a).unwrap();
            }

            d.save_as(&b).unwrap();

            assert_eq!(fs::read_to_string(&c).unwrap(), "old", "{gone}");
            assert_eq!(fs::read_to_string(&b).unwrap(), "mine edited", "{gone}");
            assert_eq!(fs::metadata(&b).unwrap().nlink(), 1, "{gone}");
            assert_eq!(d.path(), Some(b.as_path()), "{gone}");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_of_a_file_whose_acl_hides_its_metadata_fails_and_keeps_the_file() {
        for denied in ["readattr", "readsecurity"] {
            let dir = scratch_dir(&format!("deny-{denied}"));
            let path = dir.join("hidden.md");
            fs::write(&path, "text").unwrap();
            let name = c"com.example.note";
            set_xattr(&path, name, b"keep me");
            let mut d = open_append(&path, " more");
            chmod(&["+a", &format!("everyone deny {denied}")], &path);

            let saved = d.save().map_err(io_error);
            let saved_as = d.save_as(&path);
            let entries = dir_entries(&dir);
            chmod(&["-N"], &path);

            for result in [saved, saved_as] {
                let err = result.expect_err(denied);
                assert_eq!(err.kind(), io::ErrorKind::PermissionDenied, "{denied}");
            }
            assert_eq!(entries, ["hidden.md"], "{denied}");
            assert_eq!(fs::read_to_string(&path).unwrap(), "text", "{denied}");
            assert_eq!(
                xattr(&path, name).as_deref(),
                Some(&b"keep me"[..]),
                "{denied}"
            );
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn in_place_save_in_a_folder_that_denies_deleting_files_leaves_no_copy_of_the_text() {
        let dir = scratch_dir("deny-delete-child");
        let a = dir.join("a.md");
        fs::write(&a, "shared").unwrap();
        fs::hard_link(&a, dir.join("b.md")).unwrap();
        chmod(&["+a", "everyone deny delete_child"], &dir);

        let saved = open_append(&a, " edited").save();
        let leftovers: Vec<(String, String)> = dir_entries(&dir)
            .into_iter()
            .filter(|name| name != "a.md" && name != "b.md")
            .map(|name| {
                let text = fs::read_to_string(dir.join(&name)).unwrap();
                (name, text)
            })
            .collect();
        chmod(&["-N"], &dir);

        saved.unwrap();
        assert_eq!(
            fs::read_to_string(dir.join("b.md")).unwrap(),
            "shared edited"
        );
        assert!(
            leftovers.iter().all(|(_, text)| text.is_empty()),
            "a temp file kept the text: {leftovers:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn failed_save_of_a_locked_file_leaves_no_temp_file_and_later_saves_work() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch_dir("locked");
        let path = dir.join("locked.md");
        fs::write(&path, "text").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o444)).unwrap();
        set_flags(&path, libc::UF_IMMUTABLE);
        let mut d = open_append(&path, " more");

        let first = d.save();
        let entries = dir_entries(&dir);
        set_flags(&path, 0);

        assert!(first.is_err());
        assert_eq!(entries, ["locked.md"]);
        d.save().unwrap();
        assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_refused_by_an_acl_leaves_no_temp_file() {
        let dir = scratch_dir("acl-refused");
        let path = dir.join("keep.md");
        fs::write(&path, "text").unwrap();
        chmod(&["+a", "everyone deny delete"], &path);

        let result = open_append(&path, " more").save();
        let entries = dir_entries(&dir);
        for name in &entries {
            chmod(&["-N"], &dir.join(name));
        }

        assert!(result.is_err());
        assert_eq!(entries, ["keep.md"]);
        assert_eq!(fs::read_to_string(&path).unwrap(), "text");
    }

    #[cfg(target_os = "macos")]
    fn acl_listing(path: &Path) -> String {
        let listing = crate::spawning(|| {
            std::process::Command::new("/bin/ls")
                .arg("-le")
                .arg(path)
                .output()
        })
        .unwrap();
        String::from_utf8_lossy(&listing.stdout).into_owned()
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_keeps_the_acl() {
        let dir = scratch_dir("acl-kept");
        let path = dir.join("shared.md");
        fs::write(&path, "text").unwrap();
        chmod(&["+a", "everyone deny chown"], &path);

        open_append_save(&path, " more");

        let listing = acl_listing(&path);
        assert!(listing.contains("deny chown"), "ACL lost: {listing}");
        assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_keeps_acl_entries_inherited_from_the_folder() {
        let dir = scratch_dir("acl-inherited");
        chmod(
            &["+a", "everyone deny chown,file_inherit,only_inherit"],
            &dir,
        );
        let path = dir.join("note.md");
        fs::write(&path, "text").unwrap();

        open_append_save(&path, " more");
        Document::from_text("new")
            .save_as(dir.join("new.md"))
            .unwrap();

        for name in ["note.md", "new.md"] {
            let listing = acl_listing(&dir.join(name));
            assert!(
                listing.contains("inherited deny chown"),
                "{name} lost its inherited ACL: {listing}"
            );
        }
        assert_eq!(dir_entries(&dir), ["new.md", "note.md"]);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn saves_in_a_folder_whose_files_inherit_deny_delete_leave_no_temp_file() {
        let dir = scratch_dir("acl-inherit-deny-delete");
        let old = dir.join("old.md");
        fs::write(&old, "old").unwrap();
        chmod(
            &["+a", "everyone deny delete,file_inherit,only_inherit"],
            &dir,
        );
        let locked = dir.join("locked.md");
        fs::write(&locked, "locked").unwrap();
        fs::write(dir.join("a.md"), "shared").unwrap();
        fs::hard_link(dir.join("a.md"), dir.join("b.md")).unwrap();

        let old_saved = open_append(&old, " more").save();
        let locked_saved = open_append(&locked, " more").save();
        let linked_saved = open_append(&dir.join("a.md"), " more").save();
        let new_saved = Document::from_text("new").save_as(dir.join("new.md"));
        let entries = dir_entries(&dir);
        let new_acl = acl_listing(&dir.join("new.md"));
        for name in &entries {
            chmod(&["-N"], &dir.join(name));
        }
        chmod(&["-N"], &dir);

        assert_eq!(entries, ["a.md", "b.md", "locked.md", "new.md", "old.md"]);
        old_saved.unwrap();
        linked_saved.unwrap();
        new_saved.unwrap();
        assert!(locked_saved.is_err());
        assert_eq!(fs::read_to_string(&old).unwrap(), "old more");
        assert_eq!(fs::read_to_string(dir.join("b.md")).unwrap(), "shared more");
        assert!(
            new_acl.contains("inherited deny delete"),
            "new file lost the folder's ACL: {new_acl}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn saves_manage_acls_only_on_local_volumes() {
        let dir = scratch_dir("volume");
        let file = fs::File::create(dir.join("probe.md")).unwrap();
        let local = macos::volume_flags(&file).unwrap();

        assert!(macos::manages_acls(local));
        assert!(!macos::manages_acls(local & !(libc::MNT_LOCAL as u32)));
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn saves_on_a_network_volume_leave_the_inherited_acl_alone() {
        let dir = scratch_dir("acl-network");
        let path = dir.join("note.md");
        fs::write(&path, "text").unwrap();
        chmod(
            &["+a", "everyone deny chown,file_inherit,only_inherit"],
            &dir,
        );

        ON_NETWORK_VOLUME.set(true);
        let saved = open_append(&path, " more").save();
        ON_NETWORK_VOLUME.set(false);

        saved.unwrap();
        let listing = acl_listing(&path);
        assert!(
            listing.contains("inherited deny chown"),
            "save rewrote the ACL on a network volume: {listing}"
        );
        assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
        assert_eq!(dir_entries(&dir), ["note.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn save_through_a_symlink_loop_fails_and_keeps_both_links() {
        use std::os::unix::fs::symlink;
        let is_link = |path: &Path| fs::symlink_metadata(path).unwrap().file_type().is_symlink();
        let dir = scratch_dir("symlink-loop");
        let a = dir.join("a.md");
        let b = dir.join("b.md");
        symlink("b.md", &a).unwrap();
        symlink("a.md", &b).unwrap();

        assert!(Document::from_text("text").save_as(&a).is_err());

        assert!(is_link(&a) && is_link(&b));
        assert_eq!(dir_entries(&dir), ["a.md", "b.md"]);
    }

    #[cfg(unix)]
    #[test]
    fn save_through_a_dangling_symlink_creates_the_target_and_keeps_the_link() {
        use std::os::unix::fs::symlink;
        let is_link = |path: &Path| fs::symlink_metadata(path).unwrap().file_type().is_symlink();
        let dir = scratch_dir("dangling");
        fs::create_dir_all(dir.join("notes/real")).unwrap();
        let link = dir.join("link.md");
        let hop = dir.join("notes/hop.md");
        symlink("notes/hop.md", &link).unwrap();
        symlink("real/new.md", &hop).unwrap();

        Document::from_text("new text").save_as(&link).unwrap();

        assert!(is_link(&link) && is_link(&hop));
        assert_eq!(
            fs::read_to_string(dir.join("notes/real/new.md")).unwrap(),
            "new text"
        );

        let orphan = dir.join("orphan.md");
        symlink("missing-dir/new.md", &orphan).unwrap();
        assert!(Document::from_text("text").save_as(&orphan).is_err());
        assert!(is_link(&orphan));
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_the_group() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = scratch_dir("group");
        let path = dir.join("shared.md");
        fs::write(&path, "text").unwrap();
        let default_gid = fs::metadata(&path).unwrap().gid();
        let Some(gid) = user_groups().into_iter().find(|&gid| {
            gid != default_gid && std::os::unix::fs::chown(&path, None, Some(gid)).is_ok()
        }) else {
            eprintln!("save_keeps_the_group skipped: no second group to test with");
            return;
        };
        fs::set_permissions(&path, fs::Permissions::from_mode(0o640)).unwrap();

        open_append_save(&path, " more");

        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.gid(), gid);
        assert_eq!(meta.permissions().mode() & 0o7777, 0o640);
        assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_of_a_file_in_a_group_the_user_is_not_in_takes_away_group_access() {
        use std::os::unix::fs::{MetadataExt as _, PermissionsExt as _};
        let dir = scratch_dir("foreign-group");
        let path = dir.join("foreign.md");
        // A new file takes its folder's group, and /private/tmp belongs to wheel.
        let outside = Path::new("/private/tmp")
            .join(format!("tern-test-{}-foreign-group.md", std::process::id()));
        fs::write(&outside, "text").unwrap();
        let moved = fs::rename(&outside, &path);
        fs::remove_file(&outside).ok();
        let foreign_gid = fs::metadata(&path).map(|meta| meta.gid());
        let dir_gid = fs::metadata(&*dir).unwrap().gid();
        let Ok(foreign_gid) = moved.and(foreign_gid) else {
            eprintln!("skipped: could not move a file from /private/tmp");
            return;
        };
        if foreign_gid == dir_gid || user_groups().contains(&foreign_gid) {
            eprintln!("skipped: the user is in the group of /private/tmp");
            return;
        }
        fs::set_permissions(&path, fs::Permissions::from_mode(0o660)).unwrap();

        open_append_save(&path, " more");

        let meta = fs::metadata(&path).unwrap();
        assert_ne!(meta.gid(), foreign_gid);
        assert_eq!(meta.permissions().mode() & 0o7777, 0o600);
        assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
    }

    #[cfg(target_os = "macos")]
    fn assert_save_keeps_flags(dir: &Path, kept: u32) {
        let path = dir.join("hidden.md");
        fs::write(&path, "text").unwrap();
        set_flags(&path, kept);
        assert_save_keeps_flags_at(&path, kept);
    }

    #[cfg(target_os = "macos")]
    fn assert_save_keeps_flags_at(path: &Path, kept: u32) {
        use std::os::macos::fs::MetadataExt as _;
        open_append_save(path, " more");

        let flags = fs::metadata(path).unwrap().st_flags();
        assert_eq!(flags & kept, kept, "flags lost: {flags:#x}");
        assert_eq!(fs::read_to_string(path).unwrap(), "text more");
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_keeps_the_hidden_and_nodump_flags() {
        let dir = scratch_dir("hidden");
        assert_save_keeps_flags(&dir, libc::UF_HIDDEN | libc::UF_NODUMP);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_of_a_hidden_file_keeps_its_document_id() {
        let dir = scratch_dir("tracked");
        let path = dir.join("hidden.md");
        fs::write(&path, "text").unwrap();
        set_flags(&path, libc::UF_TRACKED | libc::UF_HIDDEN);
        let id = document_id(&path);
        assert_ne!(id, 0, "the volume gave the file no document ID");

        assert_save_keeps_flags_at(&path, libc::UF_TRACKED | libc::UF_HIDDEN);

        assert_eq!(document_id(&path), id);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_marks_a_file_tagged_with_an_old_encoding_as_utf8() {
        use std::os::unix::fs::PermissionsExt as _;
        let encoding = c"com.apple.TextEncoding";
        let dir = scratch_dir("encoding");
        let single = dir.join("single.md");
        let read_only = dir.join("read-only.md");
        let linked = dir.join("linked.md");
        let untagged = dir.join("untagged.md");
        for path in [&single, &read_only, &linked, &untagged] {
            fs::write(path, "plain").unwrap();
        }
        fs::hard_link(&linked, dir.join("link.md")).unwrap();
        for path in [&single, &read_only, &linked] {
            set_xattr(path, encoding, b"macintosh;0");
        }
        fs::set_permissions(&read_only, fs::Permissions::from_mode(0o444)).unwrap();

        for path in [&single, &read_only, &linked, &untagged] {
            open_append_save(path, " caf\u{e9}");
        }

        let mode = fs::metadata(&read_only).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o444);
        for path in [&single, &read_only, &linked] {
            let tag = xattr(path, encoding).map(|tag| String::from_utf8(tag).unwrap());
            assert_eq!(
                tag.as_deref(),
                Some("utf-8;134217984"),
                "{}",
                path.display()
            );
            assert_eq!(fs::read_to_string(path).unwrap(), "plain caf\u{e9}");
        }
        assert_eq!(xattr(&untagged, encoding), None);
    }

    /// `hdiutil create` options for each file system the tests mount.
    #[cfg(target_os = "macos")]
    const EXFAT: &[&str] = &["-size", "16m", "-fs", "ExFAT"];
    /// FAT32 needs a volume larger than 32 MB.
    #[cfg(target_os = "macos")]
    const FAT32: &[&str] = &["-size", "40m", "-fs", "MS-DOS FAT32"];

    /// A disk image mounted at the path it holds, detached on drop.
    #[cfg(target_os = "macos")]
    struct DiskImage(PathBuf);

    #[cfg(target_os = "macos")]
    impl DiskImage {
        fn mount(dir: &Path, format: &[&str]) -> Result<Self, String> {
            hdiutil(&[&["create"], format].concat(), &[&dir.join("disk.dmg")])?;
            Self::attach(dir)
        }

        /// Mounts the image `mount` created in `dir`.
        fn attach(dir: &Path) -> Result<Self, String> {
            let mount_point = dir.join("volume");
            fs::create_dir_all(&mount_point).unwrap();
            hdiutil(
                &["attach", "-nobrowse", "-mountpoint"],
                &[&mount_point, &dir.join("disk.dmg")],
            )?;
            Ok(Self(mount_point))
        }
    }

    #[cfg(target_os = "macos")]
    impl Drop for DiskImage {
        fn drop(&mut self) {
            if hdiutil(&["detach"], &[&self.0]).is_ok() {
                return;
            }
            if let Err(err) = hdiutil(&["detach", "-force"], &[&self.0]) {
                eprintln!("{err}");
            }
        }
    }

    /// Runs hdiutil with its output captured, so it stays out of the test output.
    #[cfg(target_os = "macos")]
    fn hdiutil(args: &[&str], paths: &[&Path]) -> Result<(), String> {
        let output = crate::spawning(|| {
            std::process::Command::new("/usr/bin/hdiutil")
                .args(args)
                .args(paths)
                .output()
        })
        .map_err(|err| format!("hdiutil {args:?}: {err}"))?;
        if output.status.success() {
            return Ok(());
        }
        let stderr = String::from_utf8_lossy(&output.stderr);
        Err(format!("hdiutil {args:?} failed: {}", stderr.trim()))
    }

    /// Mounts an image of `format` in `dir`, or returns None after printing
    /// why a test skips when hdiutil cannot mount one outside CI.
    #[cfg(target_os = "macos")]
    fn volume_or_skip(dir: &Path, format: &[&str], test: &str) -> Option<DiskImage> {
        match DiskImage::mount(dir, format) {
            Ok(volume) => Some(volume),
            // libtest hides this message when the test passes, so CI fails instead.
            Err(err) if std::env::var_os("CI").is_none() => {
                eprintln!("{test} skipped: {err}");
                None
            }
            Err(err) => panic!("{err}"),
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_keeps_the_hidden_flag_on_exfat() {
        let dir = scratch_dir("hidden-exfat");
        let Some(volume) = volume_or_skip(&dir, EXFAT, "save_keeps_the_hidden_flag_on_exfat")
        else {
            return;
        };
        assert_save_keeps_flags(&volume.0, libc::UF_HIDDEN);
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_as_onto_a_file_on_another_volume_with_the_same_inode_number_replaces_it() {
        use std::os::macos::fs::MetadataExt as _;
        const TEST: &str =
            "save_as_onto_a_file_on_another_volume_with_the_same_inode_number_replaces_it";
        let dir = scratch_dir("save-as-other-volume");
        let (one, two) = (dir.join("one"), dir.join("two"));
        fs::create_dir(&one).unwrap();
        fs::create_dir(&two).unwrap();
        let Some(volume) = volume_or_skip(&one, EXFAT, TEST) else {
            return;
        };
        fs::write(volume.0.join("a.md"), "mine").unwrap();
        drop(volume);
        // An exFAT file's inode number follows where its data sits on the
        // disk, so a copy of the image holds a file with the same number as
        // long as neither is rewritten.
        fs::copy(one.join("disk.dmg"), two.join("disk.dmg")).unwrap();
        let first = DiskImage::attach(&one).unwrap();
        let second = DiskImage::attach(&two).unwrap();
        let a = first.0.join("a.md");
        let target = second.0.join("a.md");
        let (meta_a, meta_target) = (fs::metadata(&a).unwrap(), fs::metadata(&target).unwrap());
        assert_eq!(meta_a.st_ino(), meta_target.st_ino());
        assert_ne!(meta_a.st_dev(), meta_target.st_dev());
        set_flags(&target, libc::UF_HIDDEN);
        let mut d = open_append(&a, " edited");

        d.save_as(&target).unwrap();

        assert_eq!(fs::read_to_string(&target).unwrap(), "mine edited");
        let flags = fs::metadata(&target).unwrap().st_flags();
        assert_eq!(flags & libc::UF_HIDDEN, 0, "flags kept: {flags:#x}");
    }

    /// FAT32 and exFAT give an empty file a new inode number when it is
    /// renamed, so a save of empty text must not read as an outside change.
    #[cfg(target_os = "macos")]
    #[test]
    fn saving_again_after_saving_an_empty_file_on_fat_volumes_succeeds() {
        const TEST: &str = "saving_again_after_saving_an_empty_file_on_fat_volumes_succeeds";
        for (name, format) in [("fat32", FAT32), ("exfat", EXFAT)] {
            let dir = scratch_dir(&format!("empty-{name}"));
            let Some(volume) = volume_or_skip(&dir, format, TEST) else {
                continue;
            };
            // These volumes report every dot-file as hidden.
            for file in ["new.md", ".new.md"] {
                let path = volume.0.join(file);
                let save = |d: &mut Document, step: &str| {
                    d.save()
                        .unwrap_or_else(|err| panic!("{name} {file}, {step}: {err:?}"));
                };

                let mut d = Document::new();
                d.save_as(&path).unwrap();
                d.insert("typed\n");
                save(&mut d, "save after save_as of an empty file");
                d.select_all();
                d.backspace();
                save(&mut d, "save of empty text");
                d.insert("again\n");
                save(&mut d, "save after saving empty text");

                assert_eq!(
                    fs::read_to_string(&path).unwrap(),
                    "again\n",
                    "{name} {file}"
                );
            }
        }
    }

    #[cfg(unix)]
    #[test]
    fn save_keeps_the_file_mode() {
        use std::os::unix::fs::PermissionsExt as _;
        let dir = scratch_dir("mode");
        for mode in [0o600, 0o755, 0o1644] {
            let path = dir.join(format!("{mode:o}.md"));
            fs::write(&path, "text").unwrap();
            fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();

            open_append_save(&path, " more");

            let after = fs::metadata(&path).unwrap().permissions().mode() & 0o7777;
            assert_eq!(after, mode, "mode {mode:o} became {after:o}");
            assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
        }
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn save_keeps_xattrs_and_creation_date_and_bumps_mtime() {
        use std::os::macos::fs::FileTimesExt as _;
        use std::time::{Duration, SystemTime};

        let dir = scratch_dir("xattr");
        let path = dir.join("tagged.md");
        fs::write(&path, "text").unwrap();
        let name = c"com.example.note";
        set_xattr(&path, name, b"keep me");
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_577_959_200);
        fs::File::options()
            .write(true)
            .open(&path)
            .unwrap()
            .set_times(fs::FileTimes::new().set_created(old).set_modified(old))
            .unwrap();

        open_append_save(&path, " more");

        assert_eq!(xattr(&path, name).as_deref(), Some(&b"keep me"[..]));
        let meta = fs::metadata(&path).unwrap();
        assert_eq!(meta.created().unwrap(), old);
        assert!(meta.modified().unwrap() > old);
        assert_eq!(fs::read_to_string(&path).unwrap(), "text more");
    }
}
