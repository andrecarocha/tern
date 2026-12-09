//! The find bar: a one-line query field, the match count, previous and next
//! buttons, and Done. The editor owns the matches; the bar owns the query.

use std::ops::Range;

use gpui::{
    Action, App, Bounds, BoxShadow, ClipboardItem, Context, CursorStyle, Element, ElementId,
    ElementInputHandler, Entity, EntityInputHandler, FocusHandle, Focusable, GlobalElementId, Hsla,
    InspectorElementId, IntoElement, LayoutId, MouseButton, PathBuilder, Pixels, Point, ShapedLine,
    SharedString, Style, TextRun, UTF16Selection, UnderlineStyle, Window, canvas, div, fill, font,
    point, prelude::*, px, relative, size,
};
use unicode_segmentation::UnicodeSegmentation;

use crate::editor::{Backspace, Editor, FindStep, Paste, SelectAll, ShowCharacterPalette};
use crate::theme::{Theme, fonts};
use crate::{CloseFind, FindNext, FindPrevious};

const FIND_BAR_HEIGHT: f32 = 36.;
const FIELD_TEXT_SIZE: f32 = 13.;

pub struct FindBar {
    editor: Entity<Editor>,
    theme: Theme,
    focus_handle: FocusHandle,
    query: String,
    /// The whole query is selected, so typing replaces it. Otherwise the
    /// caret sits at the end; the field has no other caret positions.
    all_selected: bool,
    /// IME composition range within `query`.
    marked: Option<Range<usize>>,
    /// The query line as last painted, for placing the IME candidate window.
    painted: Option<(ShapedLine, Point<Pixels>)>,
}

impl FindBar {
    pub fn new(editor: Entity<Editor>, theme: Theme, cx: &mut Context<Self>) -> Self {
        Self {
            editor,
            theme,
            focus_handle: cx.focus_handle(),
            query: String::new(),
            all_selected: false,
            marked: None,
            painted: None,
        }
    }

    pub fn set_theme(&mut self, theme: Theme, cx: &mut Context<Self>) {
        self.theme = theme;
        cx.notify();
    }

    pub fn query(&self) -> &str {
        &self.query
    }

    /// Search for the current query without moving the selection. With
    /// `focus`, also focus the field and select the query, so typing
    /// starts a new one.
    pub fn show(&mut self, focus: bool, window: &mut Window, cx: &mut Context<Self>) {
        if focus {
            window.focus(&self.focus_handle);
            self.all_selected = !self.query.is_empty();
        }
        let query = self.committed_query();
        self.editor
            .update(cx, |editor, cx| editor.find(&query, None, window, cx));
        cx.notify();
    }

    /// The query without text still being composed by an input method, so a
    /// half-typed syllable doesn't flash "No matches".
    fn committed_query(&self) -> String {
        match &self.marked {
            Some(marked) => [&self.query[..marked.start], &self.query[marked.end..]].concat(),
            None => self.query.clone(),
        }
    }

    fn selected_range(&self) -> Range<usize> {
        if self.all_selected {
            0..self.query.len()
        } else {
            self.query.len()..self.query.len()
        }
    }

    /// Replace `range` of the query with `text`, with `marked` the part of
    /// the new query an input method is still composing.
    fn edit(
        &mut self,
        range: Range<usize>,
        text: &str,
        marked: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.query.replace_range(range, text);
        self.marked = marked;
        self.all_selected = false;
        self.search(window, cx);
    }

    /// Search from the selection, so the match grows in place as the query
    /// does.
    fn search(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let query = self.committed_query();
        self.editor.update(cx, |editor, cx| {
            editor.find(&query, Some(FindStep::FromSelection), window, cx)
        });
        cx.notify();
    }

