//! The editor view: a custom GPUI element that renders a [`Document`] with
//! live Markdown styling.
//!
//! Performance model:
//! - Only lines intersecting the viewport are shaped and painted each frame.
//!   Heights of off-screen lines come from a per-line cache, so scrolling a
//!   100k-line file costs the same as scrolling a 100-line one.
//! - Highlighting is recomputed only when the document version changes.
//! - GPUI's frame-to-frame line layout cache makes re-shaping unchanged lines
//!   nearly free.

use std::collections::HashMap;
use std::ops::{Range, RangeInclusive};
use std::rc::Rc;
use std::time::Duration;

use gpui::{
    App, Bounds, ClipboardItem, Context, CursorStyle, Element, ElementId, ElementInputHandler,
    Entity, EntityInputHandler, EventEmitter, FocusHandle, Focusable, FontStyle, FontWeight,
    GlobalElementId, Hsla, InspectorElementId, IntoElement, LayoutId, MouseButton, MouseDownEvent,
    MouseMoveEvent, MouseUpEvent, PaintQuad, Pixels, Point, Render, ScrollWheelEvent, SharedString,
    StrikethroughStyle, Style, Subscription, Task, TextAlign, TextRun, UTF16Selection,
    UnderlineStyle, Window, WrappedLine, actions, div, fill, font, point, prelude::*, px, relative,
    size,
};
use tern_core::live::{DisplayLine, LineKind, LinePlan, Live, TableRow, TaskBox};
use tern_core::markdown::{self, OutlineItem, Span, Structure};
use tern_core::search::Matches;
use tern_core::table::{Align, Inline};
use tern_core::{Document, EditKind, Selection};

use crate::theme::{Theme, fonts};

actions!(
    editor,
    [
        Backspace,
        Delete,
        DeleteWordLeft,
        DeleteToLineStart,
        Newline,
        Tab,
        Outdent,
        Left,
        Right,
        Up,
        Down,
        SelectLeft,
        SelectRight,
        SelectUp,
        SelectDown,
        WordLeft,
        WordRight,
        SelectWordLeft,
        SelectWordRight,
        LineStart,
        LineEnd,
        SelectLineStart,
        SelectLineEnd,
        DocStart,
        DocEnd,
        SelectDocStart,
        SelectDocEnd,
        SelectAll,
        Copy,
        Cut,
        Paste,
        Undo,
        Redo,
        Bold,
        Italic,
        Code,
        Strikethrough,
        Link,
        Heading1,
        Heading2,
        Heading3,
        Paragraph,
        ShowCharacterPalette,
    ]
);

const PAD_X: Pixels = px(48.);
const PAD_TOP: Pixels = px(40.);
const CURSOR_BLINK: Duration = Duration::from_millis(530);
const CELL_PAD_X: Pixels = px(10.);
const CELL_PAD_Y: Pixels = px(5.);
const CELL_LINE_HEIGHT: f32 = 1.45;
const TABLE_COLUMNS_CACHE: usize = 256;

/// Source shows every byte as typed. Formatted is a live preview: markup is
/// hidden everywhere except the block being edited.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ViewMode {
    #[default]
    Source,
    Formatted,
}

/// Emitted whenever content or selection changes, so chrome (outline, status
/// bar, window title) can refresh without re-rendering on every cursor blink.
/// The outline already matches the text when it fires.
pub enum EditorEvent {
    Changed,
}

/// Which match a find command selects.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FindStep {
    /// The first match at or after the start of the selection, so a query
    /// grows in place as it is typed.
    FromSelection,
    Next,
    Previous,
}

/// The open find bar's query and what it found. `render` starts a background
/// search whenever the results are not for the current query and document
/// version.
#[derive(Default)]
struct Search {
    query: String,
    /// The latest results. They trail the query and document while a search
    /// runs, so highlights and the count don't flicker as either changes.
    found: Option<Found>,
    /// The search in flight and the document version it searches.
    running: Option<(u64, Task<()>)>,
    /// A step asked for while the results were stale, and when. An edit, a
    /// selection change or a focus change since then cancels it, so a late
    /// search never moves the selection under the user's typing.
    pending: Option<(FindStep, Moment)>,
}

/// What a waiting find step must still find when its search lands.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Moment {
    version: u64,
    selection: Selection,
    focused: bool,
}

struct Found {
    query: String,
    version: u64,
    matches: Matches,
}

pub struct Editor {
    document: Document,
    focus_handle: FocusHandle,
    theme: Theme,

    highlights: Vec<Span>,
    structure: Structure,
    highlights_version: Option<u64>,
    #[cfg(test)]
    parses: usize,

    mode: ViewMode,
    /// Lines showing raw source in Formatted mode, from the selection. Kept
    /// as a field so it can stay frozen while a mouse selection is in
    /// progress: revealing raw source mid-drag would reflow the text under
    /// the pointer.
    active_lines: Range<usize>,
    /// Column widths keyed by `Table::content_hash`, so edits elsewhere don't
    /// force re-measuring every visible table.
    table_columns: HashMap<u64, TableWidths>,
    /// `None` while the find bar is closed, which costs nothing per edit.
    search: Option<Search>,

    scroll_y: Pixels,
    /// Measured height of each logical line at `measured_wrap_width`.
    line_heights: Vec<Pixels>,
    measured_wrap_width: Pixels,
    layout: Option<EditorLayout>,
    autoscroll: bool,
    scroll_to_line: Option<usize>,

    /// IME composition range.
    marked_range: Option<Range<usize>>,
    /// Remembered x position for consecutive up/down presses.
    goal_x: Option<Pixels>,
    selecting: bool,
    /// Where the last single click landed. A double or triple click in either
    /// mode reuses its offset, since in Formatted the first click's mouse-up
    /// can reveal or hide markup and move the text under the pointer.
    last_press: Option<Press>,

    cursor_visible: bool,
    blink_epoch: usize,
    _blink_task: Option<Task<()>>,
    /// The editor has focus in the key window. Blinking only runs then, so
    /// background windows don't redraw.
    has_keyboard: bool,
    _keyboard_subscriptions: [Subscription; 3],
}

#[derive(Clone)]
struct LaidLine {
    start: usize,
    len: usize,
    origin: Point<Pixels>,
    line_height: Pixels,
    height: Pixels,
    wrapped: WrappedLine,
    code_block: bool,
    quote: bool,
    is_last: bool,
    live: Option<LiveLine>,
}

/// How a Formatted-mode line differs from its source.
#[derive(Clone)]
enum LiveLine {
    /// `wrapped` was shaped from `map.text`, not the source line.
    Mapped {
        map: Rc<DisplayLine>,
        task: Option<TaskBox>,
    },
    Rule,
    Grid(Rc<GridRow>),
}

/// Natural widths depend only on the cells, so they outlive a wrap-width
/// change. Only the fit to the text column is redone.
struct TableWidths {
    natural: Vec<Pixels>,
    fitted: (Pixels, Rc<TableColumns>),
}

struct TableColumns {
    /// Left edge and width of each column, relative to the table.
    columns: Vec<(Pixels, Pixels)>,
    width: Pixels,
}

struct GridRow {
    columns: Rc<TableColumns>,
    cells: Vec<GridCell>,
    header: bool,
    last: bool,
    line_height: Pixels,
}

struct GridCell {
    text: WrappedLine,
    align: TextAlign,
    /// Buffer range of the cell's source text, trimmed of padding.
    source: Range<usize>,
    /// The cell has no markup, so display offsets equal source offsets.
    plain: bool,
}

struct LineFont {
    /// Index of the first highlight span touching the line.
    first: usize,
    style: markdown::Style,
    heading: u8,
    font_size: Pixels,
    line_height: Pixels,
}

impl GridRow {
    fn height(&self) -> Pixels {
        let text = self
            .cells
            .iter()
            .map(|c| c.text.size(self.line_height).height)
            .fold(self.line_height, Pixels::max);
        text + CELL_PAD_Y * 2.
    }

    /// Buffer offset for a click at `local` (relative to the row's origin):
    /// the matching spot in the clicked cell's source when the cell has no
    /// markup, otherwise the start of its text.
    fn index_for_point(&self, local: Point<Pixels>) -> usize {
        let col = self
            .columns
            .columns
            .iter()
            .position(|&(x, w)| local.x < x + w)
            .unwrap_or(self.cells.len().saturating_sub(1));
        let Some(cell) = self.cells.get(col) else {
            return 0;
        };
        if !cell.plain {
            return cell.source.start;
        }
        let (x, width) = self.columns.columns[col];
        let inner = width - CELL_PAD_X * 2.;
        let shift = match cell.align {
            TextAlign::Left => px(0.),
            TextAlign::Center => (inner - cell.text.width()) / 2.,
            TextAlign::Right => inner - cell.text.width(),
        };
        let at = point(local.x - x - CELL_PAD_X - shift, local.y - CELL_PAD_Y);
        match cell.text.closest_index_for_position(at, self.line_height) {
            Ok(ix) | Err(ix) => cell.source.start + ix.min(cell.source.len()),
        }
    }
}

impl LaidLine {
    /// Index into `wrapped` for a line-relative buffer offset.
    fn display_ix(&self, local: usize) -> usize {
        match &self.live {
            Some(LiveLine::Mapped { map, .. }) => map.to_display(local),
            Some(_) => 0,
            None => local,
        }
    }

