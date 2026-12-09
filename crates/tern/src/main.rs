//! Tern — a blazing-fast, native Markdown editor.

mod editor;
mod find_bar;
mod mac_quit;
mod theme;
mod workspace;

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use futures::StreamExt;
use futures::channel::mpsc;
use gpui::{
    AnyWindowHandle, App, Application, AsyncApp, Bounds, Focusable, Global, KeyBinding, Menu,
    MenuItem, PathPromptOptions, PromptButton, PromptLevel, SystemMenuType, TitlebarOptions,
    WindowBounds, WindowHandle, WindowId, WindowOptions, actions, point, prelude::*, px, size,
};
use tern_core::recovery::FileKey;
use tern_core::{CopyReason, Document, Recovered, RecoveryScan, RecoverySlot, RecoveryStore};

use crate::editor::*;
use crate::workspace::{CloseOutcome, Workspace};

actions!(
    tern,
    [
        Quit,
        NewWindow,
        Open,
        Save,
        SaveAs,
        CloseWindow,
        ToggleOutline,
        ToggleView,
        Find,
        FindNext,
        FindPrevious,
        CloseFind,
        About,
        Hide,
        HideOthers,
        ShowAll,
        Minimize,
        Zoom,
        ToggleFullScreen,
        OpenHelp
    ]
);

const HELP_URL: &str = concat!(env!("CARGO_PKG_REPOSITORY"), "#readme");

/// Where windows opened from now on snapshot their unsaved text.
struct Recovery(RecoveryStore);

impl Global for Recovery {}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let mut launch_paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();

    // Finder delivers files as `application:openURLs:`, which has no `App`
    // to work with, so the URLs are queued here and opened from `run`.
    let (url_tx, mut url_rx) = mpsc::unbounded::<Vec<String>>();
    mac_quit::install();
    let app = Application::new();
    app.on_open_urls(move |urls| {
        url_tx.unbounded_send(urls).ok();
    })
    .on_reopen(|cx| {
        if workspaces(cx).next().is_none() {
            open_untitled(cx);
        }
    });

    app.run(move |cx: &mut App| {
        bind_keys(cx);
        set_menus(cx);
        register_app_actions(cx);

        // AppKit sends the launch documents before applicationDidFinishLaunching,
        // which is what invokes this closure, so they are already queued.
        while let Ok(urls) = url_rx.try_recv() {
            launch_paths.extend(file_paths_from_urls(&urls));
        }
        launch(recovery_dir(), launch_paths, cx);

        cx.spawn(async move |cx| {
            while let Some(urls) = url_rx.next().await {
                cx.update(|cx| open_paths(file_paths_from_urls(&urls), cx))
                    .ok();
            }
        })
        .detach();

        cx.activate(true);
    });
}

fn register_app_actions(cx: &mut App) {
    let quitting = Rc::new(Cell::new(false));
    cx.on_action({
        let quitting = quitting.clone();
        move |_: &Quit, cx| quit(quitting.clone(), cx)
    });
    let mut appkit_quits = mac_quit::requests();
    cx.spawn(async move |cx| {
        while appkit_quits.next().await.is_some() {
            cx.update(|cx| quit(quitting.clone(), cx)).ok();
        }
    })
    .detach();
    cx.on_action(|_: &NewWindow, cx| open_untitled(cx));
    cx.on_action(|_: &Open, cx| prompt_and_open(cx));
    // A menu action runs inside an update of the active window, and the
    // prompt needs to update that same window, so it waits for the next turn.
    let about_window = Rc::new(Cell::new(None));
    cx.on_action(move |_: &About, cx| {
        let about_window = about_window.clone();
        cx.defer(move |cx| show_about(about_window, cx));
    });
    cx.on_action(|_: &Hide, cx| cx.hide());
    cx.on_action(|_: &HideOthers, cx| cx.hide_other_apps());
    cx.on_action(|_: &ShowAll, cx| cx.unhide_other_apps());
    cx.on_action(|_: &OpenHelp, cx| cx.open_url(HELP_URL));
}

/// Local paths for the `file://` URLs among `urls`, percent-decoded.
fn file_paths_from_urls(urls: &[String]) -> Vec<PathBuf> {
    urls.iter()
        .filter_map(|url| url::Url::parse(url).ok())
        .filter(|url| url.scheme() == "file")
        .filter_map(|url| url.to_file_path().ok())
        .collect()
}

fn recovery_dir() -> Option<PathBuf> {
    match std::env::var_os("TERN_RECOVERY_DIR") {
        Some(dir) if !dir.is_empty() => Some(PathBuf::from(dir)),
        _ => std::env::var_os("HOME")
            .filter(|home| !home.is_empty())
            .map(|home| PathBuf::from(home).join("Library/Application Support/Tern/Recovery")),
    }
}

/// Reopen what the last session left in `recovery` and turn on autosave
/// there, then open `paths`, then show one alert about what came back.
/// Recovery runs first, so opening a recovered file activates its recovered
/// window instead of reading the file into a second one.
fn launch(recovery: Option<PathBuf>, paths: Vec<PathBuf>, cx: &mut App) {
    let (scan, unreadable) = match recovery.map(|dir| enable_recovery(dir, cx)) {
        Some(Err(err)) => {
            log::error!("couldn't read the recovery folder: {err}");
            (RecoveryScan::default(), true)
        }
        scan => (scan.and_then(Result::ok).unwrap_or_default(), false),
    };
    let reopened = reopen(scan.recovered, cx);
    open_paths(paths, cx);
    if workspaces(cx).next().is_none() {
        open_untitled(cx);
    }
    if unreadable {
        let message = "Tern couldn’t read the recovery folder.";
        let detail = "Unsaved documents may be waiting there for the next launch.";
        return alert(PromptLevel::Warning, message, detail, cx);
    }
    announce_recovered(&reopened, scan.skipped, scan.incomplete, cx);
}

/// Turn on autosave into `dir` for every window opened from now on, and
/// return what the last session left there.
fn enable_recovery(dir: PathBuf, cx: &mut App) -> std::io::Result<RecoveryScan> {
    let store = RecoveryStore::new(dir);
    let scan = store.recover();
    cx.set_global(Recovery(store));
    scan
}

/// A window `reopen` showed: the name of its file (or Untitled), and why the
/// window holds an unbound copy of that file, if it does.
struct Reopened {
    name: String,
    copy: Option<CopyReason>,
}

/// Reopen each recovered document as an unsaved window.
fn reopen(recovered: Vec<Recovered>, cx: &mut App) -> Vec<Reopened> {
    recovered
        .into_iter()
        .filter_map(|recovered| {
            let document = &recovered.document;
            let file = document.path().or(document.recovered_from());
            let reopened = Reopened {
                name: file
                    .and_then(Path::file_name)
                    .map_or_else(|| "Untitled".into(), |n| n.to_string_lossy().into_owned()),
                copy: recovered.copy,
            };
            show_window(recovered.document, Some(recovered.slot), cx)
                .inspect_err(|err| eprintln!("tern: failed to open window: {err:#}"))
                .ok()
                .map(|_| reopened)
        })
        .collect()
}

/// One alert about what `reopen` brought back, how many snapshots
/// (`skipped`) recovery left on disk for the next launch, and whether it
/// couldn't list them all (`incomplete`); nothing if there is nothing to say.
fn announce_recovered(reopened: &[Reopened], skipped: usize, incomplete: bool, cx: &mut App) {
    let (documents, them) = match skipped {
        1 => ("unsaved document", "it"),
        _ => ("unsaved documents", "them"),
    };
    let retry = format!("Tern keeps {them} and tries again at the next launch.");
    let unlisted = if incomplete {
        " Tern couldn’t read the whole recovery folder, so more unsaved documents may be \
         waiting there for the next launch."
    } else {
        ""
    };
    let message = match reopened {
        [] if skipped == 0 && !incomplete => return,
        [] if skipped == 0 => {
            let message = "Tern couldn’t read the whole recovery folder.";
            let detail = "Unsaved documents may be waiting there for the next launch.";
            return alert(PromptLevel::Warning, message, detail, cx);
        }
        [] => {
            let message = match skipped {
                1 => "Tern couldn’t reopen an unsaved document.".to_owned(),
                n => format!("Tern couldn’t reopen {n} {documents}."),
            };
            return alert(PromptLevel::Warning, &message, &(retry + unlisted), cx);
        }
        [one] => format!("Tern recovered unsaved changes to “{}”.", one.name),
        all => format!("Tern recovered unsaved changes to {} documents.", all.len()),
    };
    let mut detail = "Save to keep them. Files on disk stay as they were until you do.".to_owned();
    let copies = |reason| -> Vec<&str> {
        reopened
            .iter()
            .filter(|r| r.copy == Some(reason))
            .map(|r| r.name.as_str())
            .collect()
    };
    match copies(CopyReason::FileChanged).as_slice() {
        [] => {}
        [name] => {
            detail += &format!(
                " “{name}” changed or is missing on disk since Tern last opened or saved \
                 it, so these changes open as “{name} (recovered)”."
            )
        }
        _ => {
            detail += " Changes to files that changed or are missing on disk since Tern last \
                       opened or saved them open as “(recovered)” copies."
        }
    }
    match copies(CopyReason::NewerSnapshot).as_slice() {
        [] => {}
        [name] => {
            detail += &format!(
                " Another window has newer changes to “{name}”, so the older ones open as \
                 “{name} (recovered)”."
            )
        }
        _ => {
            detail += " When another window has newer changes to the same file, the older \
                       ones open as “(recovered)” copies."
        }
    }
    match copies(CopyReason::WasCopy).as_slice() {
        [] => {}
        [name] => {
            detail += &format!(
                " The changes to “{name}” were already a recovered copy, or Tern couldn’t \
                 check the file when they were made, so they open as “{name} (recovered)”."
            )
        }
        _ => {
            detail += " Changes that were already recovered copies, or made when Tern \
                       couldn’t check the file, open as “(recovered)” copies."
        }
    }
    if reopened.iter().any(|r| r.copy.is_some()) {
        detail += " Saving a copy asks for a new name.";
    }
    if skipped > 0 {
        detail += &format!(" {skipped} more {documents} couldn’t be reopened now. {retry}");
    }
    detail += unlisted;
    alert(PromptLevel::Info, &message, &detail, cx);
}

