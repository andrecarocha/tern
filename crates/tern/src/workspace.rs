//! A document window: transparent titlebar, outline sidebar, editor, and
//! status bar.

use std::path::PathBuf;

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, PromptButton, PromptLevel, Subscription, Task,
    Window, div, prelude::*, px,
};
use tern_core::SaveError;
use tern_core::markdown::{self, OutlineItem, Stats};

use crate::editor::{Editor, EditorEvent, FindStep, ViewMode};
use crate::find_bar::FindBar;
use crate::theme::{Theme, fonts};
use crate::{
    CloseFind, CloseWindow, Find, FindNext, FindPrevious, Minimize, Save, SaveAs, ToggleFullScreen,
    ToggleOutline, ToggleView, Zoom,
};

const TITLEBAR_HEIGHT: f32 = 38.;
const SIDEBAR_WIDTH: f32 = 232.;

/// What a window's save-changes prompt settled on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CloseOutcome {
    /// The document was clean or has been saved.
    NothingToLose,
    /// The user chose Don't Save while the document was at `version`.
    Discard { version: u64 },
    /// The window must stay open.
    Cancel,
}

pub struct Workspace {
    editor: Entity<Editor>,
    find_bar: Entity<FindBar>,
    show_find: bool,
    theme: Theme,
    show_outline: bool,
    outline: Vec<OutlineItem>,
    stats: Stats,
    analyzed_version: Option<u64>,
    /// A save-changes prompt is showing; further close requests are refused
    /// instead of stacking a second sheet.
    close_prompt_open: bool,
    /// The overwrite alert is showing; saves and close requests are refused
    /// instead of stacking a second sheet.
    overwrite_prompt_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(document: tern_core::Document, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = Theme::for_appearance(window.appearance());
        let editor = cx.new(|cx| Editor::new(document, theme.clone(), cx));
        let find_bar = cx.new(|cx| FindBar::new(editor.clone(), theme.clone(), cx));

        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
                EditorEvent::Changed => {
                    this.refresh(window, cx);
                    cx.notify();
                }
            }),
            cx.observe_window_appearance(window, |this, window, cx| {
                this.theme = Theme::for_appearance(window.appearance());
                let theme = this.theme.clone();
                this.find_bar
                    .update(cx, |bar, cx| bar.set_theme(theme.clone(), cx));
                this.editor
                    .update(cx, |editor, cx| editor.set_theme(theme, cx));
                cx.notify();
            }),
        ];

        let weak = cx.entity().downgrade();
        window.on_window_should_close(cx, move |window, cx| {
            weak.update(cx, |this, cx| this.close(window, cx)).is_err()
        });

        let mut this = Self {
            editor,
            find_bar,
            show_find: false,
            theme,
            show_outline: true,
            outline: Vec::new(),
            stats: Stats::default(),
            analyzed_version: None,
            close_prompt_open: false,
            overwrite_prompt_open: false,
            _subscriptions: subscriptions,
        };
        this.refresh(window, cx);
        this
    }

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    /// Recompute outline/stats (only when content changed) and sync the
    /// window title and macOS "edited" dot.
    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let doc = self.editor.read(cx).document();
        if self.analyzed_version != Some(doc.version()) {
            let text = doc.text();
            self.outline = markdown::outline(&text);
            self.stats = markdown::stats(&text);
            self.analyzed_version = Some(doc.version());
        }
        window.set_window_title(&doc.title());
        window.set_window_edited(doc.is_dirty());
    }

    fn save(&mut self, _: &Save, window: &mut Window, cx: &mut Context<Self>) {
        self.save_document(false, window, cx).detach();
    }

    fn save_as(&mut self, _: &SaveAs, window: &mut Window, cx: &mut Context<Self>) {
        self.save_document(true, window, cx).detach();
    }

    /// Save, prompting for a path when needed. Resolves to `true` if saved.
    fn save_document(
        &mut self,
        force_prompt: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<bool> {
        if self.overwrite_prompt_open {
            return Task::ready(false);
        }
        let doc = self.editor.read(cx).document();
        let existing = doc.path().map(|p| p.to_path_buf());

        if let (Some(_), false) = (&existing, force_prompt) {
            let result = match self.editor.update(cx, |e, _| e.document_mut().save()) {
                Err(SaveError::ChangedOnDisk) => return self.confirm_overwrite(window, cx),
                Err(SaveError::Io(err)) => Err(err),
                Ok(()) => Ok(()),
            };
            self.report_save(result, window, cx);
            let saved = !self.editor.read(cx).document().is_dirty();
            return Task::ready(saved);
        }

        let directory = existing
            .as_ref()
            .and_then(|p| p.parent().map(|p| p.to_path_buf()))
            .or_else(dirs_home)
            .unwrap_or_else(|| PathBuf::from("."));
        let suggested = existing
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Untitled.md".into());
        let receiver = cx.prompt_for_new_path(&directory, Some(&suggested));

        cx.spawn_in(window, async move |this, cx| {
            let Ok(Ok(Some(path))) = receiver.await else {
                return false;
            };
            this.update_in(cx, |this, window, cx| {
                let result = this
                    .editor
                    .update(cx, |e, _| e.document_mut().save_as(path));
                let ok = result.is_ok();
                this.report_save(result, window, cx);
                ok
            })
            .unwrap_or(false)
        })
    }

    /// Ask before replacing a file that another app changed since it was
    /// opened or saved. Resolves to `true` if saved.
    fn confirm_overwrite(&mut self, window: &mut Window, cx: &mut Context<Self>) -> Task<bool> {
        let message = format!(
            "“{}” has been changed by another application.",
            self.editor.read(cx).document().title()
        );
        self.overwrite_prompt_open = true;
        // Cancel first leaves no default button, so Return cannot destroy
        // the other app's changes.
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            Some("If you overwrite it, the other application’s changes will be lost."),
            &["Cancel", "Overwrite"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let overwrite = matches!(answer.await, Ok(1));
            this.update_in(cx, |this, window, cx| {
                this.overwrite_prompt_open = false;
                if !overwrite {
                    return false;
                }
                let result = this.editor.update(cx, |e, _| e.document_mut().save_force());
                let saved = result.is_ok();
                this.report_save(result, window, cx);
                saved
            })
            .unwrap_or(false)
        })
    }

    fn report_save(
        &mut self,
        result: std::io::Result<()>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Err(err) = result {
            let answer = window.prompt(
                PromptLevel::Critical,
                "The document could not be saved.",
                Some(&err.to_string()),
                &[PromptButton::ok("OK")],
                cx,
            );
            cx.spawn(async move |_, _| answer.await.ok()).detach();
        }
        self.refresh(window, cx);
        cx.notify();
    }

    fn close_window(&mut self, _: &CloseWindow, window: &mut Window, cx: &mut Context<Self>) {
        self.close(window, cx);
    }

    /// Close the window once [`Self::confirm_close`] allows it.
    fn close(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let confirm = self.confirm_close(window, cx);
        cx.spawn_in(window, async move |_, cx| {
            if confirm.await != CloseOutcome::Cancel {
                cx.update(|window, _| window.remove_window()).ok();
            }
        })
        .detach();
    }

    /// The document's version if it has unsaved changes.
    pub fn unsaved_version(&self, cx: &App) -> Option<u64> {
        let doc = self.editor.read(cx).document();
        doc.is_dirty().then(|| doc.version())
    }

    /// Ask to save unsaved changes, unless a save-changes or overwrite prompt
    /// is already showing, which counts as Cancel.
    pub fn confirm_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<CloseOutcome> {
        let doc = self.editor.read(cx).document();
        if !doc.is_dirty() {
            return Task::ready(CloseOutcome::NothingToLose);
        }
        if self.close_prompt_open || self.overwrite_prompt_open {
            return Task::ready(CloseOutcome::Cancel);
        }
        let version = doc.version();
        let message = format!(
            "Do you want to save the changes you made to “{}”?",
            doc.title()
        );
        self.close_prompt_open = true;
        window.activate_window();
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            Some("Your changes will be lost if you don’t save them."),
            &["Save", "Don’t Save", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| {
            let outcome = match answer.await {
                Ok(0) => {
                    let save = this
                        .update_in(cx, |this, window, cx| this.save_document(false, window, cx));
                    let saved = match save {
                        Ok(saved) => saved.await,
                        Err(_) => false,
                    };
                    if saved {
                        CloseOutcome::NothingToLose
                    } else {
                        CloseOutcome::Cancel
                    }
                }
                Ok(1) => CloseOutcome::Discard { version },
                _ => CloseOutcome::Cancel,
            };
            this.update(cx, |this, _| this.close_prompt_open = false)
                .ok();
            outcome
        })
    }

    /// ⌘F: show the find bar and focus its field, with any earlier query
    /// selected.
    fn find(&mut self, _: &Find, window: &mut Window, cx: &mut Context<Self>) {
        self.show_find = true;
        self.find_bar
            .update(cx, |bar, cx| bar.show(true, window, cx));
        cx.notify();
    }

    /// ⌘G and ⇧⌘G, from the editor or the field. With the bar closed they
    /// reopen it on the last query; with no query they focus the field.
    fn find_step(&mut self, step: FindStep, window: &mut Window, cx: &mut Context<Self>) {
        let has_query = !self.find_bar.read(cx).query().is_empty();
        if !self.show_find || !has_query {
            self.show_find = true;
            self.find_bar
                .update(cx, |bar, cx| bar.show(!has_query, window, cx));
        }
        if has_query {
            self.editor
                .update(cx, |editor, cx| editor.find_step(step, window, cx));
        }
        cx.notify();
    }

    /// Esc in the field, or Done: hide the bar and its highlights, and put
    /// the caret back in the text, keeping the found match selected.
    fn close_find(&mut self, _: &CloseFind, window: &mut Window, cx: &mut Context<Self>) {
        self.show_find = false;
        self.editor.update(cx, |editor, cx| editor.end_find(cx));
        window.focus(&self.editor.focus_handle(cx));
        cx.notify();
    }

    fn set_view_mode(&mut self, mode: ViewMode, window: &mut Window, cx: &mut Context<Self>) {
        self.editor
            .update(cx, |editor, cx| editor.set_view_mode(mode, cx));
        window.focus(&self.editor.focus_handle(cx));
        cx.notify();
    }

    fn render_titlebar(&self, cx: &Context<Self>) -> impl IntoElement {
        let editor = self.editor.read(cx);
        let doc = editor.document();
        let title = if doc.is_dirty() {
            format!("{} — Edited", doc.title())
        } else {
            doc.title()
        };
        div()
            .h(px(TITLEBAR_HEIGHT))
            .flex_none()
            .relative()
            .flex()
            .items_center()
            .justify_center()
            .border_b_1()
            .border_color(self.theme.border)
            .text_size(px(13.))
            .text_color(self.theme.text_muted)
            .child(title)
            .child(
                div()
                    .absolute()
                    .right(px(12.))
                    .top_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .child(self.render_view_switch(editor.view_mode(), cx)),
            )
    }

    fn render_view_switch(&self, current: ViewMode, cx: &Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let segment = |mode: ViewMode, label: &'static str| {
            let active = mode == current;
            div()
                .id(label)
                .px(px(10.))
                .h(px(20.))
                .flex()
                .items_center()
                .rounded(px(4.))
                .text_size(px(12.))
                .cursor_pointer()
                .when(active, |el| {
                    el.bg(theme.background).text_color(theme.text).shadow_sm()
                })
                .when(!active, |el| {
                    el.text_color(theme.text_muted)
                        .hover(|s| s.text_color(theme.text))
                })
                .on_click(
                    cx.listener(move |this, _, window, cx| this.set_view_mode(mode, window, cx)),
                )
                .child(label)
        };
        div()
            .flex()
            .p(px(2.))
            .gap(px(2.))
            .rounded(px(6.))
            .bg(theme.code_background)
            .child(segment(ViewMode::Source, "Source"))
            .child(segment(ViewMode::Formatted, "Formatted"))
    }

    fn render_outline(&self, cx: &Context<Self>) -> impl IntoElement {
        let cursor = self.editor.read(cx).document().selection().head;
        let current = self.outline.iter().rposition(|item| item.offset <= cursor);
        let min_level = self.outline.iter().map(|i| i.level).min().unwrap_or(1);

        div()
            .id("outline")
            .w(px(SIDEBAR_WIDTH))
            .flex_none()
            .h_full()
            .overflow_y_scroll()
            .bg(self.theme.sidebar_background)
            .border_r_1()
            .border_color(self.theme.border)
            .py_3()
            .child(
                div()
                    .px_4()
                    .pb_2()
                    .text_size(px(11.))
                    .text_color(self.theme.text_muted)
                    .child("OUTLINE"),
            )
            .when(self.outline.is_empty(), |el| {
                el.child(
                    div()
                        .px_4()
                        .text_size(px(13.))
                        .text_color(self.theme.syntax)
                        .child("Headings appear here"),
                )
            })
            .children(self.outline.iter().enumerate().map(|(ix, item)| {
                let offset = item.offset;
                let is_current = Some(ix) == current;
                let indent = px(16. + 12. * (item.level - min_level) as f32);
                div()
                    .id(ix)
                    .pl(indent)
                    .pr_3()
                    .py(px(3.))
                    .text_size(px(13.))
                    .overflow_hidden()
                    .whitespace_nowrap()
                    .text_ellipsis()
                    .cursor_pointer()
                    .text_color(if is_current {
                        self.theme.accent
                    } else {
                        self.theme.text
                    })
                    .hover(|s| s.bg(self.theme.hover))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.editor
                            .update(cx, |editor, cx| editor.jump_to(offset, cx));
                        window.focus(&this.editor.focus_handle(cx));
                    }))
                    .child(item.title.clone())
            }))
    }

    fn render_status_bar(&self, cx: &Context<Self>) -> impl IntoElement {
        let (line, col) = self.editor.read(cx).document().cursor_position();
        let words = self.stats.words;
        div()
            .h(px(26.))
            .flex_none()
            .flex()
            .items_center()
            .justify_between()
            .px_4()
            .border_t_1()
            .border_color(self.theme.border)
            .text_size(px(12.))
            .text_color(self.theme.text_muted)
            .child(format!(
                "{words} {} · {} min read",
                if words == 1 { "word" } else { "words" },
                self.stats.reading_minutes()
            ))
            .child(format!("Ln {}, Col {}", line + 1, col + 1))
    }
}