    /// The display offset where each wrapped row after the first starts.
    fn row_starts(&self) -> impl Iterator<Item = usize> + '_ {
        let runs = self.wrapped.runs();
        self.wrapped
            .wrap_boundaries()
            .iter()
            .map(move |b| runs[b.run_ix].glyphs[b.glyph_ix].index)
    }

    /// Display offsets from the start of the first wrapped row that the
    /// window-space span `top..bottom` shows to the end of the last one.
    fn shown_offsets(&self, top: Pixels, bottom: Pixels) -> RangeInclusive<usize> {
        let row_at = |y: Pixels| ((y - self.origin.y) / self.line_height).max(0.) as usize;
        let len = self.wrapped.len();
        let start = match row_at(top) {
            0 => 0,
            row => self.row_starts().nth(row - 1).unwrap_or(len),
        };
        let end = self.row_starts().nth(row_at(bottom)).unwrap_or(len);
        start..=end
    }

    /// `WrappedLine::position_for_index` for each of the ascending display
    /// offsets in `indices`, in one walk over the glyphs instead of one walk
    /// per offset. An offset flagged as leading, the start of a range, that
    /// falls on a wrap boundary is placed at the start of the lower row, not
    /// at the end of the row above as gpui places it. The walk only matches
    /// gpui while wrap boundaries rise with the offset, which wrapped
    /// right-to-left text breaks.
    fn positions(&self, indices: &[(usize, bool)]) -> Vec<Option<Point<Pixels>>> {
        let layout = &self.wrapped.unwrapped_layout;
        let mut glyphs = layout.runs.iter().flat_map(|run| &run.glyphs).peekable();
        let mut x_for = |ix: usize| {
            while glyphs.next_if(|g| g.index < ix).is_some() {}
            glyphs.peek().map_or(layout.width, |g| g.position.x)
        };
        let mut row_starts = self.row_starts().peekable();
        let (mut row, mut row_x) = (0, px(0.));
        indices
            .iter()
            .map(|&(ix, leading)| {
                if ix > layout.len {
                    return None;
                }
                while let Some(start) =
                    row_starts.next_if(|&start| ix > start || (leading && ix == start))
                {
                    row += 1;
                    row_x = x_for(start);
                }
                Some(point(x_for(ix) - row_x, self.line_height * row as f32))
            })
            .collect()
    }

    /// One rectangle per visual row from `p0` to `p1`, positions in the
    /// wrapped line. `past_end` widens the last one to show a selection
    /// continues onto the next line.
    fn row_bounds(
        &self,
        p0: Point<Pixels>,
        p1: Point<Pixels>,
        wrap_width: Pixels,
        past_end: bool,
    ) -> Vec<Bounds<Pixels>> {
        let lh = self.line_height;
        let (r0, r1) = ((p0.y / lh) as usize, (p1.y / lh) as usize);
        (r0..=r1)
            .filter_map(|row| {
                let x0 = if row == r0 { p0.x } else { px(0.) };
                let x1 = if row == r1 {
                    p1.x + if past_end { px(6.) } else { px(0.) }
                } else {
                    wrap_width
                };
                (x1 > x0).then(|| {
                    let origin = self.origin + point(x0, lh * row as f32);
                    Bounds::new(origin, size(x1 - x0, lh))
                })
            })
            .collect()
    }
}

#[derive(Clone, Copy)]
struct Press {
    position: Point<Pixels>,
    offset: usize,
    version: u64,
}

/// How far a follow-up click may drift and still count as the same press.
const PRESS_SLOP: Pixels = px(4.);

#[derive(Clone)]
struct EditorLayout {
    /// Document version the layout was built from.
    version: u64,
    /// The editor's bounds in window space. Rows outside it aren't seen.
    bounds: Bounds<Pixels>,
    wrap_width: Pixels,
    lines: Vec<LaidLine>,
    first_line_ix: usize,
}

#[derive(Debug, PartialEq)]
struct SelectionLook {
    caret: bool,
    color: Hsla,
}

impl EventEmitter<EditorEvent> for Editor {}

impl Editor {
    pub fn new(
        document: Document,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        // A window that is key when it opens sends its first focus-in before
        // these focus listeners are active, so activation re-reads the state too.
        let keyboard_subscriptions = [
            cx.on_focus_in(&focus_handle, window, |editor, window, cx| {
                editor.sync_keyboard(window, cx)
            }),
            cx.on_focus_out(&focus_handle, window, |editor, _, window, cx| {
                editor.sync_keyboard(window, cx)
            }),
            cx.observe_window_activation(window, |editor, window, cx| {
                editor.sync_keyboard(window, cx)
            }),
        ];
        let mut editor = Self {
            document,
            focus_handle,
            theme,
            highlights: Vec::new(),
            structure: Structure::default(),
            highlights_version: None,
            #[cfg(test)]
            parses: 0,
            mode: ViewMode::Source,
            active_lines: 0..0,
            table_columns: HashMap::new(),
            search: None,
            scroll_y: px(0.),
            line_heights: Vec::new(),
            measured_wrap_width: px(0.),
            layout: None,
            autoscroll: false,
            scroll_to_line: None,
            marked_range: None,
            goal_x: None,
            selecting: false,
            last_press: None,
            cursor_visible: true,
            blink_epoch: 0,
            _blink_task: None,
            has_keyboard: false,
            _keyboard_subscriptions: keyboard_subscriptions,
        };
        editor.refresh_highlights();
        editor
    }

    pub fn document(&self) -> &Document {
        &self.document
    }