fn workspaces(cx: &App) -> impl Iterator<Item = WindowHandle<Workspace>> {
    cx.windows()
        .into_iter()
        .filter_map(|window| window.downcast::<Workspace>())
}

fn window_for_path(path: &Path, cx: &App) -> Option<WindowHandle<Workspace>> {
    let target = FileKey::of(path);
    workspaces(cx).find(|handle| {
        handle
            .read(cx)
            .ok()
            .and_then(|workspace| workspace.editor().read(cx).document().path())
            .is_some_and(|open| FileKey::of(open) == target)
    })
}

fn quit(quitting: Rc<Cell<bool>>, cx: &mut App) {
    if quitting.replace(true) {
        return;
    }
    cx.spawn(async move |cx| {
        if !settle_unsaved(cx, mac_quit::quit).await {
            quitting.set(false);
            mac_quit::cancel();
        }
    })
    .detach();
}

/// Ask about unsaved documents until every dirty window is either saved or
/// discarded at its current version, then remove the discarded windows'
/// recovery snapshots and run `then`. The final check and `then` share one
/// update, so an edit made while a prompt was up (in any window, including
/// one opened meanwhile) is asked about instead of lost. Resolves to
/// `false`, without running `then`, if the user cancelled.
async fn settle_unsaved(cx: &mut AsyncApp, then: impl FnOnce(&mut App)) -> bool {
    let mut discarded: HashMap<WindowId, u64> = HashMap::new();
    let mut then = Some(then);
    loop {
        let unsettled = cx.update(|cx| {
            let unsettled: Vec<_> = workspaces(cx)
                .filter(|handle| {
                    let unsaved = handle.read(cx).ok().and_then(|w| w.unsaved_version(cx));
                    unsaved.is_some_and(|v| discarded.get(&handle.window_id()) != Some(&v))
                })
                .collect();
            if unsettled.is_empty()
                && let Some(then) = then.take()
            {
                for handle in workspaces(cx) {
                    if let Ok(workspace) = handle.read(cx)
                        && let Some(version) = workspace.unsaved_version(cx)
                    {
                        workspace.forget_snapshot(version);
                    }
                }
                then(cx);
            }
            unsettled
        });
        let Ok(unsettled) = unsettled else {
            return false;
        };
        if unsettled.is_empty() {
            return true;
        }
        for handle in unsettled {
            let Ok(confirm) = handle.update(cx, |workspace, window, cx| {
                workspace.confirm_close(window, cx)
            }) else {
                continue;
            };
            match confirm.await {
                CloseOutcome::Cancel => return false,
                CloseOutcome::Discard { version } => {
                    discarded.insert(handle.window_id(), version);
                }
                CloseOutcome::NothingToLose => {}
            }
        }
    }
}

fn open_untitled(cx: &mut App) {
    if let Err(err) = open_window(None, cx) {
        eprintln!("tern: failed to open window: {err:#}");
    }
}

/// A window to show an app-level prompt on: the active Tern window, else any
/// other Tern window, opening an untitled window if none exists.
fn host_window(cx: &mut App) -> Option<WindowHandle<Workspace>> {
    if workspaces(cx).next().is_none() {
        open_untitled(cx);
    }
    cx.active_window()
        .and_then(|window| window.downcast::<Workspace>())
        .or_else(|| workspaces(cx).last())
}

/// `about_window` names the window whose sheet shows About. AppKit keeps a
/// sheet's answer pending forever if its window closes, so a window that is
/// gone no longer counts.
fn show_about(about_window: Rc<Cell<Option<AnyWindowHandle>>>, cx: &mut App) {
    if let Some(shown) = about_window.get()
        && cx.windows().contains(&shown)
    {
        shown
            .update(cx, |_, window, _| window.activate_window())
            .ok();
        return;
    }
    let Some(host) = host_window(cx) else {
        return;
    };
    let detail = format!(
        "Version {}\nA native Markdown editor for macOS.\nLicensed under MIT or Apache 2.0.",
        env!("CARGO_PKG_VERSION")
    );
    host.update(cx, |_, window, cx| {
        let answer = window.prompt(
            PromptLevel::Info,
            "Tern",
            Some(&detail),
            &[PromptButton::ok("OK")],
            cx,
        );
        let shown = window.window_handle();
        about_window.set(Some(shown));
        cx.spawn(async move |_, _| {
            answer.await.ok();
            if about_window.get() == Some(shown) {
                about_window.set(None);
            }
        })
        .detach();
    })
    .ok();
}

