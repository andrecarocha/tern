//! A document window: transparent titlebar, outline sidebar, editor, and
//! status bar.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use gpui::{
    App, Context, Entity, FocusHandle, Focusable, PromptLevel, Subscription, Task, Window, div,
    prelude::*, px,
};
use tern_core::markdown::{self, OutlineItem, Stats};
use tern_core::{Document, Draft, RecoverySlot};

use crate::editor::{Editor, EditorEvent, ViewMode};
use crate::theme::{Theme, fonts};
use crate::{CloseWindow, Save, SaveAs, ToggleOutline, ToggleView};

const TITLEBAR_HEIGHT: f32 = 38.;
const SIDEBAR_WIDTH: f32 = 232.;
/// How long an unsaved edit can go without a recovery snapshot.
const AUTOSAVE_DELAY: Duration = Duration::from_secs(2);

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
    outline: Vec<OutlineItem>,
    stats: Stats,
    analyzed_version: Option<u64>,
    /// A save-changes prompt is showing; further close requests are refused
    /// instead of stacking a second sheet.
    close_prompt_open: bool,
    recovery: Option<RecoverySlot>,
    autosave: Option<Task<()>>,
    _subscriptions: Vec<Subscription>,
}

impl Workspace {
    pub fn new(
        document: Document,
        recovery: Option<RecoverySlot>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let theme = Theme::for_appearance(window.appearance());
        let editor = cx.new(|cx| Editor::new(document, theme.clone(), cx));

        let subscriptions = vec![
            cx.subscribe_in(&editor, window, |this, _, event, window, cx| match event {
                EditorEvent::Changed => {
                    this.refresh(window, cx);
                    this.arm_autosave(cx);
                    cx.notify();
                }
            }),
            // Synchronous on purpose: gpui gives async quit work only 100 ms,
            // and drops every window right after the quit observers return.
            cx.on_app_quit(|this, cx| {
                if let Some(Err(err)) = this.capture(cx).map(Draft::write) {
                    log::error!("couldn't save a recovery snapshot: {err}");
                }
                async {}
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
            outline: Vec::new(),
            stats: Stats::default(),
            analyzed_version: None,
            close_prompt_open: false,
            recovery,
            autosave: None,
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

    /// Snapshot unsaved text within `AUTOSAVE_DELAY` of an edit. Later edits
    /// don't restart the timer, so steady typing still snapshots every delay.
    fn arm_autosave(&mut self, cx: &mut Context<Self>) {
        if self.recovery.is_none()
            || self.autosave.is_some()
            || !self.editor.read(cx).document().is_dirty()
        {
            return;
        }
        self.autosave = Some(cx.spawn(async move |this, cx| {
            cx.background_executor().timer(AUTOSAVE_DELAY).await;
            this.update(cx, |this, cx| {
                this.autosave = None;
                if let Some(draft) = this.capture(cx) {
                    cx.background_spawn(async move {
                        if let Err(err) = draft.write() {
                            report_autosave_error(err);
                        }
                    })
                    .detach();
                }
            })
            .ok();
        }));
    }

    fn capture(&self, cx: &App) -> Option<Draft> {
        self.recovery
            .as_ref()?
            .capture(self.editor.read(cx).document())
    }

    /// The text through `through_version` no longer needs recovering.
    pub fn forget_snapshot(&self, through_version: u64) {
        if let Some(Err(err)) = self
            .recovery
            .as_ref()
            .map(|slot| slot.discard(through_version))
        {
            log::error!("couldn't remove a recovery snapshot: {err}");
        }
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
        if doc.path().is_some() && !force_prompt {
            let result = self.editor.update(cx, |e, _| e.document_mut().save());
            self.report_save(result, window, cx);
            let saved = !self.editor.read(cx).document().is_dirty();
            return Task::ready(saved);
        }

        let existing = doc.path().or(doc.recovered_from()).map(Path::to_path_buf);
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
        match result {
            Ok(()) => self.forget_snapshot(self.editor.read(cx).document().version()),
            Err(err) => {
                let answer = window.prompt(
                    PromptLevel::Critical,
                    "The document could not be saved.",
                    Some(&err.to_string()),
                    &["OK"],
                    cx,
                );
                cx.spawn(async move |_, _| answer.await.ok()).detach();
            }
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
        cx.spawn_in(window, async move |this, cx| {
            if confirm.await != CloseOutcome::Cancel {
                this.update_in(cx, |this, window, cx| {
                    this.forget_snapshot(this.editor.read(cx).document().version());
                    window.remove_window();
                })
                .ok();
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

/// Logged once: a failing folder fails every 2 s.
fn report_autosave_error(err: std::io::Error) {
    static REPORTED: AtomicBool = AtomicBool::new(false);
    if !REPORTED.swap(true, Ordering::Relaxed) {
        log::error!("couldn't save a recovery snapshot: {err}");
    }
}

#[cfg(test)]
mod tests {
    use gpui::{EntityInputHandler, TestAppContext, WindowHandle};
    use tern_core::RecoveryStore;
    use tern_core::recovery::snapshot_texts as snapshots;

    use super::*;

    fn untitled(cx: &mut TestAppContext) -> WindowHandle<Workspace> {
        cx.add_window(|window, cx| Workspace::new(Document::new(), None, window, cx))
    }

    /// Types through the editor's input handler so `Changed` fires, as it does
    /// for the keyboard.
    fn type_text(handle: WindowHandle<Workspace>, text: &str, cx: &mut TestAppContext) {
        handle
            .update(cx, |workspace, window, cx| {
                workspace.editor().update(cx, |editor, cx| {
                    editor.replace_text_in_range(None, text, window, cx)
                })
            })
            .unwrap();
    }

    fn recovery_folder(test: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("tern-recovery-{test}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        dir
    }

    fn autosaving(
        document: Document,
        store: &RecoveryStore,
        cx: &mut TestAppContext,
    ) -> WindowHandle<Workspace> {
        let slot = store.slot();
        cx.add_window(|window, cx| Workspace::new(document, Some(slot), window, cx))
    }

    fn advance(seconds: f64, cx: &mut TestAppContext) {
        cx.executor()
            .advance_clock(Duration::from_secs_f64(seconds));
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
        let handle = cx.add_window(|window, cx| Workspace::new(document, None, window, cx));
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

    #[gpui::test]
    fn typing_is_snapshotted_once_the_delay_passes(cx: &mut TestAppContext) {
        let dir = recovery_folder("ws-delay");
        let store = RecoveryStore::new(&dir);
        let handle = autosaving(Document::new(), &store, cx);
        type_text(handle, "draft", cx);

        advance(1.9, cx);
        assert!(snapshots(&dir).is_empty(), "not before the delay");
        advance(0.1, cx);
        assert_eq!(snapshots(&dir), ["draft"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn continuous_typing_is_still_snapshotted_within_the_delay(cx: &mut TestAppContext) {
        let dir = recovery_folder("ws-steady");
        let store = RecoveryStore::new(&dir);
        let handle = autosaving(Document::new(), &store, cx);
        for key in ["a", "b", "c", "d"] {
            type_text(handle, key, cx);
            advance(0.5, cx);
        }
        assert_eq!(snapshots(&dir), ["abcd"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn save_removes_the_snapshot(cx: &mut TestAppContext) {
        let dir = recovery_folder("ws-save");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("note.md");
        std::fs::write(&path, "").unwrap();
        let store = RecoveryStore::new(dir.join("recovery"));
        let handle = autosaving(Document::open(&path).unwrap(), &store, cx);
        type_text(handle, "kept", cx);
        advance(2., cx);
        assert_eq!(snapshots(&dir.join("recovery")), ["kept"]);

        let saved = handle
            .update(cx, |workspace, window, cx| {
                workspace.save_document(false, window, cx)
            })
            .unwrap();
        assert!(saved.await);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "kept");
        assert!(snapshots(&dir.join("recovery")).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn a_failed_save_keeps_the_snapshot(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let dir = recovery_folder("ws-save-fails");
        let docs = dir.join("docs");
        std::fs::create_dir_all(&docs).unwrap();
        let path = docs.join("note.md");
        std::fs::write(&path, "").unwrap();
        let recovery = dir.join("recovery");
        let store = RecoveryStore::new(&recovery);
        let handle = autosaving(Document::open(&path).unwrap(), &store, cx);
        type_text(handle, "kept", cx);
        advance(2., cx);
        assert_eq!(snapshots(&recovery), ["kept"]);

        let permissions = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&docs, permissions(0o555)).unwrap();
        let saved = handle
            .update(cx, |workspace, window, cx| {
                workspace.save_document(false, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        std::fs::set_permissions(&docs, permissions(0o755)).unwrap();
        let (message, _) = cx.pending_prompt().expect("a save-failed alert");
        assert_eq!(message, "The document could not be saved.");
        cx.simulate_prompt_answer("Ok");
        assert!(!saved.await);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "");
        assert_eq!(snapshots(&recovery), ["kept"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn save_as_removes_the_snapshot(cx: &mut TestAppContext) {
        let dir = recovery_folder("ws-save-as");
        std::fs::create_dir_all(&dir).unwrap();
        let recovery = dir.join("recovery");
        let store = RecoveryStore::new(&recovery);
        let handle = autosaving(Document::new(), &store, cx);
        type_text(handle, "named", cx);
        advance(2., cx);
        assert_eq!(snapshots(&recovery), ["named"]);

        let saved = handle
            .update(cx, |workspace, window, cx| {
                workspace.save_document(true, window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        let path = dir.join("named.md");
        cx.simulate_new_path_selection(|_| Some(path.clone()));
        assert!(saved.await);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "named");
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn closing_with_dont_save_removes_the_snapshot_and_the_pending_timer_writes_nothing(
        cx: &mut TestAppContext,
    ) {
        let dir = recovery_folder("ws-dont-save");
        let store = RecoveryStore::new(&dir);
        let handle = autosaving(Document::new(), &store, cx);
        type_text(handle, "draft", cx);
        advance(2., cx);
        assert_eq!(snapshots(&dir), ["draft"]);
        type_text(handle, " more", cx);

        handle
            .update(cx, |workspace, window, cx| workspace.close(window, cx))
            .unwrap();
        cx.run_until_parked();
        cx.simulate_prompt_answer("Don’t Save");
        cx.run_until_parked();
        assert!(cx.windows().is_empty(), "the window closed");
        assert!(snapshots(&dir).is_empty());
        advance(2., cx);
        assert!(
            snapshots(&dir).is_empty(),
            "the pending timer wrote nothing"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn closing_leaves_no_snapshot_even_of_edits_made_while_asking(cx: &mut TestAppContext) {
        let dir = recovery_folder("ws-close");
        let store = RecoveryStore::new(&dir);
        let handle = autosaving(Document::new(), &store, cx);
        type_text(handle, "a", cx);
        handle
            .update(cx, |workspace, window, cx| workspace.close(window, cx))
            .unwrap();
        cx.run_until_parked();
        type_text(handle, "b", cx);
        advance(2., cx);
        assert_eq!(snapshots(&dir), ["ab"]);

        cx.simulate_prompt_answer("Don’t Save");
        cx.run_until_parked();
        assert!(cx.windows().is_empty(), "the window closed");
        assert!(snapshots(&dir).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn quit_snapshots_unsaved_text_before_the_timer_fires(cx: &mut TestAppContext) {
        let dir = recovery_folder("ws-quit");
        let store = RecoveryStore::new(&dir);
        let handle = autosaving(Document::new(), &store, cx);
        type_text(handle, "draft", cx);
        advance(0.5, cx);
        assert!(snapshots(&dir).is_empty());

        cx.update(|cx| cx.shutdown());
        assert_eq!(snapshots(&dir), ["draft"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn quit_after_a_deleted_folder_writes_every_snapshot_again(cx: &mut TestAppContext) {
        let dir = recovery_folder("ws-quit-deleted");
        let store = RecoveryStore::new(&dir);
        let one = autosaving(Document::new(), &store, cx);
        let two = autosaving(Document::new(), &store, cx);
        type_text(one, "window one", cx);
        type_text(two, "window two", cx);
        advance(2., cx);
        assert_eq!(snapshots(&dir), ["window one", "window two"]);

        std::fs::remove_dir_all(&dir).unwrap();
        cx.update(|cx| cx.shutdown());
        assert_eq!(snapshots(&dir), ["window one", "window two"]);
        std::fs::remove_dir_all(dir).ok();
    }
}