    pub fn document_mut(&mut self) -> &mut Document {
        &mut self.document
    }

    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }

    pub fn view_mode(&self) -> ViewMode {
        self.mode
    }

    /// Switch presentation, keeping the caret and the top visible line.
    pub fn set_view_mode(&mut self, mode: ViewMode, cx: &mut Context<Self>) {
        if self.mode == mode {
            return;
        }
        self.mode = mode;
        if let Some(layout) = &self.layout {
            self.scroll_to_line = Some(layout.first_line_ix);
        }
        cx.notify();
    }

    /// Move the cursor to `offset` and scroll its line to the top.
    pub fn jump_to(&mut self, offset: usize, cx: &mut Context<Self>) {
        self.document.move_to(offset, false);
        self.scroll_to_line = Some(self.document.buffer().line_for_offset(offset));
        self.changed(cx);
    }

    // ---- find ------------------------------------------------------------

    /// Search for `query`, ignoring case, and take `step` once the matches are
    /// found. The matches follow the document until [`Self::end_find`].
    pub fn find(
        &mut self,
        query: &str,
        step: Option<FindStep>,
        window: &Window,
        cx: &mut Context<Self>,
    ) {
        let search = self.search.get_or_insert_default();
        if search.query != query {
            search.query = query.into();
            search.running = None;
        }
        search.pending = None;
        match step {
            Some(step) => self.find_step(step, window, cx),
            None => cx.notify(),
        }
    }

    /// Select the next or previous match, as soon as the matches are current.
    pub fn find_step(&mut self, step: FindStep, window: &Window, cx: &mut Context<Self>) {
        if self.current_results().is_some() {
            self.select_match(step, cx);
        } else {
            let now = self.moment(window);
            if let Some(search) = &mut self.search {
                search.pending = Some((step, now));
                cx.notify();
            }
        }
    }

    fn moment(&self, window: &Window) -> Moment {
        Moment {
            version: self.document.version(),
            selection: self.document.selection(),
            focused: self.focus_handle.is_focused(window),
        }
    }

    pub fn end_find(&mut self, cx: &mut Context<Self>) {
        if self.search.take().is_some() {
            cx.notify();
        }
    }

    /// The find bar's count, once there is something to count.
    pub fn find_label(&self) -> Option<String> {
        let selection = self.document.selection().range();
        self.shown_matches()
            .map(|matches| matches.label(&selection))
    }

    pub fn find_count(&self) -> usize {
        self.shown_matches().map_or(0, Matches::len)
    }

    /// Matches to draw: the latest results, unless the query is empty.
    fn shown_matches(&self) -> Option<&Matches> {
        let search = self.search.as_ref().filter(|s| !s.query.is_empty())?;
        search.found.as_ref().map(|found| &found.matches)
    }

    /// The selection, when it is one of the shown matches.
    fn current_match(&self) -> Option<Range<usize>> {
        let selection = self.document.selection().range();
        self.shown_matches()?.index_of(&selection)?;
        Some(selection)
    }

    /// The results, if they are for the current query and document version.
    fn current_results(&self) -> Option<&Matches> {
        let search = self.search.as_ref()?;
        let found = search.found.as_ref()?;
        (found.query == search.query && found.version == self.document.version())
            .then_some(&found.matches)
    }

    fn select_match(&mut self, step: FindStep, cx: &mut Context<Self>) {
        let Some(matches) = self.current_results() else {
            return;
        };
        let selection = self.document.selection().range();
        let ix = match step {
            FindStep::FromSelection => matches.next(selection.start),
            FindStep::Next => matches.next(selection.end),
            FindStep::Previous => matches.previous(selection.start),
        };
        if let Some(range) = ix.and_then(|ix| matches.get(ix)) {
            self.apply(cx, |doc| {
                doc.set_selection(Selection {
                    anchor: range.start,
                    head: range.end,
                })
            });
        }
    }

    /// Start a background search if the results are stale and none is
    /// running for this version.
    fn sync_search(&mut self, window: &Window, cx: &mut Context<Self>) {
        if self.current_results().is_some() {
            return;
        }
        let version = self.document.version();
        let Some(search) = &mut self.search else {
            return;
        };
        if search.running.as_ref().is_some_and(|(v, _)| *v == version) {
            return;
        }
        let buffer = self.document.buffer().clone();
        let query = search.query.clone();
        let task = cx.spawn_in(window, async move |this, cx| {
            let found = cx
                .background_spawn(async move {
                    let matches = Matches::find(&buffer, &query);
                    Found {
                        query,
                        version,
                        matches,
                    }
                })
                .await;
            this.update_in(cx, |editor, window, cx| editor.found(found, window, cx))
                .ok();
        });
        search.running = Some((version, task));
    }

    fn found(&mut self, found: Found, window: &Window, cx: &mut Context<Self>) {
        let now = self.moment(window);
        let Some(search) = &mut self.search else {
            return;
        };
        search.running = None;
        search.found = Some(found);
        search.pending = search.pending.filter(|&(_, asked)| asked == now);
        if self.current_results().is_some()
            && let Some((step, _)) = self.search.as_mut().and_then(|s| s.pending.take())
        {
            self.select_match(step, cx);
        }
        cx.notify();
    }

    // ---- state plumbing --------------------------------------------------

    /// Run `f` against the document, then keep caches in sync.
    fn apply(&mut self, cx: &mut Context<Self>, f: impl FnOnce(&mut Document)) {
        let lines_before = self.document.buffer().line_count();
        let edit_line = self
            .document
            .buffer()
            .line_for_offset(self.document.selection().range().start);
        f(&mut self.document);
        let lines_after = self.document.buffer().line_count();

        // Keep cached heights aligned with their lines so content above the
        // viewport doesn't jump when lines are inserted or removed.
        let at = (edit_line + 1).min(self.line_heights.len());
        if lines_after > lines_before {
            let default = self.default_line_height();
            self.line_heights.splice(
                at..at,
                std::iter::repeat_n(default, lines_after - lines_before),
            );
        } else if lines_before > lines_after {
            let end = (at + lines_before - lines_after).min(self.line_heights.len());
            self.line_heights.drain(at..end);
        }

        self.goal_x = None;
        self.autoscroll = true;
        self.changed(cx);
    }

    fn changed(&mut self, cx: &mut Context<Self>) {
        self.refresh_highlights();
        self.pause_blink(cx);
        cx.emit(EditorEvent::Changed);
        cx.notify();
    }

    fn sync_keyboard(&mut self, window: &Window, cx: &mut Context<Self>) {
        let has_keyboard = self.has_keyboard_in(window);
        if has_keyboard != self.has_keyboard {
            self.has_keyboard = has_keyboard;
            self.pause_blink(cx);
            cx.notify();
        }
    }

    fn has_keyboard_in(&self, window: &Window) -> bool {
        window.is_window_active() && self.focus_handle.is_focused(window)
    }

    fn pause_blink(&mut self, cx: &mut Context<Self>) {
        self.cursor_visible = true;
        self.blink_epoch += 1;
        if !self.has_keyboard || !self.document.selection().range().is_empty() {
            self._blink_task = None;
            return;
        }
        let epoch = self.blink_epoch;
        self._blink_task = Some(cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor().timer(CURSOR_BLINK).await;
                let keep_going = this.update(cx, |editor, cx| {
                    if editor.blink_epoch != epoch {
                        return false;
                    }
                    editor.cursor_visible = !editor.cursor_visible;
                    cx.notify();
                    true
                });
                if !matches!(keep_going, Ok(true)) {
                    break;
                }
            }
        }));
    }

    fn default_line_height(&self) -> Pixels {
        px(fonts::BODY_SIZE * fonts::LINE_HEIGHT)
    }

    fn refresh_highlights(&mut self) {
        let version = self.document.version();
        if self.highlights_version != Some(version) {
            (self.highlights, self.structure) = markdown::analyze(&self.document.text());
            self.highlights_version = Some(version);
            #[cfg(test)]
            {
                self.parses += 1;
            }
        }
    }

    #[cfg(test)]
    pub fn parses(&self) -> usize {
        self.parses
    }

    pub fn outline(&self) -> &[OutlineItem] {
        &self.structure.headings
    }

    fn live(&self) -> Live<'_> {
        Live::new(self.document.buffer(), &self.highlights, &self.structure)
    }

    // ---- motions that need layout ---------------------------------------

    fn laid_line_for_offset(&self, offset: usize) -> Option<&LaidLine> {
        let layout = self.layout.as_ref()?;
        layout
            .lines
            .iter()
            .find(|l| offset >= l.start && offset <= l.start + l.len)
    }

    /// Window-space top-left of the caret at `offset`, if on screen.
    fn caret_position(&self, offset: usize) -> Option<(Point<Pixels>, Pixels)> {
        let line = self.laid_line_for_offset(offset)?;
        let pos = line
            .wrapped
            .position_for_index(line.display_ix(offset - line.start), line.line_height)?;
        Some((line.origin + pos, line.line_height))
    }

    fn index_for_point(&self, position: Point<Pixels>) -> usize {
        let Some(layout) = self.layout.as_ref() else {
            return 0;
        };
        let (Some(first), Some(last)) = (layout.lines.first(), layout.lines.last()) else {
            return self.document.buffer().len();
        };
        if position.y < first.origin.y && layout.first_line_ix == 0 {
            return 0;
        }
        if position.y >= last.origin.y + last.height && last.is_last {
            return self.document.buffer().len();
        }
        // Collapsed lines have no height and can't be hit.
        let line = layout
            .lines
            .iter()
            .find(|l| l.height > px(0.) && position.y < l.origin.y + l.height)
            .unwrap_or(last);
        let local_y =
            (position.y - line.origin.y).clamp(px(0.), (line.height - px(1.)).max(px(0.)));
        let local = point(position.x - line.origin.x, local_y);
        if let Some(LiveLine::Grid(row)) = &line.live {
            return row.index_for_point(local);
        }
        let (ix, past_end) = match line
            .wrapped
            .closest_index_for_position(local, line.line_height)
        {
            Ok(ix) => (ix, false),
            Err(ix) => (ix, true),
        };
        match &line.live {
            // Past the end of the drawn text, land after any hidden closing
            // markup too.
            Some(LiveLine::Mapped { map, .. }) if past_end && ix >= map.text.len() => {
                line.start + line.len
            }
            Some(LiveLine::Mapped { map, .. }) => line.start + map.to_buffer(ix).min(line.len),
            Some(_) => line.start,
            None => line.start + ix.min(line.len),
        }
    }

    /// Buffer range of the task checkbox drawn under `position`.
    fn task_box_at(&self, position: Point<Pixels>) -> Option<Range<usize>> {
        let layout = self.layout.as_ref()?;
        if layout.version != self.document.version() {
            return None;
        }
        let line = layout
            .lines
            .iter()
            .find(|l| position.y >= l.origin.y && position.y < l.origin.y + l.height)?;
        let Some(LiveLine::Mapped {
            map,
            task: Some(task),
        }) = &line.live
        else {
            return None;
        };
        let ix = line
            .wrapped
            .index_for_position(position - line.origin, line.line_height)
            .ok()?;
        let shown = map.to_display(task.range.start)..map.to_display(task.range.end);
        shown
            .contains(&ix)
            .then(|| line.start + task.range.start..line.start + task.range.end)
    }

    fn move_vertically(&mut self, down: bool, extend: bool, cx: &mut Context<Self>) {
        let head = self.document.selection().head;
        let target = self.caret_position(head).and_then(|(pos, line_height)| {
            let layout = self.layout.as_ref()?;
            let goal_x = self.goal_x.unwrap_or(pos.x);
            let y = if down {
                pos.y + line_height + px(1.)
            } else {
                pos.y - px(1.)
            };
            let first = layout.lines.first()?;
            let last = layout.lines.last()?;
            // Target row is off-screen: fall back to logical motion.
            if (y < first.origin.y && layout.first_line_ix > 0)
                || (y >= last.origin.y + last.height && !last.is_last)
            {
                return None;
            }
            Some((self.index_for_point(point(goal_x, y)), goal_x))
        });

        let (offset, goal_x) = target.unwrap_or_else(|| {
            let buffer = self.document.buffer();
            let line = buffer.line_for_offset(head);
            let col = head - buffer.line_range(line).start;
            let target_line = if down {
                (line + 1).min(buffer.line_count() - 1)
            } else {
                line.saturating_sub(1)
            };
            let range = buffer.line_range(target_line);
            let offset = if down && line == target_line {
                buffer.len()
            } else if !down && line == 0 {
                0
            } else {
                buffer.clip(range.start + col.min(range.len()))
            };
            (offset, self.goal_x.unwrap_or(px(0.)))
        });

        self.apply(cx, |doc| doc.move_to(offset, extend));
        self.goal_x = Some(goal_x);
    }

    // ---- mouse -----------------------------------------------------------

    fn on_mouse_down(
        &mut self,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        window.focus(&self.focus_handle);
        // Every click on a box toggles it, so a double click toggles twice
        // rather than selecting a word.
        if !event.modifiers.shift
            && let Some(range) = self.task_box_at(event.position)
        {
            let mark = match self.document.buffer().slice(range.clone()).as_str() {
                "[ ]" => "[x]",
                "[x]" | "[X]" => "[ ]",
                _ => return,
            };
            self.apply(cx, |doc| {
                let selection = doc.selection();
                doc.edit(range, mark, EditKind::Other, selection);
            });
            self.autoscroll = false;
            return;
        }
        let version = self.document.version();
        let offset = match self.last_press {
            Some(press)
                if event.click_count > 1
                    && press.version == version
                    && (event.position.x - press.position.x).abs() <= PRESS_SLOP
                    && (event.position.y - press.position.y).abs() <= PRESS_SLOP =>
            {
                press.offset
            }
            _ => self.index_for_point(event.position),
        };
        if event.click_count <= 1 {
            self.last_press = Some(Press {
                position: event.position,
                offset,
                version,
            });
        }
        match event.click_count {
            2 => {
                let word = self.document.buffer().word_range_at(offset);
                self.apply(cx, |doc| {
                    doc.set_selection(Selection {
                        anchor: word.start,
                        head: word.end,
                    })
                });
            }
            3 => {
                let buffer = self.document.buffer();
                let line = buffer.line_for_offset(offset);
                let start = buffer.line_range(line).start;
                let end = if line + 1 < buffer.line_count() {
                    buffer.line_range(line + 1).start
                } else {
                    buffer.len()
                };
                self.apply(cx, |doc| {
                    doc.set_selection(Selection {
                        anchor: start,
                        head: end,
                    })
                });
            }
            _ => {
                self.selecting = true;
                let extend = event.modifiers.shift;
                self.apply(cx, |doc| doc.move_to(offset, extend));
            }
        }
    }

    fn on_mouse_up(&mut self, _: &MouseUpEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.selecting {
            self.selecting = false;
            // Reveal the raw source the selection now touches.
            cx.notify();
        }
    }

    fn on_mouse_move(&mut self, event: &MouseMoveEvent, _: &mut Window, cx: &mut Context<Self>) {
        if self.selecting && event.dragging() {
            let offset = self.index_for_point(event.position);
            self.apply(cx, |doc| doc.move_to(offset, true));
        }
    }

    fn on_scroll(&mut self, event: &ScrollWheelEvent, _: &mut Window, cx: &mut Context<Self>) {
        let delta = event.delta.pixel_delta(self.default_line_height());
        self.scroll_y -= delta.y;
        cx.notify();
    }

    // ---- clipboard -------------------------------------------------------

    fn copy(&mut self, _: &Copy, _: &mut Window, cx: &mut Context<Self>) {
        let text = self.document.selected_text();
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn cut(&mut self, _: &Cut, _: &mut Window, cx: &mut Context<Self>) {
        let text = self.document.selected_text();
        if !text.is_empty() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
            self.apply(cx, |doc| doc.backspace());
        }
    }

    fn paste(&mut self, _: &Paste, _: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = text.replace("\r\n", "\n");
            self.apply(cx, |doc| doc.insert(&text));
        }
    }

    // ---- layout ----------------------------------------------------------

    fn layout(&mut self, bounds: Bounds<Pixels>, window: &mut Window) -> EditorLayout {
        self.refresh_highlights();
        let default_lh = self.default_line_height();
        let wrap_width = (bounds.size.width - PAD_X * 2.)
            .min(px(fonts::MAX_TEXT_WIDTH))
            .max(px(120.));
        let text_x = bounds.left() + (bounds.size.width - wrap_width) / 2.;

        let line_count = self.document.buffer().line_count();
        if wrap_width != self.measured_wrap_width {
            self.line_heights.clear();
            self.measured_wrap_width = wrap_width;
        }
        if !self.selecting {
            self.active_lines = match self.mode {
                ViewMode::Source => 0..0,
                ViewMode::Formatted => {
                    let sel = self.document.selection().range();
                    self.live().active_for_selection(sel)
                }
            };
        }
        self.line_heights.resize(line_count, default_lh);

        let viewport_h = bounds.size.height;
        let top_of = |heights: &[Pixels], line: usize| -> Pixels {
            PAD_TOP + heights[..line].iter().copied().fold(px(0.), |a, b| a + b)
        };

        if let Some(line) = self.scroll_to_line.take() {
            self.scroll_y = top_of(&self.line_heights, line.min(line_count)) - PAD_TOP;
        } else if self.autoscroll {
            let line = self
                .document
                .buffer()
                .line_for_offset(self.document.selection().head);
            let top = top_of(&self.line_heights, line);
            let bottom = top + self.line_heights[line];
            let margin = default_lh * 2.;
            if top - margin < self.scroll_y {
                self.scroll_y = top - margin;
            } else if bottom + margin > self.scroll_y + viewport_h {
                self.scroll_y = bottom + margin - viewport_h;
            }
        }
        self.autoscroll = false;

        let total: Pixels = self.line_heights.iter().copied().fold(px(0.), |a, b| a + b);
        // Allow scrolling the last line up to mid-screen, like a typewriter.
        let max_scroll = (PAD_TOP + total + viewport_h / 2. - viewport_h).max(px(0.));
        self.scroll_y = self.scroll_y.clamp(px(0.), max_scroll);

        let mut ix = 0;
        let mut y = PAD_TOP;
        while ix < line_count && y + self.line_heights[ix] < self.scroll_y {
            y += self.line_heights[ix];
            ix += 1;
        }
        let first_line_ix = ix;

        let mut lines = Vec::new();
        while ix < line_count && y < self.scroll_y + viewport_h {
            let plan = match self.mode {
                ViewMode::Source => None,
                ViewMode::Formatted => self.live().line(ix, &self.active_lines),
            };
            let (laid, height, live) = match plan {
                None => {
                    let laid = self.shape_line(ix, wrap_width, window);
                    let height = laid.0.size(laid.1).height.max(laid.1);
                    (laid, height, None)
                }
                Some(plan) => self.shape_live_line(ix, &plan, wrap_width, window),
            };
            self.line_heights[ix] = height;
            let range = self.document.buffer().line_range(ix);
            lines.push(LaidLine {
                start: range.start,
                len: range.len(),
                origin: point(text_x, bounds.top() + y - self.scroll_y),
                line_height: laid.1,
                height,
                wrapped: laid.0,
                code_block: laid.2.code_block,
                quote: laid.2.quote,
                is_last: ix + 1 == line_count,
                live,
            });
            y += height;
            ix += 1;
        }

        EditorLayout {
            version: self.document.version(),
            bounds,
            wrap_width,
            lines,
            first_line_ix,
        }
    }

    /// Shape logical line `ix`, returning the wrapped layout, its row height,
    /// and the block style at the start of the line.
    fn shape_line(
        &self,
        ix: usize,
        wrap_width: Pixels,
        window: &mut Window,
    ) -> (WrappedLine, Pixels, markdown::Style) {
        let buffer = self.document.buffer();
        let range = buffer.line_range(ix);
        let text: SharedString = buffer.slice(range.clone()).into();
        let LineFont {
            first,
            style: line_style,
            heading,
            font_size,
            line_height,
        } = self.line_font(&range);

        // Build styled runs for this line, splitting at the IME marked range
        // and at the selected find match, whose text is dark on its solid
        // highlight.
        let mut runs: Vec<TextRun> = Vec::new();
        let marked = self.marked_range.clone();
        let found = self.current_match();
        let inside = |r: &Option<Range<usize>>, w: &[usize]| {
            r.as_ref().is_some_and(|r| w[0] >= r.start && w[1] <= r.end)
        };
        for span in &self.highlights[first..] {
            if span.range.start >= range.end {
                break;
            }
            let start = span.range.start.max(range.start);
            let end = span.range.end.min(range.end);
            let mut cuts = vec![start, end];
            for b in marked.iter().chain(&found).flat_map(|r| [r.start, r.end]) {
                if b > start && b < end {
                    cuts.push(b);
                }
            }
            cuts.sort_unstable();
            for w in cuts.windows(2) {
                if w[1] > w[0] {
                    let mut run =
                        self.text_run(&span.style, heading, w[1] - w[0], inside(&marked, w));
                    if inside(&found, w) {
                        run.color = self.theme.find_current_text;
                    }
                    runs.push(run);
                }
            }
        }
        if runs.is_empty() {
            runs.push(self.text_run(&line_style, heading, 0, false));
        }

        let shaped = window
            .text_system()
            .shape_text(text, font_size, &runs, Some(wrap_width), None)
            .ok()
            .and_then(|lines| lines.into_iter().next())
            .unwrap_or_default();
        (shaped, line_height, line_style)
    }

    /// Font metrics for the line at `range`, from the style at its start.
    fn line_font(&self, range: &Range<usize>) -> LineFont {
        let first = self
            .highlights
            .partition_point(|s| s.range.end <= range.start);
        let style = self
            .highlights
            .get(first)
            .filter(|s| s.range.start <= range.start)
            .map(|s| s.style)
            .unwrap_or_default();

        let heading = if range.is_empty() { 0 } else { style.heading };
        let mut font_size = fonts::BODY_SIZE * fonts::heading_scale(heading);
        let mut line_height_ratio = if heading > 0 {
            1.35
        } else {
            fonts::LINE_HEIGHT
        };
        if style.code_block {
            font_size *= 0.9;
            line_height_ratio = 1.5;
        }
        let font_size = px(font_size);
        LineFont {
            first,
            style,
            heading,
            font_size,
            line_height: font_size * line_height_ratio,
        }
    }

    /// Shape a Formatted-mode line that differs from its source. Returns the
    /// same triple as `shape_line`, plus the line's height and decoration.
    fn shape_live_line(
        &mut self,
        ix: usize,
        plan: &LinePlan,
        wrap_width: Pixels,
        window: &mut Window,
    ) -> (
        (WrappedLine, Pixels, markdown::Style),
        Pixels,
        Option<LiveLine>,
    ) {
        let range = self.document.buffer().line_range(ix);
        let font = self.line_font(&range);
        let empty = |height| {
            (
                (WrappedLine::default(), font.line_height, font.style),
                height,
                None,
            )
        };
        match plan.kind {
            LineKind::Collapsed => empty(px(0.)),
            LineKind::Rule => {
                let line_height = self.default_line_height();
                (
                    (WrappedLine::default(), line_height, font.style),
                    line_height,
                    Some(LiveLine::Rule),
                )
            }
            LineKind::TableRow { table, row } => {
                let Some(row) = self.grid_row(table, row, wrap_width, window) else {
                    return empty(px(0.));
                };
                let height = row.height();
                let live = Some(LiveLine::Grid(Rc::new(row)));
                (
                    (WrappedLine::default(), font.line_height, font.style),
                    height,
                    live,
                )
            }
            LineKind::Text => {
                let source = self.document.buffer().slice(range.clone());
                let map = DisplayLine::new(&source, &plan.replace);
                let mut runs = Vec::new();
                for segment in &map.segments {
                    let start = range.start + segment.buffer.start;
                    let end = range.start + segment.buffer.end;
                    let spans = self.highlights[font.first..]
                        .iter()
                        .skip_while(|s| s.range.end <= start)
                        .take_while(|s| s.range.start < end);
                    if segment.substituted {
                        if let Some(span) = spans.into_iter().next()
                            && !segment.display.is_empty()
                        {
                            runs.push(self.text_run(
                                &span.style,
                                font.heading,
                                segment.display.len(),
                                false,
                            ));
                        }
                        continue;
                    }
                    for span in spans {
                        let len = span.range.end.min(end) - span.range.start.max(start);
                        runs.push(self.text_run(&span.style, font.heading, len, false));
                    }
                }
                if runs.is_empty() {
                    runs.push(self.text_run(&font.style, font.heading, 0, false));
                }
                let wrapped = window
                    .text_system()
                    .shape_text(
                        map.text.clone().into(),
                        font.font_size,
                        &runs,
                        Some(wrap_width),
                        None,
                    )
                    .ok()
                    .and_then(|lines| lines.into_iter().next())
                    .unwrap_or_default();
                let height = wrapped.size(font.line_height).height.max(font.line_height);
                let live = Some(LiveLine::Mapped {
                    map: Rc::new(map),
                    task: plan.task.clone(),
                });
                ((wrapped, font.line_height, font.style), height, live)
            }
        }
    }

    /// Lay out one row of a table grid. The delimiter row has no grid row;
    /// it collapses into the border under the header.
    fn grid_row(
        &mut self,
        table_ix: usize,
        row: TableRow,
        wrap_width: Pixels,
        window: &mut Window,
    ) -> Option<GridRow> {
        let columns = self.table_columns(table_ix, wrap_width, window)?;
        let table = &self.structure.tables[table_ix];
        let (cells, header) = match row {
            TableRow::Head => (&table.head, true),
            TableRow::Body(r) => (table.rows.get(r)?, false),
            TableRow::Delimiter => return None,
        };
        let last = match row {
            TableRow::Body(r) => r + 1 == table.rows.len(),
            _ => table.rows.is_empty(),
        };
        let font_size = px(fonts::BODY_SIZE);
        let buffer = self.document.buffer();
        let cells = cells
            .iter()
            .zip(&columns.columns)
            .enumerate()
            .map(|(col, (cell, &(_, width)))| {
                let runs = self.cell_runs(&cell.content, header);
                let text = window
                    .text_system()
                    .shape_text(
                        cell.content.text.clone().into(),
                        font_size,
                        &runs,
                        Some((width - CELL_PAD_X * 2.).max(px(1.))),
                        None,
                    )
                    .ok()
                    .and_then(|lines| lines.into_iter().next())
                    .unwrap_or_default();
                let raw = buffer.slice(cell.range.clone());
                let lead = raw.len() - raw.trim_start_matches(['|', ' ', '\t']).len();
                let trimmed = raw[lead..].trim_end_matches(['|', ' ', '\t']);
                let start = cell.range.start + lead;
                GridCell {
                    text,
                    align: match table.align.get(col) {
                        Some(Align::Center) => TextAlign::Center,
                        Some(Align::Right) => TextAlign::Right,
                        _ => TextAlign::Left,
                    },
                    source: start..start + trimmed.len(),
                    plain: trimmed == cell.content.text,
                }
            })
            .collect();
        Some(GridRow {
            columns,
            cells,
            header,
            last,
            line_height: font_size * CELL_LINE_HEIGHT,
        })
    }

    /// Columns sized to their widest cell, then fitted to the text column.
    fn table_columns(
        &mut self,
        table_ix: usize,
        wrap_width: Pixels,
        window: &mut Window,
    ) -> Option<Rc<TableColumns>> {
        let table = self.structure.tables.get(table_ix)?;
        let key = table.content_hash;
        if let Some(widths) = self.table_columns.get_mut(&key) {
            if widths.fitted.0 != wrap_width {
                widths.fitted = (wrap_width, fit_columns(&widths.natural, wrap_width));
            }
            return Some(widths.fitted.1.clone());
        }
        let mut natural = vec![px(0.); table.head.len()];
        let rows =
            std::iter::once((&table.head, true)).chain(table.rows.iter().map(|row| (row, false)));
        for (row, header) in rows {
            for (col, cell) in row.iter().enumerate() {
                let runs = self.cell_runs(&cell.content, header);
                let width = window
                    .text_system()
                    .shape_text(
                        cell.content.text.clone().into(),
                        px(fonts::BODY_SIZE),
                        &runs,
                        None,
                        None,
                    )
                    .ok()
                    .and_then(|lines| lines.into_iter().next())
                    .map_or(px(0.), |line| line.width());
                natural[col] = natural[col].max(width.ceil() + CELL_PAD_X * 2.);
            }
        }
        let columns = fit_columns(&natural, wrap_width);
        // Edits inside tables leave stale layouts behind; bound them.
        if self.table_columns.len() >= TABLE_COLUMNS_CACHE {
            self.table_columns.clear();
        }
        self.table_columns.insert(
            key,
            TableWidths {
                natural,
                fitted: (wrap_width, columns.clone()),
            },
        );
        Some(columns)
    }

    fn cell_runs(&self, content: &Inline, header: bool) -> Vec<TextRun> {
        let mut runs: Vec<TextRun> = content
            .runs
            .iter()
            .map(|run| {
                let mut style = run.style;
                style.strong |= header;
                self.text_run(&style, 0, run.len, false)
            })
            .collect();
        if runs.is_empty() {
            runs.push(self.text_run(&markdown::Style::default(), 0, 0, false));
        }
        runs
    }

    fn text_run(&self, style: &markdown::Style, heading: u8, len: usize, marked: bool) -> TextRun {
        let theme = &self.theme;
        let mono = style.code || style.code_block;
        let mut f = font(if mono { fonts::MONO } else { fonts::BODY });
        if heading > 0 {
            f.weight = FontWeight::BOLD;
        } else if style.strong {
            f.weight = FontWeight::SEMIBOLD;
        }
        if style.emphasis {
            f.style = FontStyle::Italic;
        }

        let color = if style.syntax {
            theme.syntax
        } else if style.list_marker {
            theme.accent
        } else if heading > 0 {
            theme.heading
        } else if style.link {
            theme.link
        } else if style.meta {
            theme.meta
        } else if mono {
            theme.code_text
        } else if style.quote {
            theme.quote
        } else if style.html {
            theme.text_muted
        } else {
            theme.text
        };

        let underline = if marked {
            Some(UnderlineStyle {
                color: Some(theme.text),
                thickness: px(1.),
                wavy: false,
            })
        } else if style.link && !style.syntax {
            Some(UnderlineStyle {
                color: Some(theme.link.opacity(0.4)),
                thickness: px(1.),
                wavy: false,
            })
        } else {
            None
        };

        TextRun {
            len,
            font: f,
            color,
            background_color: (style.code && !style.code_block).then_some(theme.code_background),
            underline,
            strikethrough: style.strikethrough.then_some(StrikethroughStyle {
                thickness: px(1.),
                color: Some(theme.text_muted),
            }),
        }
    }

    /// The caret shows only with the keyboard and no selection. The selection
    /// grays out without the keyboard, like other macOS text views. Find
    /// highlights keep their colors either way.
    fn selection_look(&self, window: &Window) -> SelectionLook {
        let has_keyboard = self.has_keyboard_in(window);
        SelectionLook {
            caret: has_keyboard
                && self.cursor_visible
                && self.document.selection().range().is_empty(),
            color: if has_keyboard {
                self.theme.selection
            } else {
                self.theme.selection_inactive
            },
        }
    }

    /// Quads for the selection highlight, one per visual row. A selected
    /// find match is drawn by `match_quads` instead.
    fn selection_quads(&self, layout: &EditorLayout, color: Hsla) -> Vec<PaintQuad> {
        let sel = self.document.selection().range();
        let mut quads = Vec::new();
        if sel.is_empty() || self.current_match().is_some() {
            return quads;
        }
        for line in &layout.lines {
            let line_end = line.start + line.len;
            if sel.end < line.start || sel.start > line_end {
                continue;
            }
            let ends = [
                (sel.start.max(line.start), true),
                (sel.end.min(line_end), false),
            ]
            .map(|(offset, leading)| (line.display_ix(offset - line.start), leading));
            let [Some(p0), Some(p1)] = line.positions(&ends)[..] else {
                continue;
            };
            let past_end = sel.end > line_end;
            for bounds in line.row_bounds(p0, p1, layout.wrap_width, past_end) {
                quads.push(fill(bounds, color));
            }
        }
        quads
    }

    /// Quads behind the find matches on screen, the selected match solid.
    /// They hug the glyphs rather than filling the line height. Only matches
    /// on the wrapped rows in view are placed, so a long line with thousands
    /// of matches costs one walk over its glyphs.
    fn match_quads(&self, layout: &EditorLayout) -> Vec<PaintQuad> {
        let Some(matches) = self.shown_matches() else {
            return Vec::new();
        };
        let current = self.current_match();
        let mut quads = Vec::new();
        for line in &layout.lines {
            if matches!(line.live, Some(LiveLine::Rule | LiveLine::Grid(_))) {
                continue;
            }
            let line_end = line.start + line.len;
            let display =
                |offset: usize| line.display_ix(offset.clamp(line.start, line_end) - line.start);
            let shown = line.shown_offsets(layout.bounds.top(), layout.bounds.bottom());
            let in_line = matches.overlapping(line.start..line_end);
            let first = in_line.partition_point(|m| display(m.end) <= *shown.start());
            let last = in_line.partition_point(|m| display(m.start) <= *shown.end());
            let in_view = &in_line[first..last.max(first)];
            let ends: Vec<(usize, bool)> = in_view
                .iter()
                .flat_map(|m| [(display(m.start), true), (display(m.end), false)])
                .collect();
            let points = line.positions(&ends);
            for (found, ends) in in_view.iter().zip(points.as_chunks::<2>().0) {
                let [Some(p0), Some(p1)] = *ends else {
                    continue;
                };
                let color = if current.as_ref() == Some(found) {
                    self.theme.find_current
                } else {
                    self.theme.find_match
                };
                for row in line.row_bounds(p0, p1, layout.wrap_width, false) {
                    let bounds = Bounds::new(
                        point(row.origin.x - px(1.), row.origin.y + row.size.height * 0.1),
                        size(row.size.width + px(2.), row.size.height * 0.8),
                    );
                    quads.push(fill(bounds, color).corner_radii(px(3.)));
                }
            }
        }
        quads
    }
}

