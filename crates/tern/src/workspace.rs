//! A document window: transparent titlebar, outline sidebar, editor, and
//! status bar.

use std::path::PathBuf;

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, PromptLevel, Subscription, Task, Window, div,
    prelude::*, px,
};
use tern_core::markdown::{self, OutlineItem, Stats};

use crate::editor::{Editor, EditorEvent};
use crate::theme::{Theme, fonts};
use crate::{CloseWindow, Save, SaveAs, ToggleOutline};

const TITLEBAR_HEIGHT: f32 = 38.;
const SIDEBAR_WIDTH: f32 = 232.;

pub struct Workspace {
    editor: Entity<Editor>,
    theme: Theme,
    show_outline: bool,
    outline: Vec<OutlineItem>,
    stats: Stats,
    analyzed_version: Option<u64>,
    /// Set once the user chose to discard changes, so closing proceeds.
    discard_changes: bool,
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
            weak.update(cx, |this, cx| this.should_close(window, cx))
                .unwrap_or(true)
        });

        let mut this = Self {
            editor,
            theme,
            show_outline: true,
            outline: Vec::new(),
            stats: Stats::default(),
            analyzed_version: None,
            discard_changes: false,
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
        if self.should_close(window, cx) {
            window.remove_window();
        }
    }

    /// Ask to save unsaved changes. Returns `true` if the window may close now.
    fn should_close(&mut self, window: &mut Window, cx: &mut Context<Self>) -> bool {
        let doc = self.editor.read(cx).document();
        if !doc.is_dirty() || self.discard_changes {
            return true;
        }
        let message = format!(
            "Do you want to save the changes you made to “{}”?",
            doc.title()
        );
        let answer = window.prompt(
            PromptLevel::Warning,
            &message,
            Some("Your changes will be lost if you don’t save them."),
            &["Save", "Don’t Save", "Cancel"],
            cx,
        );
        cx.spawn_in(window, async move |this, cx| match answer.await {
            Ok(0) => {
                let Ok(saved) =
                    this.update_in(cx, |this, window, cx| this.save_document(false, window, cx))
                else {
                    return;
                };
                if saved.await {
                    this.update_in(cx, |_, window, _| window.remove_window())
                        .ok();
                }
            }
            Ok(1) => {
                this.update_in(cx, |this, window, _| {
                    this.discard_changes = true;
                    window.remove_window();
                })
                .ok();
            }
            _ => {}
        })
        .detach();
        false
    }

    fn render_titlebar(&self, cx: &Context<Self>) -> impl IntoElement {
        let doc = self.editor.read(cx).document();
        let title = if doc.is_dirty() {
            format!("{} — Edited", doc.title())
        } else {
            doc.title()
        };
        div()
            .h(px(TITLEBAR_HEIGHT))
            .flex_none()
            .flex()
            .items_center()
            .justify_center()
            .border_b_1()
            .border_color(self.theme.border)
            .text_size(px(13.))
            .text_color(self.theme.text_muted)
            .child(title)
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
            .on_action(cx.listener(|this, _: &ToggleOutline, _, cx| {
                this.show_outline = !this.show_outline;
                cx.notify();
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