impl Focusable for Workspace {
    fn focus_handle(&self, cx: &App) -> FocusHandle {
        self.editor.focus_handle(cx)
    }
}

impl Render for Workspace {
    fn render(&mut self, _: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        div()
            .size_full()
            .flex()
            .flex_col()
            .bg(self.theme.background)
            .text_color(self.theme.text)
            .font_family(fonts::BODY)
            .on_action(cx.listener(Self::save))
            .on_action(cx.listener(Self::save_as))
            .on_action(cx.listener(Self::close_window))
            .on_action(cx.listener(Self::find))
            .on_action(cx.listener(Self::close_find))
            .on_action(cx.listener(|this, _: &FindNext, window, cx| {
                this.find_step(FindStep::Next, window, cx)
            }))
            .on_action(cx.listener(|this, _: &FindPrevious, window, cx| {
                this.find_step(FindStep::Previous, window, cx)
            }))
            .on_action(cx.listener(|this, _: &ToggleOutline, _, cx| {
                this.show_outline = !this.show_outline;
                cx.notify();
            }))
            .on_action(cx.listener(|this, _: &ToggleView, window, cx| {
                let mode = match this.editor.read(cx).view_mode() {
                    ViewMode::Source => ViewMode::Formatted,
                    ViewMode::Formatted => ViewMode::Source,
                };
                this.set_view_mode(mode, window, cx);
            }))
            .on_action(|_: &Minimize, window, _| window.minimize_window())
            .on_action(|_: &Zoom, window, _| window.zoom_window())
            .on_action(|_: &ToggleFullScreen, window, _| window.toggle_fullscreen())
            .child(self.render_titlebar(cx))
            .when(self.show_find, |el| el.child(self.find_bar.clone()))
            .child(
                div()
                    .flex()
                    .flex_1()
                    .min_h_0()
                    .when(self.show_outline, |el| el.child(self.render_outline(cx)))
                    .child(div().flex_1().min_w_0().h_full().child(self.editor.clone())),
            )
            .child(self.render_status_bar(cx))
    }
}