impl Focusable for Editor {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl EntityInputHandler for Editor {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let buffer = self.document.buffer();
        let range =
            buffer.offset_from_utf16(range_utf16.start)..buffer.offset_from_utf16(range_utf16.end);
        actual_range
            .replace(buffer.offset_to_utf16(range.start)..buffer.offset_to_utf16(range.end));
        Some(buffer.slice(range))
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let buffer = self.document.buffer();
        let sel = self.document.selection();
        let range = sel.range();
        Some(UTF16Selection {
            range: buffer.offset_to_utf16(range.start)..buffer.offset_to_utf16(range.end),
            reversed: sel.reversed(),
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        let buffer = self.document.buffer();
        self.marked_range
            .as_ref()
            .map(|r| buffer.offset_to_utf16(r.start)..buffer.offset_to_utf16(r.end))
    }

    fn unmark_text(&mut self, _: &mut Window, _: &mut Context<Self>) {
        self.marked_range = None;
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let buffer = self.document.buffer();
        let range = range_utf16
            .map(|r| buffer.offset_from_utf16(r.start)..buffer.offset_from_utf16(r.end))
            .or(self.marked_range.take());
        self.marked_range = None;
        self.apply(cx, |doc| {
            if let Some(range) = range {
                doc.set_selection(Selection {
                    anchor: range.start,
                    head: range.end,
                });
            }
            if text == "\n" {
                doc.newline();
            } else {
                doc.insert(text);
            }
        });
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        new_selected_range_utf16: Option<Range<usize>>,
        _: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let buffer = self.document.buffer();
        let range = range_utf16
            .map(|r| buffer.offset_from_utf16(r.start)..buffer.offset_from_utf16(r.end))
            .or(self.marked_range.clone())
            .unwrap_or_else(|| self.document.selection().range());
        self.apply(cx, |doc| {
            doc.set_selection(Selection {
                anchor: range.start,
                head: range.end,
            });
            doc.insert(text);
            if let Some(sel) = new_selected_range_utf16 {
                let base = doc.buffer().offset_to_utf16(range.start);
                let anchor = doc.buffer().offset_from_utf16(base + sel.start);
                let head = doc.buffer().offset_from_utf16(base + sel.end);
                doc.set_selection(Selection { anchor, head });
            }
        });
        self.marked_range = (!text.is_empty()).then(|| range.start..range.start + text.len());
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        _element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let offset = self.document.buffer().offset_from_utf16(range_utf16.start);
        let (pos, line_height) = self.caret_position(offset)?;
        Some(Bounds::new(pos, size(px(1.), line_height)))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let offset = self.index_for_point(point);
        Some(self.document.buffer().offset_to_utf16(offset))
    }
}

impl Render for Editor {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.sync_search(window, cx);
        macro_rules! on {
            ($action:ty, |$doc:ident| $body:expr) => {
                cx.listener(
                    |this: &mut Self, _: &$action, _: &mut Window, cx: &mut Context<Self>| {
                        this.apply(cx, |$doc| {
                            $body;
                        })
                    },
                )
            };
        }

