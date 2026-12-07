//! A document window: transparent titlebar, outline sidebar, editor, and
//! status bar.

use std::path::PathBuf;
use std::time::Duration;

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, PromptLevel, Subscription, Task, Window, div,
    prelude::*, px,
};
use tern_core::markdown::{self, Stats};

use crate::editor::{Editor, EditorEvent, ViewMode};
use crate::theme::{Theme, fonts};
use crate::{CloseWindow, Save, SaveAs, ToggleOutline, ToggleView};

const TITLEBAR_HEIGHT: f32 = 38.;
const SIDEBAR_WIDTH: f32 = 232.;
const SYNC_COUNT_LIMIT: usize = 256 * 1024;
const COUNT_PAUSE: Duration = Duration::from_millis(150);

/// A word count and the document version it counts.
#[derive(Clone, Copy)]
struct WordCount {
    version: u64,
    stats: Stats,
}

struct Counting {
    _task: Task<()>,
    recount: bool,
}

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
    theme: Theme,
    show_outline: bool,
    word_count: Option<WordCount>,
    seen_version: Option<u64>,
    count_after_pause: Task<()>,
    counting: Option<Counting>,
    /// A save-changes prompt is showing; further close requests are refused
    /// instead of stacking a second sheet.
    close_prompt_open: bool,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(document: tern_core::Document, window: &mut Window, cx: &mut Context<Self>) -> Self {
        let theme = Theme::for_appearance(window.appearance());
        let editor = cx.new(|cx| Editor::new(document, theme.clone(), cx));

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
            theme,
            show_outline: true,
            word_count: None,
            seen_version: None,
            count_after_pause: Task::ready(()),
            counting: None,
            close_prompt_open: false,
            _subscriptions: subscriptions,
        };
        this.refresh(window, cx);
        this
    }

    pub fn editor(&self) -> &Entity<Editor> {
        &self.editor
    }

    fn refresh(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let doc = self.editor.read(cx).document();
        window.set_window_title(&doc.title());
        window.set_window_edited(doc.is_dirty());
        let version = doc.version();
        if self.seen_version == Some(version) {
            return;
        }
        let opening = self.seen_version.replace(version).is_none();
        if doc.buffer().len() < SYNC_COUNT_LIMIT {
            let stats = markdown::stats(&doc.text());
            self.word_count = Some(WordCount { version, stats });
            self.count_after_pause = Task::ready(());
        } else if opening {
            self.count_words(cx);
        } else {
            let pause = cx.background_executor().timer(COUNT_PAUSE);
            self.count_after_pause = cx.spawn(async move |this, cx| {
                pause.await;
                this.update(cx, |this, cx| this.count_words(cx)).ok();
            });
        }
    }

    fn count_words(&mut self, cx: &mut Context<Self>) {
        let doc = self.editor.read(cx).document();
        let version = doc.version();
        if self
            .word_count
            .is_some_and(|shown| shown.version == version)
        {
            return;
        }
        if let Some(counting) = &mut self.counting {
            counting.recount = true;
            return;
        }
        let buffer = doc.buffer().clone();
        let count = cx.background_spawn(async move { markdown::stats(&buffer.text()) });
        let task = cx.spawn(async move |this, cx| {
            let stats = count.await;
            this.update(cx, |this, cx| {
                if this.word_count.is_none_or(|shown| version > shown.version) {
                    this.word_count = Some(WordCount { version, stats });
                    cx.notify();
                }
                if this
                    .counting
                    .take()
                    .is_some_and(|counting| counting.recount)
                {
                    this.count_words(cx);
                }
            })
            .ok();
        });
        self.counting = Some(Counting {
            _task: task,
            recount: false,
        });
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
        let doc = self.editor.read(cx).document();
        let existing = doc.path().map(|p| p.to_path_buf());

        if let (Some(_), false) = (&existing, force_prompt) {
            let result = self.editor.update(cx, |e, _| e.document_mut().save());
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
                &["OK"],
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

    /// Ask to save unsaved changes, unless a save-changes prompt is already
    /// showing, which counts as Cancel.
    pub fn confirm_close(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<CloseOutcome> {
        let doc = self.editor.read(cx).document();
        if !doc.is_dirty() {
            return Task::ready(CloseOutcome::NothingToLose);
        }
        if self.close_prompt_open {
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
        let editor = self.editor.read(cx);
        let outline = editor.outline();
        let cursor = editor.document().selection().head;
        let current = outline.iter().rposition(|item| item.offset <= cursor);
        let min_level = outline.iter().map(|i| i.level).min().unwrap_or(1);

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
            .when(outline.is_empty(), |el| {
                el.child(
                    div()
                        .px_4()
                        .text_size(px(13.))
                        .text_color(self.theme.syntax)
                        .child("Headings appear here"),
                )
            })
            .children(outline.iter().enumerate().map(|(ix, item)| {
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
        let words = self.word_count.map(|WordCount { stats, .. }| {
            format!(
                "{} {} · {} min read",
                stats.words,
                if stats.words == 1 { "word" } else { "words" },
                stats.reading_minutes()
            )
        });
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
            .child(words.unwrap_or_default())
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
            .child(self.render_titlebar(cx))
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
    use std::cell::RefCell;
    use std::ops::Range;
    use std::rc::Rc;

    use gpui::{EntityInputHandler, TestAppContext, WindowHandle};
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

    fn edit(
        handle: WindowHandle<Workspace>,
        range_utf16: Range<usize>,
        text: &str,
        cx: &mut TestAppContext,
    ) {
        handle
            .update(cx, |workspace, window, cx| {
                workspace.editor().update(cx, |editor, cx| {
                    editor.replace_text_in_range(Some(range_utf16), text, window, cx)
                })
            })
            .unwrap();
    }

    fn shown_words(handle: WindowHandle<Workspace>, cx: &mut TestAppContext) -> Option<usize> {
        handle
            .read_with(cx, |workspace, _| {
                workspace.word_count.map(|count| count.stats.words)
            })
            .unwrap()
    }

    fn text(handle: WindowHandle<Workspace>, cx: &mut TestAppContext) -> String {
        handle
            .read_with(cx, |workspace, cx| {
                workspace.editor().read(cx).document().text()
            })
            .unwrap()
    }

    fn large_document() -> Document {
        let line = "Ünïcödé prose, 中文 words and 👍🏽 emoji: the writer's draft.\n";
        let document = Document::from_text(&line.repeat(SYNC_COUNT_LIMIT / line.len() + 100));
        assert!(document.buffer().len() > SYNC_COUNT_LIMIT);
        assert!(document.buffer().rope().chunks().count() > 100);
        document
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
    async fn small_document_word_count_follows_every_edit(cx: &mut TestAppContext) {
        let handle = untitled(cx);
        assert_eq!(shown_words(handle, cx), Some(0));
        edit(handle, 0..0, "one two", cx);
        assert_eq!(shown_words(handle, cx), Some(2));
        edit(handle, 7..7, " three", cx);
        assert_eq!(shown_words(handle, cx), Some(3));
    }

    #[gpui::test]
    async fn large_document_word_count_updates_after_a_typing_pause(cx: &mut TestAppContext) {
        let document = large_document();
        let opened = markdown::stats(&document.text()).words;
        let handle = cx.add_window(|window, cx| Workspace::new(document, window, cx));
        assert_eq!(
            shown_words(handle, cx),
            None,
            "no wrong count before the first"
        );

        edit(handle, 0..0, "Three more words ", cx);
        cx.run_until_parked();
        assert_eq!(
            shown_words(handle, cx),
            Some(opened),
            "an older count shows while typing"
        );
        edit(handle, 0..0, "and two ", cx);
        cx.run_until_parked();
        assert_eq!(shown_words(handle, cx), Some(opened), "still typing");

        cx.executor().advance_clock(COUNT_PAUSE);
        assert_eq!(shown_words(handle, cx), Some(opened + 5));
        assert_eq!(
            shown_words(handle, cx),
            Some(markdown::stats(&text(handle, cx)).words)
        );
    }

    #[gpui::test]
    async fn each_edit_restarts_the_typing_pause(cx: &mut TestAppContext) {
        let handle = cx.add_window(|window, cx| Workspace::new(large_document(), window, cx));
        cx.run_until_parked();
        let opened = shown_words(handle, cx);
        edit(handle, 0..0, "one ", cx);
        cx.executor().advance_clock(COUNT_PAUSE * 2 / 3);
        edit(handle, 0..0, "two ", cx);
        cx.executor().advance_clock(COUNT_PAUSE * 2 / 3);
        assert_eq!(shown_words(handle, cx), opened);
        cx.executor().advance_clock(COUNT_PAUSE / 3);
        assert_eq!(
            shown_words(handle, cx),
            Some(markdown::stats(&text(handle, cx)).words)
        );
    }

    // Each seed runs the opening count and the end of the pause in a
    // different order, so some seeds end the pause while the count runs.
    #[gpui::test(iterations = 40)]
    async fn a_pause_that_ends_during_a_count_still_counts_the_latest_text(
        cx: &mut TestAppContext,
    ) {
        let handle = cx.add_window(|window, cx| Workspace::new(large_document(), window, cx));
        edit(handle, 0..0, "Three more words ", cx);
        cx.dispatcher.advance_clock_to_next_delayed();
        cx.run_until_parked();
        assert_eq!(
            shown_words(handle, cx),
            Some(markdown::stats(&text(handle, cx)).words)
        );
    }

    #[gpui::test]
    async fn an_older_count_never_replaces_a_newer_one(cx: &mut TestAppContext) {
        let document = large_document();
        let len = document.buffer().offset_to_utf16(document.buffer().len());
        let handle = cx.add_window(|window, cx| Workspace::new(document, window, cx));
        edit(handle, 0..len, "short note", cx);
        assert_eq!(shown_words(handle, cx), Some(2));
        cx.run_until_parked();
        assert_eq!(
            shown_words(handle, cx),
            Some(2),
            "the opening count landed late"
        );
    }

    #[gpui::test]
    async fn a_new_heading_reaches_the_outline_before_the_next_frame(cx: &mut TestAppContext) {
        let handle = untitled(cx);
        edit(handle, 0..0, "Intro\n\nbody", cx);
        // Test windows draw after every update, which refreshes the editor's
        // parse anyway. A subscriber sees what the workspace will render,
        // before any draw.
        let rendered = Rc::new(RefCell::new(Vec::new()));
        handle
            .update(cx, |workspace, _, cx| {
                let rendered = rendered.clone();
                cx.subscribe(workspace.editor(), move |_, editor, _, cx| {
                    *rendered.borrow_mut() = editor
                        .read(cx)
                        .outline()
                        .iter()
                        .map(|item| (item.level, item.title.clone(), item.offset))
                        .collect();
                })
                .detach();
            })
            .unwrap();
        edit(handle, 0..0, "# ", cx);
        assert_eq!(*rendered.borrow(), [(1, "Intro".to_string(), 0)]);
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
}