fn dirs_home() -> Option<PathBuf> {
    std::env::var_os("HOME").map(PathBuf::from)
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use gpui::{Keystroke, TestAppContext, VisualTestContext, WindowHandle};
    use tern_core::Document;

    use super::*;

    fn untitled(cx: &mut TestAppContext) -> WindowHandle<Workspace> {
        cx.add_window(|window, cx| Workspace::new(Document::new(), window, cx))
    }

    fn type_text(handle: WindowHandle<Workspace>, text: &str, cx: &mut TestAppContext) {
        handle
            .update(cx, |workspace, _, cx| {
                workspace
                    .editor()
                    .update(cx, |editor, _| editor.document_mut().insert(text))
            })
            .unwrap();
    }

    fn confirm(handle: WindowHandle<Workspace>, cx: &mut TestAppContext) -> Task<CloseOutcome> {
        let task = handle
            .update(cx, |workspace, window, cx| {
                workspace.confirm_close(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        task
    }

    fn version(handle: WindowHandle<Workspace>, cx: &mut TestAppContext) -> u64 {
        handle
            .read_with(cx, |workspace, cx| {
                workspace.editor().read(cx).document().version()
            })
            .unwrap()
    }

    #[gpui::test]
    async fn clean_document_closes_without_asking(cx: &mut TestAppContext) {
        let handle = untitled(cx);
        let outcome = confirm(handle, cx);
        assert!(!cx.has_pending_prompt());
        assert_eq!(outcome.await, CloseOutcome::NothingToLose);
    }

    #[gpui::test]
    async fn dont_save_discards_the_version_it_was_asked_about(cx: &mut TestAppContext) {
        let handle = untitled(cx);
        type_text(handle, "draft", cx);
        let outcome = confirm(handle, cx);
        let (message, _) = cx.pending_prompt().expect("asks before closing");
        assert!(message.contains("“Untitled”"), "{message}");
        cx.simulate_prompt_answer("Don’t Save");
        let version = version(handle, cx);
        assert_eq!(outcome.await, CloseOutcome::Discard { version });
    }

    #[gpui::test]
    async fn cancel_resolves_to_cancel(cx: &mut TestAppContext) {
        let handle = untitled(cx);
        type_text(handle, "draft", cx);
        let outcome = confirm(handle, cx);
        cx.simulate_prompt_answer("Cancel");
        assert_eq!(outcome.await, CloseOutcome::Cancel);
    }

    #[gpui::test]
    async fn save_writes_the_file_before_closing(cx: &mut TestAppContext) {
        let dir = std::env::temp_dir().join(format!("tern-ws-save-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "").unwrap();
        let document = Document::open(&path).unwrap();
        let handle = cx.add_window(|window, cx| Workspace::new(document, window, cx));
        type_text(handle, "kept", cx);
        let outcome = confirm(handle, cx);
        cx.simulate_prompt_answer("Save");
        assert_eq!(outcome.await, CloseOutcome::NothingToLose);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// `note.md` holding `text`, open in a window.
    fn open_scratch(
        test: &str,
        text: &str,
        cx: &mut TestAppContext,
    ) -> (PathBuf, PathBuf, WindowHandle<Workspace>) {
        let dir = std::env::temp_dir().join(format!("tern-ws-{test}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, text).unwrap();
        let document = Document::open(&path).unwrap();
        let handle = cx.add_window(|window, cx| Workspace::new(document, window, cx));
        (dir, path, handle)
    }

    fn save(handle: WindowHandle<Workspace>, cx: &mut TestAppContext) -> Task<bool> {
        let task = handle
            .update(cx, |workspace, window, cx| {
                workspace.save_document(false, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        task
    }

    fn is_dirty(handle: WindowHandle<Workspace>, cx: &mut TestAppContext) -> bool {
        handle
            .read_with(cx, |workspace, cx| {
                workspace.editor().read(cx).document().is_dirty()
            })
            .unwrap()
    }

    #[gpui::test]
    async fn save_asks_before_overwriting_a_file_changed_on_disk(cx: &mut TestAppContext) {
        let (dir, path, handle) = open_scratch("changed-on-disk", "original\n", cx);
        std::fs::write(&path, "original\nfrom another app\n").unwrap();
        type_text(handle, "mine ", cx);

        let saved = save(handle, cx);
        let (message, _) = cx.pending_prompt().expect("asks before overwriting");
        assert_eq!(
            message,
            "“note.md” has been changed by another application."
        );
        cx.simulate_prompt_answer("Cancel");
        assert!(!saved.await);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "original\nfrom another app\n"
        );
        assert!(is_dirty(handle, cx), "Cancel keeps the edit unsaved");

        let saved = save(handle, cx);
        cx.simulate_prompt_answer("Overwrite");
        assert!(saved.await);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine original\n");
        assert!(!is_dirty(handle, cx));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[gpui::test]
    async fn close_stays_open_when_overwrite_is_cancelled(cx: &mut TestAppContext) {
        let (dir, path, handle) = open_scratch("close-changed-on-disk", "original\n", cx);
        std::fs::write(&path, "from another app\n").unwrap();
        type_text(handle, "mine ", cx);

        let outcome = confirm(handle, cx);
        cx.simulate_prompt_answer("Save");
        cx.run_until_parked();
        let (message, _) = cx.pending_prompt().expect("asks before overwriting");
        assert_eq!(
            message,
            "“note.md” has been changed by another application."
        );
        cx.simulate_prompt_answer("Cancel");
        assert_eq!(outcome.await, CloseOutcome::Cancel);
        assert_eq!(
            std::fs::read_to_string(&path).unwrap(),
            "from another app\n"
        );
        std::fs::remove_dir_all(&dir).ok();
    }

    #[gpui::test]
    async fn save_while_the_overwrite_alert_is_up_shows_no_second_alert(cx: &mut TestAppContext) {
        let (dir, path, handle) = open_scratch("save-during-overwrite", "original\n", cx);
        std::fs::write(&path, "from another app\n").unwrap();
        type_text(handle, "mine ", cx);

        let first = save(handle, cx);
        let second = save(handle, cx);
        cx.simulate_prompt_answer("Overwrite");
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt(), "a second alert was queued");
        assert!(first.await);
        assert!(!second.await);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "mine original\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[gpui::test]
    async fn close_while_the_overwrite_alert_is_up_is_refused(cx: &mut TestAppContext) {
        let (dir, path, handle) = open_scratch("close-during-overwrite", "original\n", cx);
        std::fs::write(&path, "from another app\n").unwrap();
        type_text(handle, "mine ", cx);

        let saved = save(handle, cx);
        let close = confirm(handle, cx);
        cx.simulate_prompt_answer("Overwrite");
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt(), "a close prompt was queued");
        assert!(saved.await);
        assert_eq!(close.await, CloseOutcome::Cancel);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[gpui::test]
    async fn a_second_request_while_asking_is_refused_without_a_second_sheet(
        cx: &mut TestAppContext,
    ) {
        let handle = untitled(cx);
        type_text(handle, "draft", cx);
        let first = confirm(handle, cx);
        let second = confirm(handle, cx);
        assert_eq!(second.await, CloseOutcome::Cancel);

        cx.simulate_prompt_answer("Cancel");
        assert!(!cx.has_pending_prompt(), "only one sheet was shown");
        assert_eq!(first.await, CloseOutcome::Cancel);

        let third = confirm(handle, cx);
        assert!(cx.has_pending_prompt(), "asks again once answered");
        cx.simulate_prompt_answer("Don’t Save");
        assert!(matches!(third.await, CloseOutcome::Discard { .. }));
    }

    /// A window on `text` with Tern's key bindings, driven by keystrokes.
    fn window_on(
        text: &str,
        cx: &mut TestAppContext,
    ) -> (WindowHandle<Workspace>, VisualTestContext) {
        cx.update(crate::bind_keys);
        let text = text.to_string();
        let handle =
            cx.add_window(move |window, cx| Workspace::new(Document::from_text(&text), window, cx));
        let mut cx = VisualTestContext::from_window(handle.into(), cx);
        handle
            .update(&mut cx, |workspace, window, cx| {
                window.focus(&workspace.editor().focus_handle(cx))
            })
            .unwrap();
        (handle, cx)
    }

    /// What the user sees: the selection, the find count, and whether the
    /// find bar is showing.
    fn seen(
        handle: WindowHandle<Workspace>,
        cx: &mut VisualTestContext,
    ) -> (Range<usize>, Option<String>, bool) {
        cx.run_until_parked();
        handle
            .read_with(cx, |workspace, cx| {
                let editor = workspace.editor().read(cx);
                (
                    editor.document().selection().range(),
                    editor.find_label(),
                    workspace.show_find,
                )
            })
            .unwrap()
    }

    fn text(handle: WindowHandle<Workspace>, cx: &mut VisualTestContext) -> String {
        handle
            .read_with(cx, |workspace, cx| {
                workspace.editor().read(cx).document().text()
            })
            .unwrap()
    }

    fn label(text: &str) -> Option<String> {
        Some(text.into())
    }

    #[gpui::test]
    fn find_selects_matches_in_order_and_wraps(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("Tern, tern and TERN.", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("tern");
        assert_eq!(seen(handle, cx), (0..4, label("1 of 3"), true));

        cx.simulate_keystrokes("cmd-g");
        assert_eq!(seen(handle, cx), (6..10, label("2 of 3"), true));
        cx.simulate_keystrokes("enter");
        assert_eq!(seen(handle, cx), (15..19, label("3 of 3"), true));
        cx.simulate_keystrokes("enter");
        assert_eq!(seen(handle, cx), (0..4, label("1 of 3"), true), "wraps");
        cx.simulate_keystrokes("shift-enter");
        assert_eq!(seen(handle, cx), (15..19, label("3 of 3"), true), "wraps");
        cx.simulate_keystrokes("cmd-shift-g");
        assert_eq!(seen(handle, cx), (6..10, label("2 of 3"), true));
    }

    #[gpui::test]
    fn typing_grows_the_match_in_place_and_reports_no_matches(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("cat car cart", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("ca");
        assert_eq!(seen(handle, cx), (0..2, label("1 of 3"), true));
        cx.simulate_input("r");
        assert_eq!(seen(handle, cx), (4..7, label("1 of 2"), true));
        cx.simulate_input("t");
        assert_eq!(seen(handle, cx), (8..12, label("1 of 1"), true));
        cx.simulate_input("s");
        assert_eq!(
            seen(handle, cx),
            (8..12, label("No matches"), true),
            "the selection stays on the last match"
        );
        cx.simulate_keystrokes("backspace");
        assert_eq!(seen(handle, cx), (8..12, label("1 of 1"), true));
    }

    #[gpui::test]
    fn escape_closes_the_bar_and_typing_goes_to_the_document(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("one two one", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("two");
        assert_eq!(seen(handle, cx), (4..7, label("1 of 1"), true));

        cx.simulate_keystrokes("escape");
        assert_eq!(seen(handle, cx), (4..7, None, false));
        cx.simulate_input("2");
        assert_eq!(text(handle, cx), "one 2 one", "replaces the found text");

        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("one");
        assert_eq!(
            seen(handle, cx),
            (6..9, label("2 of 2"), true),
            "⌘F selects the old query, so typing replaces it"
        );
    }

    #[gpui::test]
    fn find_next_with_the_bar_closed_reopens_it_on_the_last_query(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("ab ab ab", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("ab");
        cx.simulate_keystrokes("escape");
        assert_eq!(seen(handle, cx), (0..2, None, false));

        cx.simulate_keystrokes("cmd-g");
        assert_eq!(seen(handle, cx), (3..5, label("2 of 3"), true));
        cx.simulate_input("x");
        assert_eq!(
            text(handle, cx),
            "ab x ab",
            "⌘G keeps the focus in the document"
        );
    }

    #[gpui::test]
    fn edits_while_the_bar_is_open_update_the_matches(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("a b a", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("a");
        assert_eq!(seen(handle, cx), (0..1, label("1 of 2"), true));

        handle
            .update(cx, |workspace, window, cx| {
                window.focus(&workspace.editor().focus_handle(cx))
            })
            .unwrap();
        cx.simulate_keystrokes("cmd-down");
        cx.simulate_input(" A");
        assert_eq!(text(handle, cx), "a b a A");
        assert_eq!(seen(handle, cx), (7..7, label("3 matches"), true));
        cx.simulate_keystrokes("cmd-shift-g");
        assert_eq!(seen(handle, cx), (6..7, label("3 of 3"), true));
    }

    #[gpui::test]
    fn an_edit_before_the_search_lands_cancels_its_jump(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("xy and y", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        // Type in the field, then edit the document before the search runs.
        cx.dispatch_keystroke(handle.into(), Keystroke::parse("y").unwrap());
        handle
            .update(cx, |workspace, window, cx| {
                window.focus(&workspace.editor().focus_handle(cx))
            })
            .unwrap();
        cx.dispatch_keystroke(handle.into(), Keystroke::parse("z").unwrap());
        assert_eq!(seen(handle, cx), (1..1, label("2 matches"), true));
        assert_eq!(text(handle, cx), "zxy and y");
    }

    #[gpui::test]
    fn moving_the_caret_before_the_search_lands_cancels_its_jump(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("ab ab ab", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("ab");
        cx.simulate_keystrokes("escape");
        assert_eq!(seen(handle, cx), (0..2, None, false));
        // ⌘G from the text reopens the search, then → moves the caret
        // before it lands.
        cx.dispatch_keystroke(handle.into(), Keystroke::parse("cmd-g").unwrap());
        cx.dispatch_keystroke(handle.into(), Keystroke::parse("right").unwrap());
        assert_eq!(seen(handle, cx), (2..2, label("3 matches"), true));
    }

    #[gpui::test]
    fn an_edit_that_keeps_the_caret_still_cancels_a_late_jump(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("ab ab ab", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("ab");
        cx.simulate_keystrokes("escape left");
        assert_eq!(seen(handle, cx), (0..0, None, false));
        cx.dispatch_keystroke(handle.into(), Keystroke::parse("cmd-g").unwrap());
        // Forward delete edits the text without moving the caret.
        cx.dispatch_keystroke(handle.into(), Keystroke::parse("delete").unwrap());
        assert_eq!(seen(handle, cx), (0..0, label("2 matches"), true));
        assert_eq!(text(handle, cx), "b ab ab");
    }

    #[gpui::test]
    fn focusing_the_text_before_the_search_lands_cancels_its_jump(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("xy and y", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.dispatch_keystroke(handle.into(), Keystroke::parse("y").unwrap());
        // Back to the text, caret unmoved, as a click on it would leave it.
        handle
            .update(cx, |workspace, window, cx| {
                window.focus(&workspace.editor().focus_handle(cx))
            })
            .unwrap();
        assert_eq!(seen(handle, cx), (0..0, label("2 matches"), true));
        cx.simulate_input("z");
        assert_eq!(text(handle, cx), "zxy and y");
    }

    #[gpui::test]
    fn a_match_inside_a_grapheme_is_not_found(cx: &mut TestAppContext) {
        let (handle, mut cx) = window_on("cafe\u{301} au lait", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("cafe");
        assert_eq!(seen(handle, cx), (0..0, label("No matches"), true));
        cx.simulate_keystrokes("escape");
        cx.simulate_input("tea ");
        assert_eq!(text(handle, cx), "tea cafe\u{301} au lait");
    }

    fn query(handle: WindowHandle<Workspace>, cx: &mut VisualTestContext) -> String {
        handle
            .read_with(cx, |workspace, cx| {
                workspace.find_bar.read(cx).query().to_string()
            })
            .unwrap()
    }

    #[gpui::test]
    fn select_all_and_paste_while_composing_replaces_the_query(cx: &mut TestAppContext) {
        use gpui::{ClipboardItem, EntityInputHandler};
        let (handle, mut cx) = window_on("abc x", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        handle
            .update(cx, |workspace, window, cx| {
                workspace.find_bar.update(cx, |bar, cx| {
                    bar.replace_and_mark_text_in_range(None, "にほん", None, window, cx)
                })
            })
            .unwrap();
        // Edit › Select All, then Edit › Paste, with the input method mid-word.
        cx.dispatch_action(crate::editor::SelectAll);
        cx.write_to_clipboard(ClipboardItem::new_string("x".into()));
        cx.dispatch_action(crate::editor::Paste);
        assert_eq!(seen(handle, cx), (4..5, label("1 of 1"), true));
        assert_eq!(query(handle, cx), "x");
    }

    #[gpui::test]
    fn committing_composed_text_searches_for_it(cx: &mut TestAppContext) {
        use gpui::EntityInputHandler;
        let (handle, mut cx) = window_on("ab abc", cx);
        let cx = &mut cx;
        cx.simulate_keystrokes("cmd-f");
        cx.simulate_input("ab");
        assert_eq!(seen(handle, cx), (0..2, label("1 of 2"), true));
        handle
            .update(cx, |workspace, window, cx| {
                workspace.find_bar.update(cx, |bar, cx| {
                    bar.replace_and_mark_text_in_range(None, "c", None, window, cx);
                    bar.unmark_text(window, cx);
                })
            })
            .unwrap();
        assert_eq!(query(handle, cx), "abc");
        assert_eq!(seen(handle, cx), (3..6, label("1 of 1"), true));
    }
}