        div()
            .id("editor")
            .key_context("Editor")
            .track_focus(&self.focus_handle)
            .size_full()
            .cursor(CursorStyle::IBeam)
            .on_action(on!(Backspace, |d| d.backspace()))
            .on_action(on!(Delete, |d| d.delete()))
            .on_action(on!(DeleteWordLeft, |d| d.delete_word_left()))
            .on_action(on!(DeleteToLineStart, |d| d.delete_to_line_start()))
            .on_action(on!(Newline, |d| d.newline()))
            .on_action(on!(Tab, |d| d.tab()))
            .on_action(on!(Outdent, |d| d.indent(true)))
            .on_action(on!(Left, |d| d.move_left(false)))
            .on_action(on!(Right, |d| d.move_right(false)))
            .on_action(on!(SelectLeft, |d| d.move_left(true)))
            .on_action(on!(SelectRight, |d| d.move_right(true)))
            .on_action(on!(WordLeft, |d| d.move_word_left(false)))
            .on_action(on!(WordRight, |d| d.move_word_right(false)))
            .on_action(on!(SelectWordLeft, |d| d.move_word_left(true)))
            .on_action(on!(SelectWordRight, |d| d.move_word_right(true)))
            .on_action(on!(LineStart, |d| d.move_line_start(false)))
            .on_action(on!(LineEnd, |d| d.move_line_end(false)))
            .on_action(on!(SelectLineStart, |d| d.move_line_start(true)))
            .on_action(on!(SelectLineEnd, |d| d.move_line_end(true)))
            .on_action(on!(DocStart, |d| d.move_doc_start(false)))
            .on_action(on!(DocEnd, |d| d.move_doc_end(false)))
            .on_action(on!(SelectDocStart, |d| d.move_doc_start(true)))
            .on_action(on!(SelectDocEnd, |d| d.move_doc_end(true)))
            .on_action(on!(SelectAll, |d| d.select_all()))
            .on_action(on!(Undo, |d| d.undo()))
            .on_action(on!(Redo, |d| d.redo()))
            .on_action(on!(Bold, |d| d.toggle_wrap("**")))
            .on_action(on!(Italic, |d| d.toggle_wrap("_")))
            .on_action(on!(Code, |d| d.toggle_wrap("`")))
            .on_action(on!(Strikethrough, |d| d.toggle_wrap("~~")))
            .on_action(on!(Link, |d| d.insert_link()))
            .on_action(on!(Heading1, |d| d.set_heading(1)))
            .on_action(on!(Heading2, |d| d.set_heading(2)))
            .on_action(on!(Heading3, |d| d.set_heading(3)))
            .on_action(on!(Paragraph, |d| d.set_heading(0)))
            .on_action(cx.listener(|this, _: &Up, _, cx| this.move_vertically(false, false, cx)))
            .on_action(cx.listener(|this, _: &Down, _, cx| this.move_vertically(true, false, cx)))
            .on_action(
                cx.listener(|this, _: &SelectUp, _, cx| this.move_vertically(false, true, cx)),
            )
            .on_action(
                cx.listener(|this, _: &SelectDown, _, cx| this.move_vertically(true, true, cx)),
            )
            .on_action(cx.listener(Self::copy))
            .on_action(cx.listener(Self::cut))
            .on_action(cx.listener(Self::paste))
            .on_action(
                cx.listener(|_, _: &ShowCharacterPalette, window, _| {
                    window.show_character_palette()
                }),
            )
            .on_mouse_down(MouseButton::Left, cx.listener(Self::on_mouse_down))
            .on_mouse_up(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_up_out(MouseButton::Left, cx.listener(Self::on_mouse_up))
            .on_mouse_move(cx.listener(Self::on_mouse_move))
            .on_scroll_wheel(cx.listener(Self::on_scroll))
            .child(EditorElement {
                editor: cx.entity(),
            })
    }
}

/// The low-level element that lays out and paints the editor's text.
struct EditorElement {
    editor: Entity<Editor>,
}

impl IntoElement for EditorElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for EditorElement {
    type RequestLayoutState = ();
    type PrepaintState = EditorLayout;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static core::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        let mut style = Style::default();
        style.size.width = relative(1.).into();
        style.size.height = relative(1.).into();
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.editor.update(cx, |editor, _| {
            let layout = editor.layout(bounds, window);
            editor.layout = Some(layout.clone());
            layout
        })
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        layout: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        let editor = self.editor.read(cx);
        let focus_handle = editor.focus_handle.clone();
        let theme = editor.theme.clone();
        let look = editor.selection_look(window);
        let selection_quads = editor.selection_quads(layout, look.color);
        let match_quads = editor.match_quads(layout);
        let caret = look
            .caret
            .then(|| editor.caret_position(editor.document.selection().head))
            .flatten();

        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.editor.clone()),
            cx,
        );

        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            // Block decorations: code block bands and quote bars.
            for line in &layout.lines {
                if line.code_block {
                    let band = Bounds::new(
                        point(line.origin.x - px(14.), line.origin.y),
                        size(layout.wrap_width + px(28.), line.height),
                    );
                    window.paint_quad(fill(band, theme.code_background));
                }
                if line.quote {
                    let bar = Bounds::new(
                        point(line.origin.x - px(16.), line.origin.y),
                        size(px(3.), line.height),
                    );
                    window.paint_quad(fill(bar, theme.border));
                }
                match &line.live {
                    Some(LiveLine::Rule) => {
                        let rule = Bounds::new(
                            point(line.origin.x, line.origin.y + line.height / 2.),
                            size(layout.wrap_width, px(1.)),
                        );
                        window.paint_quad(fill(rule, theme.border));
                    }
                    Some(LiveLine::Grid(row)) => {
                        paint_grid_row(row, line.origin, line.height, &theme, window, cx)
                    }
                    _ => {}
                }
            }