    fn backspace(&mut self, _: &Backspace, window: &mut Window, cx: &mut Context<Self>) {
        let range = if self.all_selected {
            self.selected_range()
        } else {
            let start = self
                .query
                .grapheme_indices(true)
                .next_back()
                .map_or(0, |(ix, _)| ix);
            start..self.query.len()
        };
        if !range.is_empty() {
            self.edit(range, "", None, window, cx);
        }
    }

    fn paste(&mut self, _: &Paste, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = cx.read_from_clipboard().and_then(|item| item.text()) {
            let text = text.replace("\r\n", " ").replace(['\n', '\r'], " ");
            self.edit(self.selected_range(), &text, None, window, cx);
        }
    }

    fn select_all(&mut self, _: &SelectAll, _: &mut Window, cx: &mut Context<Self>) {
        self.all_selected = !self.query.is_empty();
        cx.notify();
    }

    fn copy(&mut self, _: &crate::editor::Copy, _: &mut Window, cx: &mut Context<Self>) {
        if self.all_selected {
            cx.write_to_clipboard(ClipboardItem::new_string(self.query.clone()));
        }
    }

    fn render_field(
        &self,
        label: Option<String>,
        focused: bool,
        cx: &Context<Self>,
    ) -> impl IntoElement {
        let theme = &self.theme;
        div()
            .key_context("FindBar")
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(Self::backspace))
            .on_action(cx.listener(Self::paste))
            .on_action(cx.listener(Self::select_all))
            .on_action(cx.listener(Self::copy))
            .on_action(
                cx.listener(|_, _: &ShowCharacterPalette, window, _| {
                    window.show_character_palette()
                }),
            )
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, window, cx| {
                    window.focus(&this.focus_handle);
                    this.all_selected = false;
                    cx.notify();
                }),
            )
            .cursor(CursorStyle::IBeam)
            .flex_1()
            .min_w(px(140.))
            .max_w(px(440.))
            .h(px(24.))
            .px(px(8.))
            .flex()
            .items_center()
            .gap(px(8.))
            .rounded(px(6.))
            .bg(theme.background)
            .border_1()
            .border_color(if focused { theme.accent } else { theme.border })
            .when(focused, |el| {
                el.shadow(vec![BoxShadow {
                    color: theme.accent.opacity(0.3),
                    offset: point(px(0.), px(0.)),
                    blur_radius: px(0.),
                    spread_radius: px(2.5),
                }])
            })
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .overflow_hidden()
                    .child(QueryLine { bar: cx.entity() }),
            )
            .when_some(label, |el, label| {
                el.child(
                    div()
                        .flex_none()
                        .text_size(px(12.))
                        .text_color(theme.text_secondary)
                        .whitespace_nowrap()
                        .child(label),
                )
            })
    }
}

impl Focusable for FindBar {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for FindBar {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let focused = self.focus_handle.is_focused(window);
        let editor = self.editor.read(cx);
        let label = editor.find_label();
        let can_step = editor.find_count() > 0;
        let theme = &self.theme;

        let step = |id: &'static str, back: bool| {
            let color = if can_step {
                theme.text
            } else {
                theme.text_muted.opacity(0.5)
            };
            div()
                .id(id)
                .w(px(26.))
                .h(px(20.))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(4.))
                .when(can_step, |el| {
                    el.cursor_pointer()
                        .hover(|s| s.bg(theme.background).shadow_sm())
                        .on_click(move |_, window, cx| {
                            let action: Box<dyn Action> = if back {
                                Box::new(FindPrevious)
                            } else {
                                Box::new(FindNext)
                            };
                            window.dispatch_action(action, cx);
                        })
                })
                .child(chevron(back, color))
        };

        div()
            .h(px(FIND_BAR_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .gap(px(8.))
            .px(px(12.))
            .bg(theme.sidebar_background)
            .border_b_1()
            .border_color(theme.border)
            .text_size(px(FIELD_TEXT_SIZE))
            .child(self.render_field(label, focused, cx))
            .child(
                div()
                    .flex_none()
                    .flex()
                    .p(px(2.))
                    .gap(px(2.))
                    .rounded(px(6.))
                    .bg(theme.code_background)
                    .child(step("find-previous", true))
                    .child(step("find-next", false)),
            )
            .child(
                div()
                    .id("find-done")
                    .ml_auto()
                    .flex_none()
                    .h(px(22.))
                    .px(px(12.))
                    .flex()
                    .items_center()
                    .rounded(px(6.))
                    .border_1()
                    .border_color(theme.border)
                    .bg(theme.background)
                    .text_size(px(12.))
                    .text_color(theme.text)
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.hover))
                    .on_click(|_, window, cx| window.dispatch_action(Box::new(CloseFind), cx))
                    .child("Done"),
            )
    }
}