/// Open each path, then show one alert for those that failed.
fn open_paths(paths: impl IntoIterator<Item = PathBuf>, cx: &mut App) {
    let failures: Vec<(PathBuf, anyhow::Error)> = paths
        .into_iter()
        .filter_map(|path| {
            let result = open_window(Some(path.clone()), cx);
            result.err().map(|err| (path, err))
        })
        .collect();
    let name = |path: &Path| {
        path.file_name()
            .unwrap_or(path.as_os_str())
            .to_string_lossy()
            .into_owned()
    };
    let (message, detail) = match failures.as_slice() {
        [] => return,
        [(path, err)] => (
            format!("“{}” couldn’t be opened.", name(path)),
            format!("{err:#}"),
        ),
        _ => (
            format!("{} documents couldn’t be opened.", failures.len()),
            failures
                .iter()
                .map(|(path, err)| format!("{}: {err:#}", name(path)))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
    };
    alert(PromptLevel::Critical, &message, &detail, cx);
}

/// Show an alert on the active window. An alert needs a window, so an
/// untitled one opens if none exists.
fn alert(level: PromptLevel, message: &str, detail: &str, cx: &mut App) {
    let Some(host) = host_window(cx) else {
        eprintln!("tern: {message} {detail}");
        return;
    };
    host.update(cx, |_, window, cx| {
        let answer = window.prompt(level, message, Some(detail), &[PromptButton::ok("OK")], cx);
        cx.spawn(async move |_, _| answer.await.ok()).detach();
    })
    .ok();
}

/// Open `path` (or an untitled document) in a window, or activate the window
/// that already shows it.
fn open_window(path: Option<PathBuf>, cx: &mut App) -> anyhow::Result<()> {
    if let Some(handle) = path.as_deref().and_then(|path| window_for_path(path, cx)) {
        handle.update(cx, |_, window, _| window.activate_window())?;
        return Ok(());
    }
    let document = match &path {
        Some(path) if path.exists() => Document::open(path)?,
        // A path that doesn't exist yet becomes a new document saved there.
        Some(path) => {
            let mut doc = Document::new();
            doc.save_as(path)?;
            doc
        }
        None => Document::new(),
    };
    let recovery = cx
        .try_global::<Recovery>()
        .map(|recovery| recovery.0.slot());
    show_window(document, recovery, cx)?;
    Ok(())
}

/// Show `document` in a new window. Does no file I/O.
fn show_window(
    document: Document,
    recovery: Option<RecoverySlot>,
    cx: &mut App,
) -> anyhow::Result<WindowHandle<Workspace>> {
    let bounds = Bounds::centered(None, size(px(1100.), px(780.)), cx);
    let options = WindowOptions {
        window_bounds: Some(WindowBounds::Windowed(bounds)),
        titlebar: Some(TitlebarOptions {
            title: Some(document.title().into()),
            appears_transparent: true,
            traffic_light_position: Some(point(px(14.), px(12.))),
        }),
        window_min_size: Some(size(px(480.), px(320.))),
        app_id: Some("dev.tern.Tern".into()),
        ..Default::default()
    };

    let handle = cx.open_window(options, |window, cx| {
        let workspace = cx.new(|cx| Workspace::new(document, recovery, window, cx));
        let focus = workspace.read(cx).editor().focus_handle(cx);
        window.focus(&focus);
        workspace
    })?;
    Ok(handle)
}

fn prompt_and_open(cx: &mut App) {
    let receiver = cx.prompt_for_paths(PathPromptOptions {
        files: true,
        directories: false,
        multiple: true,
        prompt: Some("Open".into()),
    });
    cx.spawn(async move |cx| {
        if let Ok(Ok(Some(paths))) = receiver.await {
            cx.update(|cx| open_paths(paths, cx)).ok();
        }
    })
    .detach();
}

fn bind_keys(cx: &mut App) {
    let ed = Some("Editor");
    let field = Some("FindBar");
    cx.bind_keys([
        // App
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-n", NewWindow, None),
        KeyBinding::new("cmd-o", Open, None),
        KeyBinding::new("cmd-s", Save, None),
        KeyBinding::new("cmd-shift-s", SaveAs, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-\\", ToggleOutline, None),
        KeyBinding::new("cmd-/", ToggleView, None),
        KeyBinding::new("cmd-h", Hide, None),
        KeyBinding::new("alt-cmd-h", HideOthers, None),
        KeyBinding::new("cmd-m", Minimize, None),
        KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
        KeyBinding::new("cmd-?", OpenHelp, None),
        KeyBinding::new("cmd-f", Find, None),
        KeyBinding::new("cmd-g", FindNext, None),
        KeyBinding::new("cmd-shift-g", FindPrevious, None),
        // Find field
        KeyBinding::new("enter", FindNext, field),
        KeyBinding::new("shift-enter", FindPrevious, field),
        KeyBinding::new("escape", CloseFind, field),
        KeyBinding::new("backspace", Backspace, field),
        KeyBinding::new("cmd-a", SelectAll, field),
        KeyBinding::new("cmd-c", Copy, field),
        KeyBinding::new("cmd-v", Paste, field),
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, field),
        // Editing
        KeyBinding::new("backspace", Backspace, ed),
        KeyBinding::new("shift-backspace", Backspace, ed),
        KeyBinding::new("delete", Delete, ed),
        KeyBinding::new("ctrl-d", Delete, ed),
        KeyBinding::new("alt-backspace", DeleteWordLeft, ed),
        KeyBinding::new("cmd-backspace", DeleteToLineStart, ed),
        KeyBinding::new("enter", Newline, ed),
        KeyBinding::new("tab", Tab, ed),
        KeyBinding::new("shift-tab", Outdent, ed),
        // Motion
        KeyBinding::new("left", Left, ed),
        KeyBinding::new("right", Right, ed),
        KeyBinding::new("up", Up, ed),
        KeyBinding::new("down", Down, ed),
        KeyBinding::new("ctrl-b", Left, ed),
        KeyBinding::new("ctrl-f", Right, ed),
        KeyBinding::new("ctrl-p", Up, ed),
        KeyBinding::new("ctrl-n", Down, ed),
        KeyBinding::new("shift-left", SelectLeft, ed),
        KeyBinding::new("shift-right", SelectRight, ed),
        KeyBinding::new("shift-up", SelectUp, ed),
        KeyBinding::new("shift-down", SelectDown, ed),
        KeyBinding::new("alt-left", WordLeft, ed),
        KeyBinding::new("alt-right", WordRight, ed),
        KeyBinding::new("alt-shift-left", SelectWordLeft, ed),
        KeyBinding::new("alt-shift-right", SelectWordRight, ed),
        KeyBinding::new("cmd-left", LineStart, ed),
        KeyBinding::new("cmd-right", LineEnd, ed),
        KeyBinding::new("ctrl-a", LineStart, ed),
        KeyBinding::new("ctrl-e", LineEnd, ed),
        KeyBinding::new("home", LineStart, ed),
        KeyBinding::new("end", LineEnd, ed),
        KeyBinding::new("cmd-shift-left", SelectLineStart, ed),
        KeyBinding::new("cmd-shift-right", SelectLineEnd, ed),
        KeyBinding::new("cmd-up", DocStart, ed),
        KeyBinding::new("cmd-down", DocEnd, ed),
        KeyBinding::new("cmd-shift-up", SelectDocStart, ed),
        KeyBinding::new("cmd-shift-down", SelectDocEnd, ed),
        KeyBinding::new("cmd-a", SelectAll, ed),
        // Clipboard & history
        KeyBinding::new("cmd-c", Copy, ed),
        KeyBinding::new("cmd-x", Cut, ed),
        KeyBinding::new("cmd-v", Paste, ed),
        KeyBinding::new("cmd-z", Undo, ed),
        KeyBinding::new("cmd-shift-z", Redo, ed),
        // Formatting
        KeyBinding::new("cmd-b", Bold, ed),
        KeyBinding::new("cmd-i", Italic, ed),
        KeyBinding::new("cmd-e", Code, ed),
        KeyBinding::new("cmd-shift-x", Strikethrough, ed),
        KeyBinding::new("cmd-k", Link, ed),
        KeyBinding::new("cmd-1", Heading1, ed),
        KeyBinding::new("cmd-2", Heading2, ed),
        KeyBinding::new("cmd-3", Heading3, ed),
        KeyBinding::new("cmd-0", Paragraph, ed),
        KeyBinding::new("ctrl-cmd-space", ShowCharacterPalette, ed),
    ]);
}

fn set_menus(cx: &mut App) {
    cx.set_menus(menus());
}

/// AppKit adds Edit › Emoji & Symbols and View › Enter Full Screen on its own,
/// so those items are left out here to avoid duplicates.
fn menus() -> Vec<Menu> {
    vec![
        Menu {
            name: "Tern".into(),
            items: vec![
                MenuItem::action("About Tern", About),
                MenuItem::separator(),
                MenuItem::os_submenu("Services", SystemMenuType::Services),
                MenuItem::separator(),
                MenuItem::action("Hide Tern", Hide),
                MenuItem::action("Hide Others", HideOthers),
                MenuItem::action("Show All", ShowAll),
                MenuItem::separator(),
                MenuItem::action("Quit Tern", Quit),
            ],
        },
        Menu {
            name: "File".into(),
            items: vec![
                MenuItem::action("New", NewWindow),
                MenuItem::action("Open…", Open),
                MenuItem::separator(),
                MenuItem::action("Save", Save),
                MenuItem::action("Save As…", SaveAs),
                MenuItem::separator(),
                MenuItem::action("Close Window", CloseWindow),
            ],
        },
        Menu {
            name: "Edit".into(),
            items: vec![
                MenuItem::action("Undo", Undo),
                MenuItem::action("Redo", Redo),
                MenuItem::separator(),
                MenuItem::action("Cut", Cut),
                MenuItem::action("Copy", Copy),
                MenuItem::action("Paste", Paste),
                MenuItem::action("Select All", SelectAll),
                MenuItem::separator(),
                MenuItem::submenu(Menu {
                    name: "Find".into(),
                    items: vec![
                        MenuItem::action("Find…", Find),
                        MenuItem::action("Find Next", FindNext),
                        MenuItem::action("Find Previous", FindPrevious),
                    ],
                }),
            ],
        },
        Menu {
            name: "Format".into(),
            items: vec![
                MenuItem::action("Bold", Bold),
                MenuItem::action("Italic", Italic),
                MenuItem::action("Code", Code),
                MenuItem::action("Strikethrough", Strikethrough),
                MenuItem::action("Link", Link),
                MenuItem::separator(),
                MenuItem::action("Heading 1", Heading1),
                MenuItem::action("Heading 2", Heading2),
                MenuItem::action("Heading 3", Heading3),
                MenuItem::action("Paragraph", Paragraph),
            ],
        },
        Menu {
            name: "View".into(),
            items: vec![
                MenuItem::action("Toggle Source / Formatted", ToggleView),
                MenuItem::action("Toggle Outline", ToggleOutline),
            ],
        },
        // GPUI makes the menu titled exactly "Window" the app's windows menu,
        // which is where AppKit lists the open windows.
        Menu {
            name: "Window".into(),
            items: vec![
                MenuItem::separator(),
                MenuItem::action("Minimize", Minimize),
                MenuItem::action("Zoom", Zoom),
            ],
        },
        Menu {
            name: "Help".into(),
            items: vec![MenuItem::action("Tern Help", OpenHelp)],
        },
    ]
}

#[cfg(test)]
mod tests {
    use std::cell::RefCell;
    use std::time::Duration;

    use gpui::{EntityInputHandler, Task, TestAppContext};

    use super::*;

    /// A fresh directory holding an empty file for each of `names`.
    fn scratch(test: &str, names: &[&str]) -> (PathBuf, Vec<PathBuf>) {
        let dir = std::env::temp_dir().join(format!("tern-{test}-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let files = names
            .iter()
            .map(|name| {
                let path = dir.join(name);
                std::fs::write(&path, "").unwrap();
                path
            })
            .collect();
        (dir, files)
    }

    fn open(path: &Path, cx: &mut TestAppContext) -> WindowHandle<Workspace> {
        cx.update(|cx| {
            open_window(Some(path.to_path_buf()), cx).unwrap();
            window_for_path(path, cx).unwrap()
        })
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

    fn leave_snapshot(dir: &Path, path: Option<&Path>, typed: &str) {
        let mut document = path.map_or_else(Document::new, |path| Document::open(path).unwrap());
        document.insert(typed);
        let draft = RecoveryStore::new(dir).slot().capture(&document).unwrap();
        assert!(draft.write().unwrap());
    }

    use tern_core::recovery::snapshot_texts as snapshots;

    /// (path, text, unsaved) for every open window.
    fn shown(cx: &mut TestAppContext) -> Vec<(Option<PathBuf>, String, bool)> {
        let mut shown: Vec<_> = cx.update(|cx| {
            workspaces(cx)
                .map(|handle| {
                    let workspace = handle.read(cx).unwrap();
                    let document = workspace.editor().read(cx).document();
                    let path = document.path().map(Path::to_path_buf);
                    (path, document.text(), document.is_dirty())
                })
                .collect()
        });
        shown.sort();
        shown
    }

    /// Start a quit whose final step records that it ran.
    fn start_quit(cx: &mut TestAppContext) -> (Task<bool>, Rc<Cell<bool>>) {
        let quit = Rc::new(Cell::new(false));
        let flag = quit.clone();
        let task = cx
            .spawn(|mut cx| async move { settle_unsaved(&mut cx, move |_| flag.set(true)).await });
        cx.run_until_parked();
        (task, quit)
    }

    fn answer(asked_about: &str, button: &str, cx: &mut TestAppContext) {
        let (message, _) = cx.pending_prompt().expect("a save-changes prompt");
        assert!(
            message.contains(asked_about),
            "expected {asked_about}: {message}"
        );
        cx.simulate_prompt_answer(button);
        cx.run_until_parked();
    }

    #[gpui::test]
    async fn quit_with_nothing_unsaved_quits_without_asking(cx: &mut TestAppContext) {
        let (dir, files) = scratch("quit-clean", &["a.md"]);
        open(&files[0], cx);
        let (task, quit) = start_quit(cx);
        assert!(!cx.has_pending_prompt());
        assert!(task.await);
        assert!(quit.get());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn quit_cancel_aborts(cx: &mut TestAppContext) {
        let (dir, files) = scratch("quit-cancel", &["a.md", "b.md"]);
        for path in &files {
            let handle = open(path, cx);
            type_text(handle, "x", cx);
        }
        let (task, quit) = start_quit(cx);
        answer("a.md", "Cancel", cx);
        assert!(!cx.has_pending_prompt(), "stops asking after Cancel");
        assert!(!task.await);
        assert!(!quit.get());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn quit_asks_again_about_edits_made_while_another_window_was_asking(
        cx: &mut TestAppContext,
    ) {
        let (dir, files) = scratch("quit-rescan", &["a.md", "b.md", "c.md"]);
        let a = open(&files[0], cx);
        let b = open(&files[1], cx);
        let c = open(&files[2], cx);
        type_text(a, "x", cx);
        type_text(b, "x", cx);
        let (task, quit) = start_quit(cx);

        answer("a.md", "Don’t Save", cx);
        // b.md's sheet is up: edit a.md again and c.md (clean at ⌘Q).
        type_text(a, "y", cx);
        type_text(c, "z", cx);
        answer("b.md", "Don’t Save", cx);
        assert!(!quit.get(), "edits made during the prompt are not dropped");

        answer("a.md", "Don’t Save", cx);
        assert!(!quit.get());
        answer("c.md", "Don’t Save", cx);
        assert!(task.await);
        assert!(quit.get());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn quit_save_writes_the_file_then_quits(cx: &mut TestAppContext) {
        let (dir, files) = scratch("quit-save", &["a.md"]);
        let a = open(&files[0], cx);
        type_text(a, "x", cx);
        let (task, quit) = start_quit(cx);

        answer("a.md", "Save", cx);
        assert!(task.await);
        assert!(quit.get());
        assert!(std::fs::read_to_string(&files[0]).unwrap().starts_with('x'));
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn quit_stops_when_save_fails(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let (dir, files) = scratch("quit-save-fails", &["a.md"]);
        let a = open(&files[0], cx);
        type_text(a, "x", cx);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();
        let (task, quit) = start_quit(cx);

        answer("a.md", "Save", cx);
        let (message, _) = cx.pending_prompt().expect("a save-failed alert");
        assert_eq!(message, "The document could not be saved.");
        cx.simulate_prompt_answer("OK");
        cx.run_until_parked();
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(!quit.get(), "quit ran although the save failed");
        assert!(!cx.has_pending_prompt(), "no re-ask after a failed save");
        assert!(!task.await);
        let dirty = a
            .update(cx, |w, _, cx| w.editor().read(cx).document().is_dirty())
            .unwrap();
        assert!(dirty, "the unsaved edit is still there");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn quit_stops_when_overwriting_an_outside_change_is_cancelled(cx: &mut TestAppContext) {
        let (dir, files) = scratch("quit-changed-on-disk", &["a.md"]);
        let a = open(&files[0], cx);
        std::fs::write(&files[0], "from another app").unwrap();
        type_text(a, "x", cx);
        let (task, quit) = start_quit(cx);

        answer("a.md", "Save", cx);
        answer(
            "“a.md” has been changed by another application.",
            "Cancel",
            cx,
        );
        assert!(!quit.get(), "quit ran although the save was cancelled");
        assert!(!cx.has_pending_prompt());
        assert!(!task.await);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            "from another app"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn quit_asks_about_windows_opened_during_the_quit(cx: &mut TestAppContext) {
        let (dir, files) = scratch("quit-new-window", &["a.md", "b.md"]);
        let a = open(&files[0], cx);
        type_text(a, "x", cx);
        let (task, quit) = start_quit(cx);

        let b = open(&files[1], cx);
        type_text(b, "x", cx);
        answer("a.md", "Don’t Save", cx);
        assert!(!quit.get());
        answer("b.md", "Cancel", cx);
        assert!(!task.await);
        assert!(!quit.get());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn quit_after_dont_save_leaves_no_snapshot(cx: &mut TestAppContext) {
        let (dir, files) = scratch("quit-recovery", &["a.md"]);
        let recovery = dir.join("recovery");
        cx.update(|cx| enable_recovery(recovery.clone(), cx))
            .unwrap();
        let a = open(&files[0], cx);
        type_text(a, "x", cx);
        cx.executor().advance_clock(Duration::from_secs(2));
        assert_eq!(snapshots(&recovery), ["x"]);
        let (task, quit) = start_quit(cx);

        answer("a.md", "Don’t Save", cx);
        assert!(task.await);
        assert!(quit.get());
        cx.update(|cx| cx.shutdown());
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn a_cancelled_quit_keeps_the_snapshot_of_a_window_answered_dont_save(
        cx: &mut TestAppContext,
    ) {
        let (dir, files) = scratch("quit-cancel-recovery", &["a.md", "b.md"]);
        let recovery = dir.join("recovery");
        cx.update(|cx| enable_recovery(recovery.clone(), cx))
            .unwrap();
        let a = open(&files[0], cx);
        let b = open(&files[1], cx);
        type_text(a, "a", cx);
        type_text(b, "b", cx);
        cx.executor().advance_clock(Duration::from_secs(2));
        assert_eq!(snapshots(&recovery), ["a", "b"]);
        let (task, quit) = start_quit(cx);

        answer("a.md", "Don’t Save", cx);
        answer("b.md", "Cancel", cx);
        assert!(!task.await);
        assert!(!quit.get());
        assert_eq!(snapshots(&recovery), ["a", "b"], "after the cancelled quit");
        cx.update(|cx| cx.shutdown());
        assert_eq!(snapshots(&recovery), ["a", "b"], "after the quit flush");
        std::fs::remove_dir_all(dir).ok();
    }

    /// Every reply Tern sent AppKit, each with the snapshots on disk as it was sent.
    type Replies = Rc<RefCell<Vec<(bool, Vec<String>)>>>;

    /// App actions registered, autosave on, and one dirty, snapshotted window
    /// per name, typed with the name's first letter.
    fn quit_scene(
        test: &str,
        names: &[&str],
        cx: &mut TestAppContext,
    ) -> (PathBuf, Vec<PathBuf>, PathBuf, Replies) {
        let (dir, files) = scratch(test, names);
        let recovery = dir.join("recovery");
        cx.update(|cx| {
            bind_keys(cx);
            register_app_actions(cx);
            enable_recovery(recovery.clone(), cx)
        })
        .unwrap();
        for (path, name) in files.iter().zip(names) {
            let handle = open(path, cx);
            type_text(handle, &name[..1], cx);
        }
        cx.executor().advance_clock(Duration::from_secs(2));
        let replies = Replies::default();
        mac_quit::on_reply({
            let (replies, recovery) = (replies.clone(), recovery.clone());
            move |terminate| replies.borrow_mut().push((terminate, snapshots(&recovery)))
        });
        (dir, files, recovery, replies)
    }

    /// Quit the way the Dock's Quit or a logout does: AppKit asks gpui's app
    /// delegate, which must hold the quit until Tern replies.
    fn appkit_quit(cx: &mut TestAppContext) {
        assert_eq!(
            mac_quit::appkit_asks_to_terminate(),
            mac_quit::TERMINATE_LATER
        );
        cx.run_until_parked();
    }

    #[gpui::test]
    fn appkit_quit_dont_save_removes_the_snapshot_before_replying_yes(cx: &mut TestAppContext) {
        let (dir, _, recovery, replies) = quit_scene("appkit-dont-save", &["a.md"], cx);
        assert_eq!(snapshots(&recovery), ["a"]);

        appkit_quit(cx);
        answer("a.md", "Don’t Save", cx);
        assert_eq!(*replies.borrow(), [(true, vec![])]);
        cx.update(|cx| cx.shutdown());
        assert!(
            snapshots(&recovery).is_empty(),
            "the quit flush wrote it back"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn appkit_quit_save_writes_the_file_and_its_snapshot_is_gone_when_replying_yes(
        cx: &mut TestAppContext,
    ) {
        let (dir, files, recovery, replies) = quit_scene("appkit-save", &["a.md"], cx);

        appkit_quit(cx);
        answer("a.md", "Save", cx);
        assert_eq!(*replies.borrow(), [(true, vec![])]);
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), "a");
        cx.update(|cx| cx.shutdown());
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn appkit_quit_cancel_replies_no_keeps_every_snapshot_and_asks_next_time(
        cx: &mut TestAppContext,
    ) {
        let (dir, _, recovery, replies) = quit_scene("appkit-cancel", &["a.md", "b.md"], cx);

        appkit_quit(cx);
        answer("a.md", "Don’t Save", cx);
        answer("b.md", "Cancel", cx);
        assert_eq!(*replies.borrow(), [(false, vec!["a".into(), "b".into()])]);
        assert!(!cx.has_pending_prompt());

        appkit_quit(cx);
        answer("a.md", "Cancel", cx);
        assert_eq!(replies.borrow().len(), 2);
        cx.update(|cx| cx.shutdown());
        assert_eq!(snapshots(&recovery), ["a", "b"], "after the quit flush");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn appkit_quit_asks_before_overwriting_an_outside_change(cx: &mut TestAppContext) {
        let (dir, files, recovery, replies) = quit_scene("appkit-changed-on-disk", &["a.md"], cx);
        std::fs::write(&files[0], "from another app").unwrap();
        let changed = "“a.md” has been changed by another application.";

        appkit_quit(cx);
        answer("a.md", "Save", cx);
        answer(changed, "Cancel", cx);
        assert_eq!(*replies.borrow(), [(false, vec!["a".into()])]);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            "from another app"
        );

        appkit_quit(cx);
        answer("a.md", "Save", cx);
        answer(changed, "Overwrite", cx);
        assert_eq!(replies.borrow()[1], (true, vec![]));
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), "a");
        cx.update(|cx| cx.shutdown());
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn appkit_quit_replies_no_when_the_save_fails(cx: &mut TestAppContext) {
        use std::os::unix::fs::PermissionsExt;
        let (dir, _, recovery, replies) = quit_scene("appkit-save-fails", &["a.md"], cx);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o555)).unwrap();

        appkit_quit(cx);
        answer("a.md", "Save", cx);
        answer("The document could not be saved.", "OK", cx);
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert_eq!(*replies.borrow(), [(false, vec!["a".into()])]);
        assert!(!cx.has_pending_prompt());
        assert_eq!(snapshots(&recovery), ["a"]);
        std::fs::remove_dir_all(dir).ok();
    }

    /// Quit by ⌘Q or the menu's Quit Tern, and check it asks once. The
    /// `terminate:` that the quit then sends reaches the delegate, which must
    /// let it through without asking again.
    fn quit_asks_once(test: &str, from_menu: bool, cx: &mut TestAppContext) {
        let (dir, _, recovery, replies) = quit_scene(test, &["a.md"], cx);
        let a = cx.update(|cx| workspaces(cx).next().unwrap());
        if from_menu {
            cx.dispatch_action(a.into(), Quit);
        } else {
            cx.simulate_keystrokes(a.into(), "cmd-q");
        }
        cx.run_until_parked();
        answer("a.md", "Don’t Save", cx);
        assert!(snapshots(&recovery).is_empty());

        assert_eq!(
            mac_quit::appkit_asks_to_terminate(),
            mac_quit::TERMINATE_NOW,
            "the quit's own terminate: asked again"
        );
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
        assert!(replies.borrow().is_empty(), "no AppKit quit was waiting");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn cmd_q_asks_once(cx: &mut TestAppContext) {
        quit_asks_once("quit-once-key", false, cx);
    }

    #[gpui::test]
    fn quit_tern_menu_asks_once(cx: &mut TestAppContext) {
        quit_asks_once("quit-once-menu", true, cx);
    }

    #[gpui::test]
    fn an_appkit_quit_during_a_cmd_q_prompt_waits_for_dont_save(cx: &mut TestAppContext) {
        let (dir, _, recovery, replies) = quit_scene("integ-cmdq-appkit-ds", &["a.md"], cx);
        let a = cx.update(|cx| workspaces(cx).next().unwrap());
        cx.simulate_keystrokes(a.into(), "cmd-q");
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        appkit_quit(cx);
        answer("a.md", "Don’t Save", cx);
        assert!(!cx.has_pending_prompt(), "second prompt");
        assert_eq!(*replies.borrow(), [(true, vec![])]);
        cx.update(|cx| cx.shutdown());
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn an_appkit_quit_during_a_cmd_q_prompt_is_cancelled_with_it(cx: &mut TestAppContext) {
        let (dir, _, recovery, replies) = quit_scene("integ-cmdq-appkit-c", &["a.md"], cx);
        let a = cx.update(|cx| workspaces(cx).next().unwrap());
        cx.simulate_keystrokes(a.into(), "cmd-q");
        cx.run_until_parked();
        appkit_quit(cx);
        answer("a.md", "Cancel", cx);
        assert!(!cx.has_pending_prompt());
        assert_eq!(*replies.borrow(), [(false, vec!["a".to_string()])]);
        cx.simulate_keystrokes(a.into(), "cmd-q");
        cx.run_until_parked();
        answer("a.md", "Don’t Save", cx);
        assert_eq!(replies.borrow().len(), 1, "a reply nobody waited for");
        assert_eq!(
            mac_quit::appkit_asks_to_terminate(),
            mac_quit::TERMINATE_NOW
        );
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn a_repeated_appkit_quit_asks_once_and_replies_once(cx: &mut TestAppContext) {
        let (dir, _, recovery, replies) = quit_scene("integ-double-appkit", &["a.md", "b.md"], cx);
        appkit_quit(cx);
        appkit_quit(cx);
        answer("a.md", "Don’t Save", cx);
        appkit_quit(cx);
        answer("b.md", "Don’t Save", cx);
        assert!(!cx.has_pending_prompt());
        assert_eq!(*replies.borrow(), [(true, vec![])]);
        cx.update(|cx| cx.shutdown());
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn an_appkit_quit_while_a_close_sheet_is_up_is_refused(cx: &mut TestAppContext) {
        let (dir, _, recovery, replies) = quit_scene("integ-close-sheet", &["a.md"], cx);
        let a = cx.update(|cx| workspaces(cx).next().unwrap());
        cx.dispatch_action(a.into(), CloseWindow);
        cx.run_until_parked();
        assert!(cx.has_pending_prompt());
        appkit_quit(cx);
        assert_eq!(*replies.borrow(), [(false, vec!["a".to_string()])]);
        answer("a.md", "Cancel", cx);
        assert_eq!(replies.borrow().len(), 1);
        appkit_quit(cx);
        answer("a.md", "Don’t Save", cx);
        assert_eq!(replies.borrow()[1], (true, vec![]));
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn an_appkit_quit_with_no_windows_replies_yes(cx: &mut TestAppContext) {
        let (dir, _, _, replies) = quit_scene("integ-no-windows", &[], cx);
        appkit_quit(cx);
        assert!(!cx.has_pending_prompt());
        assert_eq!(*replies.borrow(), [(true, vec![])]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn quit_tern_during_an_appkit_quit_adds_no_second_prompt(cx: &mut TestAppContext) {
        let (dir, _, _, replies) = quit_scene("appkit-then-menu", &["a.md"], cx);
        let a = cx.update(|cx| workspaces(cx).next().unwrap());

        appkit_quit(cx);
        cx.dispatch_action(a.into(), Quit);
        cx.run_until_parked();
        answer("a.md", "Don’t Save", cx);
        assert!(!cx.has_pending_prompt());
        assert_eq!(*replies.borrow(), [(true, vec![])]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn restore_opens_each_snapshot_unsaved_and_save_removes_it(cx: &mut TestAppContext) {
        let (dir, files) = scratch("restore", &["a.md", "b.md"]);
        std::fs::write(&files[0], "disk a").unwrap();
        std::fs::write(&files[1], "disk b").unwrap();
        let recovery = dir.join("recovery");
        leave_snapshot(&recovery, Some(&files[0]), "typed a, ");
        leave_snapshot(&recovery, Some(&files[1]), "typed b, ");

        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to 2 documents.");
        assert_eq!(
            detail,
            "Save to keep them. Files on disk stay as they were until you do."
        );
        cx.simulate_prompt_answer("OK");
        assert_eq!(
            shown(cx),
            [
                (Some(files[0].clone()), "typed a, disk a".to_owned(), true),
                (Some(files[1].clone()), "typed b, disk b".to_owned(), true),
            ]
        );
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), "disk a");
        assert_eq!(std::fs::read_to_string(&files[1]).unwrap(), "disk b");

        let a = cx.update(|cx| window_for_path(&files[0], cx)).unwrap();
        let outcome = a
            .update(cx, |workspace, window, cx| {
                workspace.confirm_close(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        answer("a.md", "Save", cx);
        assert_eq!(outcome.await, CloseOutcome::NothingToLose);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            "typed a, disk a"
        );
        assert_eq!(snapshots(&recovery), ["typed b, disk b"]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn a_file_changed_since_its_snapshot_restores_as_a_copy_that_saving_never_writes_over(
        cx: &mut TestAppContext,
    ) {
        let (dir, files) = scratch("restore-changed", &["a.md"]);
        std::fs::write(&files[0], "disk a").unwrap();
        let recovery = dir.join("recovery");
        leave_snapshot(&recovery, Some(&files[0]), "typed, ");
        std::fs::write(&files[0], "edited elsewhere").unwrap();

        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to “a.md”.");
        assert!(
            detail.contains(
                "“a.md” changed or is missing on disk since Tern last opened or saved it"
            ),
            "names the changed file: {detail}"
        );
        cx.simulate_prompt_answer("OK");
        assert_eq!(shown(cx), [(None, "typed, disk a".to_owned(), true)]);
        let copy = cx.update(|cx| workspaces(cx).next()).unwrap();
        let title = copy
            .read_with(cx, |w, cx| w.editor().read(cx).document().title())
            .unwrap();
        assert_eq!(title, "a.md (recovered)");

        let outcome = copy
            .update(cx, |workspace, window, cx| {
                workspace.confirm_close(window, cx)
            })
            .unwrap();
        cx.run_until_parked();
        answer("a.md (recovered)", "Save", cx);
        let saved_as = dir.join("a copy.md");
        cx.simulate_new_path_selection(|directory| {
            assert_eq!(directory, dir, "suggests the original folder");
            Some(saved_as.clone())
        });
        assert_eq!(outcome.await, CloseOutcome::NothingToLose);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            "edited elsewhere"
        );
        assert_eq!(std::fs::read_to_string(&saved_as).unwrap(), "typed, disk a");
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn an_outside_change_before_the_crash_is_never_saved_over_and_one_after_launch_asks(
        cx: &mut TestAppContext,
    ) {
        let (dir, files) = scratch("restore-outside-change", &["a.md", "b.md"]);
        std::fs::write(&files[0], "disk a").unwrap();
        std::fs::write(&files[1], "disk b").unwrap();
        let recovery = dir.join("recovery");
        let mut a = Document::open(&files[0]).unwrap();
        a.insert("typed a, ");
        std::fs::write(&files[0], "edited elsewhere before the crash").unwrap();
        let draft = RecoveryStore::new(&recovery).slot().capture(&a).unwrap();
        assert!(draft.write().unwrap());
        leave_snapshot(&recovery, Some(&files[1]), "typed b, ");

        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("OK");
        assert_eq!(
            shown(cx),
            [
                (None, "typed a, disk a".to_owned(), true),
                (Some(files[1].clone()), "typed b, disk b".to_owned(), true),
            ]
        );

        std::fs::write(&files[1], "edited elsewhere after launch").unwrap();
        let b = cx.update(|cx| window_for_path(&files[1], cx)).unwrap();
        let close = |cx: &mut TestAppContext| {
            let outcome = b
                .update(cx, |workspace, window, cx| {
                    workspace.confirm_close(window, cx)
                })
                .unwrap();
            cx.run_until_parked();
            answer("b.md", "Save", cx);
            outcome
        };
        let changed = "“b.md” has been changed by another application.";
        let outcome = close(cx);
        answer(changed, "Cancel", cx);
        assert_eq!(outcome.await, CloseOutcome::Cancel);
        assert_eq!(
            std::fs::read_to_string(&files[1]).unwrap(),
            "edited elsewhere after launch"
        );
        assert_eq!(snapshots(&recovery), ["typed a, disk a", "typed b, disk b"]);

        let outcome = close(cx);
        answer(changed, "Overwrite", cx);
        assert_eq!(outcome.await, CloseOutcome::NothingToLose);
        assert_eq!(
            std::fs::read_to_string(&files[1]).unwrap(),
            "typed b, disk b"
        );
        assert_eq!(snapshots(&recovery), ["typed a, disk a"]);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            "edited elsewhere before the crash"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    async fn a_file_unsaved_in_two_crashed_terns_binds_only_the_newer_window(
        cx: &mut TestAppContext,
    ) {
        let (dir, files) = scratch("restore-twice", &["a.md"]);
        std::fs::write(&files[0], "disk a").unwrap();
        let recovery = dir.join("recovery");
        leave_snapshot(&recovery, Some(&files[0]), "older, ");
        leave_snapshot(&recovery, Some(&files[0]), "newer, ");

        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to 2 documents.");
        assert!(
            detail.contains(
                "Another window has newer changes to “a.md”, so the older ones open as \
                 “a.md (recovered)”."
            ),
            "explains the copy: {detail}"
        );
        assert!(!detail.contains("changed or is missing"), "{detail}");
        cx.simulate_prompt_answer("OK");
        assert_eq!(
            shown(cx),
            [
                (None, "older, disk a".to_owned(), true),
                (Some(files[0].clone()), "newer, disk a".to_owned(), true),
            ]
        );

        let save = |handle: WindowHandle<Workspace>, cx: &mut TestAppContext| {
            let outcome = handle
                .update(cx, |workspace, window, cx| {
                    workspace.confirm_close(window, cx)
                })
                .unwrap();
            cx.run_until_parked();
            cx.simulate_prompt_answer("Save");
            cx.run_until_parked();
            outcome
        };
        let bound = cx.update(|cx| window_for_path(&files[0], cx)).unwrap();
        assert_eq!(save(bound, cx).await, CloseOutcome::NothingToLose);
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), "newer, disk a");

        let copy = cx.update(|cx| {
            workspaces(cx).find(|handle| {
                let workspace = handle.read(cx).unwrap();
                workspace.editor().read(cx).document().path().is_none()
            })
        });
        let outcome = save(copy.expect("an unbound copy"), cx);
        let saved_as = dir.join("a copy.md");
        cx.simulate_new_path_selection(|_| Some(saved_as.clone()));
        assert_eq!(outcome.await, CloseOutcome::NothingToLose);
        assert_eq!(
            std::fs::read_to_string(&files[0]).unwrap(),
            "newer, disk a",
            "saving the older window never writes over the newer one's save"
        );
        assert_eq!(std::fs::read_to_string(&saved_as).unwrap(), "older, disk a");
        assert!(snapshots(&recovery).is_empty());
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn opening_a_missing_file_a_recovered_window_is_bound_to_shows_that_window(
        cx: &mut TestAppContext,
    ) {
        let (dir, files) = scratch("restore-missing", &["a.md"]);
        let recovery = dir.join("recovery");
        let mut document = Document::open(&files[0]).unwrap();
        document.insert("typed");
        // The file was deleted while Tern ran, then Tern crashed.
        std::fs::remove_file(&files[0]).unwrap();
        let draft = RecoveryStore::new(&recovery)
            .slot()
            .capture(&document)
            .unwrap();
        assert!(draft.write().unwrap());
        std::fs::create_dir(dir.join("sub")).unwrap();
        let other_spelling = dir.join("sub/../a.md");

        cx.update(|cx| launch(Some(recovery.clone()), vec![files[0].clone()], cx));
        cx.run_until_parked();
        cx.update(|cx| open_paths(vec![other_spelling], cx));
        cx.run_until_parked();
        let (message, _) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to “a.md”.");
        cx.simulate_prompt_answer("OK");
        assert_eq!(
            shown(cx),
            [(Some(files[0].clone()), "typed".to_owned(), true)]
        );
        assert!(!files[0].exists(), "opening it created the file");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn opening_a_missing_recovered_file_under_another_case_and_normalization_shows_that_window(
        cx: &mut TestAppContext,
    ) {
        let (dir, files) = scratch("restore-missing-folded", &["caf\u{e9}.md"]);
        let other_spelling = dir.join("CAFE\u{301}.MD");
        let one_file = other_spelling.exists();
        let recovery = dir.join("recovery");
        let mut document = Document::open(&files[0]).unwrap();
        document.insert("typed");
        // The file was deleted while Tern ran, then Tern crashed.
        std::fs::remove_file(&files[0]).unwrap();
        let draft = RecoveryStore::new(&recovery)
            .slot()
            .capture(&document)
            .unwrap();
        assert!(draft.write().unwrap());

        cx.update(|cx| launch(Some(recovery.clone()), vec![other_spelling.clone()], cx));
        cx.run_until_parked();
        cx.simulate_prompt_answer("OK");
        let recovered = (Some(files[0].clone()), "typed".to_owned(), true);
        if one_file {
            assert_eq!(shown(cx), [recovered]);
            assert!(!files[0].exists(), "opening it created the file");
        } else {
            assert!(shown(cx).contains(&recovered));
            assert_eq!(shown(cx).len(), 2, "they are two files on this volume");
        }
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn launching_with_two_names_opens_one_window_per_file_the_volume_has(cx: &mut TestAppContext) {
        use std::os::unix::fs::MetadataExt as _;
        // HFS+ keeps these apart and APFS makes them one file.
        let (dir, files) = scratch("launch-two-names", &["Stra\u{df}e.md", "Strasse.md"]);
        let inode = |path: &Path| std::fs::metadata(path).unwrap().ino();
        let one_file = inode(&files[0]) == inode(&files[1]);

        cx.update(|cx| launch(None, files.clone(), cx));
        cx.run_until_parked();
        let windows = shown(cx).len();
        assert_eq!(
            windows,
            if one_file { 1 } else { 2 },
            "one file: {one_file}"
        );
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn a_recovered_copy_restores_as_a_copy_again_and_the_alert_says_why(cx: &mut TestAppContext) {
        let (dir, files) = scratch("restore-copy-again", &["a.md"]);
        std::fs::write(&files[0], "disk a").unwrap();
        let recovery = dir.join("recovery");
        leave_snapshot(&recovery, Some(&files[0]), "typed, ");
        std::fs::write(&files[0], "edited elsewhere").unwrap();
        // A Tern restores that as a copy, edits the copy, and crashes.
        let store = RecoveryStore::new(&recovery);
        let Recovered {
            mut document, slot, ..
        } = store.recover().unwrap().recovered.remove(0);
        document.insert("more ");
        assert!(slot.capture(&document).unwrap().write().unwrap());
        drop((store, slot));

        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to “a.md”.");
        assert_eq!(
            detail,
            "Save to keep them. Files on disk stay as they were until you do. The changes \
             to “a.md” were already a recovered copy, or Tern couldn’t check the file when \
             they were made, so they open as “a.md (recovered)”. Saving a copy asks for a \
             new name."
        );
        cx.simulate_prompt_answer("OK");
        assert_eq!(shown(cx), [(None, "more typed, disk a".to_owned(), true)]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn restore_alert_names_a_single_document(cx: &mut TestAppContext) {
        let (dir, _) = scratch("restore-one", &[]);
        let recovery = dir.join("recovery");
        leave_snapshot(&recovery, None, "draft");

        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let (message, _) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to “Untitled”.");
        cx.simulate_prompt_answer("OK");
        assert_eq!(shown(cx), [(None, "draft".to_owned(), true)]);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn snapshots_that_cannot_be_reopened_now_are_announced_and_come_back_later(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, _) = scratch("restore-skipped", &[]);
        let recovery = dir.join("recovery");
        leave_snapshot(&recovery, None, "one");
        leave_snapshot(&recovery, None, "two");
        // A folder Tern can read but not write, so it can't take them now.
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&recovery, mode(0o500)).unwrap();

        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("an alert about the skipped");
        assert_eq!(message, "Tern couldn’t reopen 2 unsaved documents.");
        assert_eq!(
            detail,
            "Tern keeps them and tries again at the next launch."
        );
        cx.simulate_prompt_answer("OK");
        assert_eq!(shown(cx), [(None, String::new(), false)]);
        assert_eq!(snapshots(&recovery), ["one", "two"]);

        std::fs::set_permissions(&recovery, mode(0o700)).unwrap();
        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let (message, _) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to 2 documents.");
        cx.simulate_prompt_answer("OK");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn a_recovery_folder_that_cannot_be_listed_is_announced_and_comes_back_later(
        cx: &mut TestAppContext,
    ) {
        use std::os::unix::fs::PermissionsExt as _;
        let (dir, _) = scratch("restore-unlistable", &[]);
        let recovery = dir.join("recovery");
        leave_snapshot(&recovery, None, "draft");
        // Writable and searchable but not readable, so `read_dir` fails.
        let mode = |mode| std::fs::Permissions::from_mode(mode);
        std::fs::set_permissions(&recovery, mode(0o300)).unwrap();

        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let alert = cx.pending_prompt();
        std::fs::set_permissions(&recovery, mode(0o700)).unwrap();
        let (message, detail) = alert.expect("an alert about the folder");
        assert_eq!(message, "Tern couldn’t read the recovery folder.");
        assert_eq!(
            detail,
            "Unsaved documents may be waiting there for the next launch."
        );
        cx.simulate_prompt_answer("OK");
        assert_eq!(shown(cx), [(None, String::new(), false)]);
        assert_eq!(snapshots(&recovery), ["draft"]);

        // Autosave stays on for windows opened after the failed listing.
        let untitled = cx.update(|cx| workspaces(cx).next()).unwrap();
        type_text(untitled, "typed", cx);
        cx.executor().advance_clock(Duration::from_secs(2));
        // Tern crashes: its windows and its hold on the folder go, unsaved.
        cx.update(|cx| {
            for window in cx.windows() {
                window
                    .update(cx, |_, window, _| window.remove_window())
                    .unwrap();
            }
            cx.remove_global::<Recovery>();
        });
        cx.run_until_parked();
        cx.update(|cx| launch(Some(recovery.clone()), Vec::new(), cx));
        cx.run_until_parked();
        let (message, _) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to 2 documents.");
        cx.simulate_prompt_answer("OK");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn the_recovery_alert_counts_snapshots_left_for_the_next_launch(cx: &mut TestAppContext) {
        let reopened = |name: &str| Reopened {
            name: name.to_owned(),
            copy: None,
        };
        cx.update(|cx| announce_recovered(&[reopened("a.md")], 1, false, cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to “a.md”.");
        assert_eq!(
            detail,
            "Save to keep them. Files on disk stay as they were until you do. 1 more \
             unsaved document couldn’t be reopened now. Tern keeps it and tries again at \
             the next launch."
        );
        cx.simulate_prompt_answer("OK");

        cx.update(|cx| announce_recovered(&[], 1, false, cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("an alert about the skipped");
        assert_eq!(message, "Tern couldn’t reopen an unsaved document.");
        assert_eq!(detail, "Tern keeps it and tries again at the next launch.");
        cx.simulate_prompt_answer("OK");

        cx.update(|cx| announce_recovered(&[], 0, false, cx));
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    fn the_recovery_alert_says_when_it_couldnt_read_the_whole_folder(cx: &mut TestAppContext) {
        let unlisted = "Tern couldn’t read the whole recovery folder, so more unsaved \
                        documents may be waiting there for the next launch.";
        let reopened = || Reopened {
            name: "a.md".to_owned(),
            copy: None,
        };
        cx.update(|cx| announce_recovered(&[reopened()], 0, true, cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to “a.md”.");
        assert_eq!(
            detail,
            format!("Save to keep them. Files on disk stay as they were until you do. {unlisted}")
        );
        cx.simulate_prompt_answer("OK");

        cx.update(|cx| announce_recovered(&[reopened()], 1, true, cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to “a.md”.");
        assert_eq!(
            detail,
            format!(
                "Save to keep them. Files on disk stay as they were until you do. 1 more \
                 unsaved document couldn’t be reopened now. Tern keeps it and tries again at \
                 the next launch. {unlisted}"
            )
        );
        cx.simulate_prompt_answer("OK");

        cx.update(|cx| announce_recovered(&[], 2, true, cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("an alert about the skipped");
        assert_eq!(message, "Tern couldn’t reopen 2 unsaved documents.");
        assert_eq!(
            detail,
            format!("Tern keeps them and tries again at the next launch. {unlisted}")
        );
        cx.simulate_prompt_answer("OK");

        cx.update(|cx| announce_recovered(&[], 0, true, cx));
        cx.run_until_parked();
        let (message, detail) = cx.pending_prompt().expect("an alert about the folder");
        assert_eq!(message, "Tern couldn’t read the whole recovery folder.");
        assert_eq!(
            detail,
            "Unsaved documents may be waiting there for the next launch."
        );
        cx.simulate_prompt_answer("OK");
    }

    #[gpui::test]
    fn opening_a_recovered_file_activates_its_recovered_window(cx: &mut TestAppContext) {
        let (dir, files) = scratch("restore-reopen", &["a.md"]);
        let recovery = dir.join("recovery");
        leave_snapshot(&recovery, Some(&files[0]), "typed");

        cx.update(|cx| launch(Some(recovery.clone()), vec![files[0].clone()], cx));
        cx.run_until_parked();
        let (message, _) = cx.pending_prompt().expect("a recovery alert");
        assert_eq!(message, "Tern recovered unsaved changes to “a.md”.");
        cx.simulate_prompt_answer("OK");
        assert_eq!(
            shown(cx),
            [(Some(files[0].clone()), "typed".to_owned(), true)]
        );
        assert_eq!(std::fs::read_to_string(&files[0]).unwrap(), "");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn unreadable_launch_file_opens_untitled_and_explains(cx: &mut TestAppContext) {
        let (dir, files) = scratch("open-fail", &["latin1.md"]);
        std::fs::write(&files[0], b"caf\xe9").unwrap();
        cx.update(|cx| open_paths(files.clone(), cx));
        cx.run_until_parked();

        let titles: Vec<String> = cx.update(|cx| {
            workspaces(cx)
                .map(|h| h.read(cx).unwrap().editor().read(cx).document().title())
                .collect()
        });
        assert_eq!(titles, ["Untitled"]);
        let (message, detail) = cx.pending_prompt().expect("an alert");
        assert_eq!(message, "“latin1.md” couldn’t be opened.");
        assert!(detail.contains("UTF-8"), "{detail}");
        cx.simulate_prompt_answer("OK");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn open_failure_alerts_on_an_existing_window(cx: &mut TestAppContext) {
        let (dir, files) = scratch("open-fail-running", &["good.md"]);
        let missing_parent = dir.join("no-such-dir").join("new.md");
        cx.update(|cx| open_paths([files[0].clone(), missing_parent], cx));
        cx.run_until_parked();

        assert_eq!(cx.update(|cx| workspaces(cx).count()), 1);
        let (message, _) = cx.pending_prompt().expect("an alert");
        assert_eq!(message, "“new.md” couldn’t be opened.");
        cx.simulate_prompt_answer("OK");
        std::fs::remove_dir_all(dir).ok();
    }

    /// The items of the menu reached by `path` (a top-level title, then
    /// submenu titles), each with the key equivalent GPUI assigns it from the
    /// keymap. This is not what macOS draws: macOS hides ⌘? next to Tern Help.
    fn rendered_menu(path: &[&str], cx: &App) -> Vec<String> {
        let keymap = cx.key_bindings();
        let keymap = keymap.borrow();
        let mut items = menus()
            .into_iter()
            .find(|menu| menu.name.as_ref() == path[0])
            .expect(path[0])
            .items;
        for name in &path[1..] {
            items = items
                .into_iter()
                .find_map(|item| match item {
                    MenuItem::Submenu(menu) if menu.name.as_ref() == *name => Some(menu.items),
                    _ => None,
                })
                .expect(name);
        }
        items
            .iter()
            .map(|item| match item {
                MenuItem::Separator => "---".to_string(),
                MenuItem::SystemMenu(menu) => menu.name.to_string(),
                MenuItem::Submenu(menu) => format!("{} ▸", menu.name),
                MenuItem::Action { name, action, .. } => {
                    let binding = keymap.bindings_for_action(action.as_ref()).next();
                    match binding.map(|binding| binding.keystrokes()) {
                        Some([keystroke]) => format!("{name} {}", keystroke.unparse()),
                        _ => name.to_string(),
                    }
                }
            })
            .collect()
    }

    #[gpui::test]
    fn menu_bar_has_standard_app_window_and_help_menus(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        cx.update(|cx| {
            assert_eq!(
                rendered_menu(&["Tern"], cx),
                [
                    "About Tern",
                    "---",
                    "Services",
                    "---",
                    "Hide Tern cmd-h",
                    "Hide Others alt-cmd-h",
                    "Show All",
                    "---",
                    "Quit Tern cmd-q",
                ]
            );
            assert_eq!(
                rendered_menu(&["Window"], cx),
                ["---", "Minimize cmd-m", "Zoom"]
            );
            assert_eq!(rendered_menu(&["Help"], cx), ["Tern Help cmd-?"]);
            let titles: Vec<_> = menus().iter().map(|menu| menu.name.to_string()).collect();
            assert_eq!(
                titles,
                ["Tern", "File", "Edit", "Format", "View", "Window", "Help"]
            );
        });
    }

    #[gpui::test]
    fn find_lives_in_an_edit_find_submenu_with_its_keys(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        cx.update(|cx| {
            assert_eq!(
                rendered_menu(&["Edit"], cx),
                [
                    "Undo cmd-z",
                    "Redo cmd-shift-z",
                    "---",
                    "Cut cmd-x",
                    "Copy cmd-c",
                    "Paste cmd-v",
                    "Select All cmd-a",
                    "---",
                    "Find ▸",
                ]
            );
            assert_eq!(
                rendered_menu(&["Edit", "Find"], cx),
                [
                    "Find… cmd-f",
                    "Find Next cmd-g",
                    "Find Previous cmd-shift-g",
                ]
            );
        });
    }

    /// Each chord reaches exactly one action, in one context: no second
    /// binding duplicates it, and no binding in a narrower context shadows it.
    #[gpui::test]
    fn app_find_and_window_keys_each_have_one_binding(cx: &mut TestAppContext) {
        cx.update(bind_keys);
        cx.update(|cx| {
            let keymap = cx.key_bindings();
            let keymap = keymap.borrow();
            for (chord, action, context) in [
                ("cmd-f", "tern::Find", None),
                ("cmd-g", "tern::FindNext", None),
                ("cmd-shift-g", "tern::FindPrevious", None),
                ("escape", "tern::CloseFind", Some("FindBar")),
                ("cmd-h", "tern::Hide", None),
                ("alt-cmd-h", "tern::HideOthers", None),
                ("cmd-m", "tern::Minimize", None),
                ("ctrl-cmd-f", "tern::ToggleFullScreen", None),
                ("cmd-e", "editor::Code", Some("Editor")),
            ] {
                let input = [gpui::Keystroke::parse(chord).unwrap()];
                let found: Vec<_> = keymap
                    .all_bindings_for_input(&input)
                    .iter()
                    .map(|binding| {
                        (
                            binding.action().name().to_string(),
                            binding.predicate().map(|p| p.to_string()),
                        )
                    })
                    .collect();
                assert_eq!(
                    found,
                    [(action.to_string(), context.map(str::to_string))],
                    "{chord}"
                );
            }
        });
    }

    #[gpui::test]
    fn ctrl_cmd_f_toggles_full_screen(cx: &mut TestAppContext) {
        let (dir, files) = scratch("fullscreen", &["a.md"]);
        cx.update(bind_keys);
        let a = open(&files[0], cx);
        let is_fullscreen =
            |cx: &mut TestAppContext| a.update(cx, |_, window, _| window.is_fullscreen()).unwrap();

        cx.simulate_keystrokes(a.into(), "ctrl-cmd-f");
        assert!(is_fullscreen(cx), "enters full screen");
        cx.simulate_keystrokes(a.into(), "ctrl-cmd-f");
        assert!(!is_fullscreen(cx), "exits full screen");
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn help_opens_the_readme(cx: &mut TestAppContext) {
        cx.update(register_app_actions);
        cx.update(|cx| cx.dispatch_action(&OpenHelp));
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://github.com/andrecarocha/tern#readme")
        );
    }

    #[gpui::test]
    fn cmd_question_mark_opens_help(cx: &mut TestAppContext) {
        let (dir, files) = scratch("help-key", &["a.md"]);
        cx.update(|cx| {
            bind_keys(cx);
            register_app_actions(cx);
        });
        let a = open(&files[0], cx);
        cx.simulate_keystrokes(a.into(), "cmd-?");
        assert_eq!(
            cx.opened_url().as_deref(),
            Some("https://github.com/andrecarocha/tern#readme")
        );
        std::fs::remove_dir_all(dir).ok();
    }

    fn assert_about_prompt(cx: &mut TestAppContext) {
        let (message, detail) = cx.pending_prompt().expect("an About prompt");
        assert_eq!(message, "Tern");
        let version = format!("Version {}", env!("CARGO_PKG_VERSION"));
        assert!(detail.contains(&version), "{detail}");
        cx.simulate_prompt_answer("OK");
        cx.run_until_parked();
        assert!(!cx.has_pending_prompt());
    }

    #[gpui::test]
    fn about_shows_the_version_on_the_open_window(cx: &mut TestAppContext) {
        let (dir, files) = scratch("about", &["a.md"]);
        cx.update(register_app_actions);
        let a = open(&files[0], cx);
        cx.dispatch_action(a.into(), About);
        cx.run_until_parked();

        assert_about_prompt(cx);
        assert_eq!(cx.update(|cx| workspaces(cx).count()), 1);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn about_while_about_is_showing_adds_no_second_sheet(cx: &mut TestAppContext) {
        let (dir, files) = scratch("about-twice", &["a.md"]);
        cx.update(register_app_actions);
        let a = open(&files[0], cx);
        cx.dispatch_action(a.into(), About);
        cx.dispatch_action(a.into(), About);
        cx.run_until_parked();
        assert_about_prompt(cx);

        cx.dispatch_action(a.into(), About);
        cx.run_until_parked();
        assert_about_prompt(cx);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn about_works_again_after_the_window_showing_it_closed(cx: &mut TestAppContext) {
        let (dir, files) = scratch("about-closed", &["a.md"]);
        cx.update(register_app_actions);
        let a = open(&files[0], cx);
        cx.dispatch_action(a.into(), About);
        cx.run_until_parked();
        a.update(cx, |_, window, _| window.remove_window()).unwrap();
        cx.run_until_parked();
        assert_eq!(cx.update(|cx| workspaces(cx).count()), 0);

        cx.update(|cx| cx.dispatch_action(&About));
        cx.run_until_parked();
        assert_eq!(
            cx.update(|cx| workspaces(cx).count()),
            1,
            "About opens a window to show itself"
        );
        cx.simulate_prompt_answer("OK");
        assert_about_prompt(cx);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn about_brings_forward_the_window_already_showing_it(cx: &mut TestAppContext) {
        let (dir, files) = scratch("about-behind", &["a.md", "b.md"]);
        cx.update(register_app_actions);
        let a = open(&files[0], cx);
        let b = open(&files[1], cx);
        let is_active = |handle: WindowHandle<Workspace>, cx: &mut TestAppContext| {
            handle
                .update(cx, |_, window, _| window.is_window_active())
                .unwrap()
        };
        a.update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        cx.dispatch_action(a.into(), About);
        cx.run_until_parked();
        b.update(cx, |_, window, _| window.activate_window())
            .unwrap();
        cx.run_until_parked();
        assert!(is_active(b, cx));

        cx.dispatch_action(b.into(), About);
        cx.run_until_parked();
        assert!(
            is_active(a, cx),
            "the window with the About sheet comes forward"
        );
        assert_about_prompt(cx);
        std::fs::remove_dir_all(dir).ok();
    }

    #[gpui::test]
    fn about_with_no_window_opens_one_to_show_it(cx: &mut TestAppContext) {
        cx.update(register_app_actions);
        cx.update(|cx| cx.dispatch_action(&About));
        cx.run_until_parked();

        assert_eq!(cx.update(|cx| workspaces(cx).count()), 1);
        assert_about_prompt(cx);
    }

    fn paths(urls: &[&str]) -> Vec<PathBuf> {
        file_paths_from_urls(&urls.iter().map(|u| u.to_string()).collect::<Vec<_>>())
    }

    #[test]
    fn decodes_file_urls() {
        assert_eq!(
            paths(&["file:///Users/me/My%20Notes/caf%C3%A9.md"]),
            [PathBuf::from("/Users/me/My Notes/café.md")]
        );
    }

    #[test]
    fn keeps_order_and_skips_non_file_urls() {
        assert_eq!(
            paths(&[
                "file:///a.md",
                "https://example.com/b.md",
                "tern://open?path=/c.md",
                "not a url",
                "file:///d.markdown",
            ]),
            [PathBuf::from("/a.md"), PathBuf::from("/d.markdown")]
        );
    }

    #[test]
    fn skips_remote_file_hosts() {
        assert!(paths(&["file://server/share/a.md"]).is_empty());
    }
}