            for quad in selection_quads.into_iter().chain(match_quads) {
                window.paint_quad(quad);
            }

            for line in &layout.lines {
                line.wrapped
                    .paint(
                        line.origin,
                        line.line_height,
                        TextAlign::Left,
                        None,
                        window,
                        cx,
                    )
                    .ok();
            }

            if let Some((pos, line_height)) = caret {
                let caret_h = (line_height * 0.8).min(line_height);
                let caret_y = pos.y + (line_height - caret_h) / 2.;
                window.paint_quad(fill(
                    Bounds::new(point(pos.x - px(1.), caret_y), size(px(2.), caret_h)),
                    theme.cursor,
                ));
            }
        });
    }
}

fn paint_grid_row(
    row: &GridRow,
    origin: Point<Pixels>,
    height: Pixels,
    theme: &Theme,
    window: &mut Window,
    cx: &mut App,
) {
    let width = row.columns.width;
    let line = |bounds| fill(bounds, theme.border);
    if row.header {
        window.paint_quad(fill(
            Bounds::new(origin, size(width, height)),
            theme.code_background,
        ));
    }
    window.paint_quad(line(Bounds::new(origin, size(width, px(1.)))));
    if row.last {
        window.paint_quad(line(Bounds::new(
            point(origin.x, origin.y + height - px(1.)),
            size(width, px(1.)),
        )));
    }
    for &(x, _) in &row.columns.columns {
        window.paint_quad(line(Bounds::new(
            point(origin.x + x, origin.y),
            size(px(1.), height),
        )));
    }
    window.paint_quad(line(Bounds::new(
        point(origin.x + width - px(1.), origin.y),
        size(px(1.), height),
    )));
    for (cell, &(x, w)) in row.cells.iter().zip(&row.columns.columns) {
        let at = point(origin.x + x + CELL_PAD_X, origin.y + CELL_PAD_Y);
        let bounds = Bounds::new(at, size(w - CELL_PAD_X * 2., height));
        cell.text
            .paint(at, row.line_height, cell.align, Some(bounds), window, cx)
            .ok();
    }
}