/// A chevron pointing left (`back`) or right, drawn rather than set as text.
fn chevron(back: bool, color: Hsla) -> impl IntoElement {
    canvas(
        |_, _, _| {},
        move |bounds, _, window, _| {
            let c = bounds.center();
            let reach = if back { px(-2.) } else { px(2.) };
            let half = px(4.);
            let mut path = PathBuilder::stroke(px(1.5));
            path.move_to(point(c.x - reach, c.y - half));
            path.line_to(point(c.x + reach, c.y));
            path.line_to(point(c.x - reach, c.y + half));
            if let Ok(path) = path.build() {
                window.paint_path(path, color);
            }
        },
    )
    .size(px(12.))
}

impl EntityInputHandler for FindBar {
    fn text_for_range(
        &mut self,
        range_utf16: Range<usize>,
        actual_range: &mut Option<Range<usize>>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<String> {
        let range =
            from_utf16(&self.query, range_utf16.start)..from_utf16(&self.query, range_utf16.end);
        actual_range.replace(to_utf16(&self.query, range.start)..to_utf16(&self.query, range.end));
        Some(self.query[range].to_string())
    }

    fn selected_text_range(
        &mut self,
        _ignore_disabled_input: bool,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<UTF16Selection> {
        let range = self.selected_range();
        Some(UTF16Selection {
            range: to_utf16(&self.query, range.start)..to_utf16(&self.query, range.end),
            reversed: false,
        })
    }

    fn marked_text_range(&self, _: &mut Window, _: &mut Context<Self>) -> Option<Range<usize>> {
        self.marked
            .as_ref()
            .map(|r| to_utf16(&self.query, r.start)..to_utf16(&self.query, r.end))
    }

    fn unmark_text(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.marked.take().is_some() {
            self.search(window, cx);
        }
    }

    fn replace_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.input_range(range_utf16);
        self.edit(range, text, None, window, cx);
    }

    fn replace_and_mark_text_in_range(
        &mut self,
        range_utf16: Option<Range<usize>>,
        text: &str,
        _new_selected_range_utf16: Option<Range<usize>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let range = self.input_range(range_utf16);
        let marked = (!text.is_empty()).then(|| range.start..range.start + text.len());
        self.edit(range, text, marked, window, cx);
    }

    fn bounds_for_range(
        &mut self,
        range_utf16: Range<usize>,
        element_bounds: Bounds<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<Bounds<Pixels>> {
        let (line, origin) = self.painted.as_ref()?;
        let start = from_utf16(&self.query, range_utf16.start);
        let end = from_utf16(&self.query, range_utf16.end);
        Some(Bounds::from_corners(
            point(origin.x + line.x_for_index(start), element_bounds.top()),
            point(origin.x + line.x_for_index(end), element_bounds.bottom()),
        ))
    }

    fn character_index_for_point(
        &mut self,
        point: Point<Pixels>,
        _: &mut Window,
        _: &mut Context<Self>,
    ) -> Option<usize> {
        let (line, origin) = self.painted.as_ref()?;
        let ix = line
            .closest_index_for_x(point.x - origin.x)
            .min(self.query.len());
        Some(to_utf16(&self.query, ix))
    }
}

impl FindBar {
    /// The byte range an input-method call replaces: the one it names, else
    /// the text being composed, else the selection.
    fn input_range(&self, range_utf16: Option<Range<usize>>) -> Range<usize> {
        range_utf16
            .map(|r| from_utf16(&self.query, r.start)..from_utf16(&self.query, r.end))
            .or(self.marked.clone())
            .unwrap_or_else(|| self.selected_range())
    }
}

fn to_utf16(text: &str, offset: usize) -> usize {
    text[..offset.min(text.len())].encode_utf16().count()
}

fn from_utf16(text: &str, utf16: usize) -> usize {
    let mut units = 0;
    for (ix, c) in text.char_indices() {
        if units >= utf16 {
            return ix;
        }
        units += c.len_utf16();
    }
    text.len()
}

/// The field's text, placeholder, selection and caret. It scrolls so the
/// end of a long query stays in view.
struct QueryLine {
    bar: Entity<FindBar>,
}

struct QueryLayout {
    line: ShapedLine,
    origin: Point<Pixels>,
    selection: Option<Bounds<Pixels>>,
    caret: Option<Bounds<Pixels>>,
}

impl IntoElement for QueryLine {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for QueryLine {
    type RequestLayoutState = ();
    type PrepaintState = QueryLayout;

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
        let bar = self.bar.read(cx);
        let theme = &bar.theme;
        let placeholder = bar.query.is_empty();
        let text: SharedString = if placeholder {
            "Find".into()
        } else {
            bar.query.clone().into()
        };
        let run = |len, underline| TextRun {
            len,
            font: font(fonts::BODY),
            color: if placeholder {
                theme.text_secondary
            } else {
                theme.text
            },
            background_color: None,
            underline,
            strikethrough: None,
        };
        let runs = match bar.marked.clone().filter(|_| !placeholder) {
            Some(marked) => {
                let underline = UnderlineStyle {
                    color: Some(theme.text),
                    thickness: px(1.),
                    wavy: false,
                };
                [
                    run(marked.start, None),
                    run(marked.len(), Some(underline)),
                    run(text.len() - marked.end, None),
                ]
                .into_iter()
                .filter(|run| run.len > 0)
                .collect()
            }
            None => vec![run(text.len(), None)],
        };
        let line = window
            .text_system()
            .shape_line(text, px(FIELD_TEXT_SIZE), &runs, None);

        let caret_x = if placeholder { px(0.) } else { line.width };
        let scroll = (caret_x + px(2.) - bounds.size.width).max(px(0.));
        let origin = point(bounds.left() - scroll, bounds.top());
        let text_height = px(FIELD_TEXT_SIZE * 1.25);
        let text_top = bounds.top() + (bounds.size.height - text_height) / 2.;
        let selection = bar
            .all_selected
            .then(|| Bounds::new(point(origin.x, text_top), size(line.width, text_height)));
        let caret = (bar.focus_handle.is_focused(window) && !bar.all_selected).then(|| {
            Bounds::new(
                point(origin.x + caret_x, text_top),
                size(px(1.5), text_height),
            )
        });
        QueryLayout {
            line,
            origin,
            selection,
            caret,
        }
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
        let (focus_handle, theme) = {
            let bar = self.bar.read(cx);
            (bar.focus_handle.clone(), bar.theme.clone())
        };
        window.handle_input(
            &focus_handle,
            ElementInputHandler::new(bounds, self.bar.clone()),
            cx,
        );
        window.with_content_mask(Some(gpui::ContentMask { bounds }), |window| {
            if let Some(selection) = layout.selection {
                window.paint_quad(fill(selection, theme.selection));
            }
            layout
                .line
                .paint(layout.origin, bounds.size.height, window, cx)
                .ok();
            if let Some(caret) = layout.caret {
                window.paint_quad(fill(caret, theme.cursor));
            }
        });
        let painted = (layout.line.clone(), layout.origin);
        self.bar.update(cx, |bar, _| bar.painted = Some(painted));
    }
}