/// Shrink `natural` column widths to fit `wrap_width`, giving the narrow
/// columns their full width first.
fn fit_columns(natural: &[Pixels], wrap_width: Pixels) -> Rc<TableColumns> {
    let mut widths = natural.to_vec();
    let total: Pixels = natural.iter().copied().fold(px(0.), |a, b| a + b);
    if total > wrap_width {
        let mut order: Vec<usize> = (0..natural.len()).collect();
        order.sort_by(|&a, &b| natural[a].partial_cmp(&natural[b]).unwrap());
        let mut remaining = wrap_width;
        for (done, &col) in order.iter().enumerate() {
            let share = remaining / (order.len() - done) as f32;
            widths[col] = natural[col].min(share);
            remaining -= widths[col];
        }
    }
    let mut x = px(0.);
    let columns = widths
        .iter()
        .map(|&w| {
            let column = (x, w);
            x += w;
            column
        })
        .collect();
    Rc::new(TableColumns { columns, width: x })
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::hint::black_box;
    use std::time::Duration;

    use gpui::{TestAppContext, VisualTestContext, WindowHandle};

    use super::*;
    use crate::workspace::Workspace;

    fn look(editor: &Entity<Editor>, cx: &mut VisualTestContext) -> SelectionLook {
        cx.update(|window, cx| editor.read(cx).selection_look(window))
    }

    fn redraws_over_blinks(
        editor: &Entity<Editor>,
        blinks: u32,
        cx: &mut VisualTestContext,
    ) -> usize {
        let count = Rc::new(Cell::new(0));
        let counter = count.clone();
        let _observer =
            cx.update(|_, cx| cx.observe(editor, move |_, _| counter.set(counter.get() + 1)));
        cx.executor().advance_clock(CURSOR_BLINK * blinks);
        cx.run_until_parked();
        count.get()
    }

    #[gpui::test]
    async fn caret_blinks_only_while_the_window_has_the_keyboard(cx: &mut TestAppContext) {
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::new(Document::new(), None, window, cx));
        let editor = workspace.read_with(cx, |workspace, _| workspace.editor().clone());
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&editor.focus_handle(cx));
        });
        cx.run_until_parked();
        let theme = editor.read_with(cx, |editor, _| editor.theme.clone());
        assert_eq!(
            look(&editor, cx),
            SelectionLook {
                caret: true,
                color: theme.selection
            }
        );
        assert!(
            redraws_over_blinks(&editor, 4, cx) >= 4,
            "focused window blinks"
        );

        cx.deactivate_window();
        assert_eq!(
            redraws_over_blinks(&editor, 4, cx),
            0,
            "background window stays idle"
        );
        assert_eq!(
            look(&editor, cx),
            SelectionLook {
                caret: false,
                color: theme.selection_inactive
            },
            "background window hides the caret and grays the selection"
        );

        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();
        assert!(
            redraws_over_blinks(&editor, 4, cx) >= 4,
            "blinks again once reactivated"
        );
    }

    #[gpui::test]
    async fn caret_does_not_blink_over_a_selection(cx: &mut TestAppContext) {
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::new(Document::new(), None, window, cx));
        let editor = workspace.read_with(cx, |workspace, _| workspace.editor().clone());
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&editor.focus_handle(cx));
            editor.update(cx, |editor, cx| {
                editor.apply(cx, |doc| {
                    doc.insert("word");
                    doc.select_all();
                })
            });
        });
        cx.run_until_parked();
        assert_eq!(redraws_over_blinks(&editor, 4, cx), 0);
        let theme = editor.read_with(cx, |editor, _| editor.theme.clone());
        assert_eq!(
            look(&editor, cx),
            SelectionLook {
                caret: false,
                color: theme.selection
            },
            "no caret next to a selection"
        );
    }

    #[gpui::test]
    async fn caret_stops_blinking_when_the_editor_loses_focus(cx: &mut TestAppContext) {
        let (workspace, cx) =
            cx.add_window_view(|window, cx| Workspace::new(Document::new(), None, window, cx));
        let editor = workspace.read_with(cx, |workspace, _| workspace.editor().clone());
        cx.update(|window, cx| {
            window.activate_window();
            window.focus(&editor.focus_handle(cx));
        });
        cx.run_until_parked();
        cx.update(|window, _| window.blur());
        cx.run_until_parked();
        assert_eq!(redraws_over_blinks(&editor, 4, cx), 0);
        let theme = editor.read_with(cx, |editor, _| editor.theme.clone());
        assert_eq!(
            look(&editor, cx),
            SelectionLook {
                caret: false,
                color: theme.selection_inactive
            }
        );
    }

    /// A key window on `text` with the editor focused and the app's key
    /// bindings, so keystrokes reach the find bar as they do in the app.
    fn key_window_on(text: &str, cx: &mut TestAppContext) -> (Entity<Editor>, VisualTestContext) {
        cx.update(crate::bind_keys);
        let text = text.to_string();
        let handle = cx.add_window(move |window, cx| {
            Workspace::new(Document::from_text(&text), None, window, cx)
        });
        let mut cx = VisualTestContext::from_window(handle.into(), cx);
        let editor = handle
            .update(&mut cx, |workspace, window, cx| {
                window.activate_window();
                window.focus(&workspace.editor().focus_handle(cx));
                workspace.editor().clone()
            })
            .unwrap();
        cx.run_until_parked();
        (editor, cx)
    }

    /// The colors the editor paints behind the text, by theme name: the
    /// selection first, then the find highlights.
    fn painted_highlights(
        editor: &Entity<Editor>,
        cx: &mut VisualTestContext,
    ) -> Vec<&'static str> {
        cx.update(|window, cx| {
            let editor = editor.read(cx);
            let layout = editor.layout.as_ref().unwrap();
            let theme = &editor.theme;
            let names = [
                (theme.selection, "selection"),
                (theme.selection_inactive, "selection_inactive"),
                (theme.find_match, "find_match"),
                (theme.find_current, "find_current"),
            ];
            editor
                .selection_quads(layout, editor.selection_look(window).color)
                .into_iter()
                .chain(editor.match_quads(layout))
                .map(|quad| {
                    names
                        .iter()
                        .find(|(color, _)| quad.background == (*color).into())
                        .map_or("other", |(_, name)| *name)
                })
                .collect()
        })
    }

    #[gpui::test]
    async fn find_field_takes_the_caret_and_done_gives_it_back(cx: &mut TestAppContext) {
        let (editor, mut cx) = key_window_on("Some text.", cx);
        let cx = &mut cx;
        assert!(look(&editor, cx).caret);
        assert!(redraws_over_blinks(&editor, 4, cx) >= 4, "editor blinks");

        cx.simulate_keystrokes("cmd-f");
        cx.run_until_parked();
        assert_eq!(
            redraws_over_blinks(&editor, 4, cx),
            0,
            "no blinking while the find field has the keyboard"
        );
        assert!(
            !look(&editor, cx).caret,
            "the field's caret is the only one"
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert!(look(&editor, cx).caret, "caret back in the text");
        assert!(
            redraws_over_blinks(&editor, 4, cx) >= 4,
            "blinks again after Done"
        );
    }

    #[gpui::test]
    async fn find_highlights_keep_their_colors_while_the_field_has_the_keyboard(
        cx: &mut TestAppContext,
    ) {
        let (editor, mut cx) = key_window_on("tern and tern", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("tern");
        cx.run_until_parked();
        assert_eq!(
            editor.read_with(cx, |editor, _| editor.document.selection().range()),
            0..4
        );
        assert_eq!(
            painted_highlights(&editor, cx),
            ["find_current", "find_match"],
            "the selected match shows as the current match, not a gray selection"
        );

        cx.deactivate_window();
        assert_eq!(
            painted_highlights(&editor, cx),
            ["find_current", "find_match"],
            "an inactive window keeps the find colors"
        );
        cx.update(|window, _| window.activate_window());
        cx.run_until_parked();

        cx.simulate_keystrokes("cmd-a");
        cx.simulate_input("zzz");
        cx.run_until_parked();
        assert_eq!(
            painted_highlights(&editor, cx),
            ["selection_inactive"],
            "with no match, the editor's selection grays while the field has the keyboard"
        );

        cx.simulate_keystrokes("escape");
        cx.run_until_parked();
        assert_eq!(
            painted_highlights(&editor, cx),
            ["selection"],
            "Done returns the keyboard and the selection's color"
        );
        assert!(!look(&editor, cx).caret, "no caret over a selection");
    }

    fn editor_on(text: &str, cx: &mut TestAppContext) -> WindowHandle<Editor> {
        let document = Document::from_text(text);
        let handle = cx.add_window(|window, cx| Editor::new(document, Theme::light(), window, cx));
        cx.run_until_parked();
        handle
    }

    fn find(query: &str, editor: WindowHandle<Editor>, cx: &mut TestAppContext) {
        editor
            .update(cx, |editor, window, cx| {
                editor.find(query, None, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
    }

    /// A note with an image embedded as `len` bytes of base64 on one line.
    fn inline_image(len: usize) -> String {
        const BASE64: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        let mut seed = 0x2545_f491_4f6c_dd1d_u64;
        let data: String = (0..len)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                BASE64[(seed % 64) as usize] as char
            })
            .collect();
        format!("# Long line\n\n![img](data:image/png;base64,{data})\n\nAfter the image.\n")
    }

    #[gpui::test]
    fn one_walk_positions_match_gpui_at_every_offset(cx: &mut TestAppContext) {
        let editor = editor_on(&"Wrapped text with é, 日本語 and 🦀 in it. ".repeat(60), cx);
        editor
            .read_with(cx, |editor, _| {
                let line = &editor.layout.as_ref().unwrap().lines[0];
                assert!(line.wrapped.wrap_boundaries().len() > 10, "the line wraps");
                let offsets = 0..=line.wrapped.len() + 1;
                let expected: Vec<_> = offsets
                    .clone()
                    .map(|ix| line.wrapped.position_for_index(ix, line.line_height))
                    .collect();
                let trailing: Vec<_> = offsets.clone().map(|ix| (ix, false)).collect();
                assert_eq!(line.positions(&trailing), expected);

                let row_starts: Vec<usize> = line.row_starts().collect();
                let leading_expected: Vec<_> = offsets
                    .clone()
                    .zip(expected)
                    .map(|(ix, at)| match row_starts.iter().position(|&s| s == ix) {
                        Some(row) => Some(point(px(0.), line.line_height * (row + 1) as f32)),
                        None => at,
                    })
                    .collect();
                let leading: Vec<_> = offsets.map(|ix| (ix, true)).collect();
                assert_eq!(line.positions(&leading), leading_expected);
            })
            .unwrap();
    }

    /// A wrapped line of distinct words, and the first word that starts a
    /// row after the first, as a document range.
    fn word_starting_a_row(cx: &mut TestAppContext) -> (WindowHandle<Editor>, Range<usize>) {
        let text: String = (0..400).map(|i| format!("w{i:04} ")).collect();
        let editor = editor_on(&text, cx);
        let word = editor
            .read_with(cx, |editor, _| {
                let line = &editor.layout.as_ref().unwrap().lines[0];
                let start = line.row_starts().next().expect("the line wraps");
                line.start + start..line.start + start + 5
            })
            .unwrap();
        (editor, word)
    }

    /// The wrapped row of the line that the only quad sits on.
    fn only_row(quads: &[PaintQuad], editor: &Editor) -> usize {
        let line = &editor.layout.as_ref().unwrap().lines[0];
        assert_eq!(quads.len(), 1, "one quad, not also a bar on the row above");
        ((quads[0].bounds.center().y - line.origin.y) / line.line_height) as usize
    }

    #[gpui::test]
    fn a_match_that_starts_a_row_is_drawn_only_on_that_row(cx: &mut TestAppContext) {
        let (editor, word) = word_starting_a_row(cx);
        let query = editor
            .read_with(cx, |editor, _| {
                editor.document.text()[word.clone()].to_string()
            })
            .unwrap();
        find(&query, editor, cx);
        editor
            .read_with(cx, |editor, _| {
                let quads = editor.match_quads(editor.layout.as_ref().unwrap());
                assert_eq!(only_row(&quads, editor), 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_selection_that_starts_a_row_is_drawn_only_on_that_row(cx: &mut TestAppContext) {
        let (editor, word) = word_starting_a_row(cx);
        editor
            .update(cx, |editor, _, cx| {
                editor.document.set_selection(Selection {
                    anchor: word.start,
                    head: word.end,
                });
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        editor
            .read_with(cx, |editor, _| {
                let quads =
                    editor.selection_quads(editor.layout.as_ref().unwrap(), editor.theme.selection);
                assert_eq!(only_row(&quads, editor), 1);
            })
            .unwrap();
    }

    #[gpui::test]
    fn find_matches_inside_front_matter_and_highlights_its_glyphs(cx: &mut TestAppContext) {
        let text = "---\ntitle: Hello\n---\n\n# Hello\n\nHello there.\n";
        let editor = editor_on(text, cx);
        editor
            .update(cx, |editor, window, cx| {
                editor.set_view_mode(ViewMode::Formatted, cx);
                editor.find("hello", Some(FindStep::FromSelection), window, cx);
            })
            .unwrap();
        cx.run_until_parked();
        let first_quad = |editor: &Editor| {
            let quads = editor.match_quads(editor.layout.as_ref().unwrap());
            assert_eq!(quads.len(), 3, "one highlight per match");
            quads[0].bounds
        };
        let selected = editor
            .read_with(cx, |editor, _| {
                assert_eq!(editor.find_label().as_deref(), Some("1 of 3"));
                assert_eq!(editor.document.selection().range(), 11..16);
                first_quad(editor)
            })
            .unwrap();

        // With the caret below it, the front matter's fences collapse and its
        // body still shows as written, so the highlight keeps its columns.
        editor
            .update(cx, |editor, _, cx| {
                editor.document.set_selection(Selection {
                    anchor: text.len(),
                    head: text.len(),
                });
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        editor
            .read_with(cx, |editor, _| {
                assert_eq!(editor.find_label().as_deref(), Some("3 matches"));
                let quad = first_quad(editor);
                assert!(quad.top() < selected.top(), "the opening fence collapsed");
                assert_eq!(
                    (quad.left(), quad.right()),
                    (selected.left(), selected.right())
                );
            })
            .unwrap();

        // The selection over the same bytes, drawn once find ends.
        editor
            .update(cx, |editor, _, cx| {
                editor.document.set_selection(Selection {
                    anchor: 11,
                    head: 16,
                });
                editor.end_find(cx);
            })
            .unwrap();
        cx.run_until_parked();
        editor
            .read_with(cx, |editor, _| {
                let selection =
                    editor.selection_quads(editor.layout.as_ref().unwrap(), editor.theme.selection);
                assert_eq!(selection.len(), 1);
                let bounds = selection[0].bounds;
                assert_eq!(bounds.left(), selected.left() + px(1.));
                assert_eq!(bounds.right(), selected.right() - px(1.));
            })
            .unwrap();
    }

    #[gpui::test]
    fn a_long_line_highlights_every_match_in_view_and_places_no_others(cx: &mut TestAppContext) {
        let editor = editor_on(&inline_image(20_000), cx);
        find("a", editor, cx);
        editor
            .update(cx, |editor, _, cx| {
                editor.scroll_y = px(2_000.);
                cx.notify();
            })
            .unwrap();
        cx.run_until_parked();
        editor
            .read_with(cx, |editor, _| {
                let layout = editor.layout.as_ref().unwrap();
                let view = layout.bounds;
                let whole_line = EditorLayout {
                    bounds: Bounds::new(
                        point(view.left(), px(-1e6)),
                        size(view.size.width, px(2e6)),
                    ),
                    ..layout.clone()
                };
                let in_view = |quads: &[PaintQuad]| {
                    quads
                        .iter()
                        .map(|q| q.bounds)
                        .filter(|b| b.intersects(&view))
                        .collect::<Vec<_>>()
                };
                let placed = editor.match_quads(layout);
                let everywhere = editor.match_quads(&whole_line);
                assert!(!in_view(&placed).is_empty());
                assert_eq!(in_view(&placed), in_view(&everywhere));
                let near_view = view.dilate(layout.lines[0].line_height);
                let off_screen = |quads: &[PaintQuad]| {
                    quads
                        .iter()
                        .filter(|q| !q.bounds.intersects(&near_view))
                        .count()
                };
                assert!(off_screen(&everywhere) > 0, "the line runs past the view");
                assert_eq!(off_screen(&placed), 0);
            })
            .unwrap();
    }

    /// CPU time of this thread, so other load on the machine doesn't count.
    fn thread_cpu() -> Duration {
        const CLOCK_THREAD_CPUTIME_ID: u32 = 16;
        unsafe extern "C" {
            fn clock_gettime_nsec_np(clock: u32) -> u64;
        }
        Duration::from_nanos(unsafe { clock_gettime_nsec_np(CLOCK_THREAD_CPUTIME_ID) })
    }

    /// Placing find highlights on a 200 KB line with thousands of one-letter
    /// matches, against one gpui position lookup per match edge. Run in
    /// release:
    ///
    /// cargo test --release -p tern find_highlights_bench -- --ignored --nocapture
    #[gpui::test]
    #[ignore]
    fn find_highlights_bench(cx: &mut TestAppContext) {
        const RUNS: usize = 7;
        let editor = editor_on(&inline_image(200_000), cx);
        find("a", editor, cx);
        editor
            .read_with(cx, |editor, _| {
                let layout = editor.layout.as_ref().unwrap();
                let line = layout.lines.iter().max_by_key(|l| l.len).unwrap();
                let matches = editor
                    .shown_matches()
                    .unwrap()
                    .overlapping(line.start..line.start + line.len);
                let lookups = || {
                    matches
                        .iter()
                        .flat_map(|m| [m.start, m.end])
                        .filter_map(|ix| {
                            let ix = line.display_ix(ix - line.start);
                            line.wrapped.position_for_index(ix, line.line_height)
                        })
                        .count()
                };
                let time = |f: &dyn Fn() -> usize| {
                    let start = thread_cpu();
                    let work = black_box(f());
                    (thread_cpu() - start, work)
                };
                let (mut walk, mut per_edge) = (Vec::new(), Vec::new());
                let (mut quads, mut points) = (0, 0);
                for _ in 0..RUNS {
                    let (t, n) = time(&|| editor.match_quads(black_box(layout)).len());
                    walk.push(t);
                    quads = n;
                    let (t, n) = time(&lookups);
                    per_edge.push(t);
                    points = n;
                }
                let summary = |mut times: Vec<Duration>| {
                    times.sort();
                    format!(
                        "median {:?}, range {:?} to {:?}",
                        times[RUNS / 2],
                        times[0],
                        times[RUNS - 1]
                    )
                };
                println!(
                    "{} bytes on the line, {} matches on it, thread CPU time per call\n\
                     match_quads:            {} quads, {}\n\
                     lookup per match edge:  {} points, {}",
                    line.len,
                    matches.len(),
                    quads,
                    summary(walk),
                    points,
                    summary(per_edge)
                );
            })
            .unwrap();
    }
}
