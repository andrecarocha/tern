//! Tern — a blazing-fast, native Markdown editor.

mod editor;
mod theme;
mod workspace;

use std::path::PathBuf;

use gpui::{
    App, Application, Bounds, Focusable, KeyBinding, Menu, MenuItem, PathPromptOptions,
    SystemMenuType, TitlebarOptions, WindowBounds, WindowOptions, actions, point, prelude::*, px,
    size,
};
use tern_core::Document;

use crate::editor::*;
use crate::workspace::Workspace;

actions!(
    tern,
    [
        Quit,
        NewWindow,
        Open,
        Save,
        SaveAs,
        CloseWindow,
        ToggleOutline
    ]
);

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("warn")).init();
    let paths: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();

    Application::new().run(move |cx: &mut App| {
        bind_keys(cx);
        set_menus(cx);

        cx.on_action(|_: &Quit, cx| cx.quit());
        cx.on_action(|_: &NewWindow, cx| open_window(None, cx));
        cx.on_action(|_: &Open, cx| prompt_and_open(cx));

        if paths.is_empty() {
            open_window(None, cx);
        } else {
            for path in paths {
                open_window(Some(path), cx);
            }
        }
        cx.activate(true);
    });
}

fn open_window(path: Option<PathBuf>, cx: &mut App) {
    let document = match &path {
        Some(path) if path.exists() => match Document::open(path) {
            Ok(doc) => doc,
            Err(err) => {
                eprintln!("tern: could not open {}: {err}", path.display());
                return;
            }
        },
        // A path that doesn't exist yet becomes a new document saved there.
        Some(path) => {
            let mut doc = Document::new();
            if doc.save_as(path).is_err() {
                eprintln!("tern: could not create {}", path.display());
                return;
            }
            doc
        }
        None => Document::new(),
    };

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

    let result = cx.open_window(options, |window, cx| {
        let workspace = cx.new(|cx| Workspace::new(document, window, cx));
        let focus = workspace.read(cx).editor().focus_handle(cx);
        window.focus(&focus);
        workspace
    });
    if let Err(err) = result {
        eprintln!("tern: failed to open window: {err}");
    }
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
            cx.update(|cx| {
                for path in paths {
                    open_window(Some(path), cx);
                }
            })
            .ok();
        }
    })
    .detach();
}

fn bind_keys(cx: &mut App) {
    let ed = Some("Editor");
    cx.bind_keys([
        // App
        KeyBinding::new("cmd-q", Quit, None),
        KeyBinding::new("cmd-n", NewWindow, None),
        KeyBinding::new("cmd-o", Open, None),
        KeyBinding::new("cmd-s", Save, None),
        KeyBinding::new("cmd-shift-s", SaveAs, None),
        KeyBinding::new("cmd-w", CloseWindow, None),
        KeyBinding::new("cmd-\\", ToggleOutline, None),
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
    cx.set_menus(vec![
        Menu {
            name: "Tern".into(),
            items: vec![
                MenuItem::os_submenu("Services", SystemMenuType::Services),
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
            items: vec![MenuItem::action("Toggle Outline", ToggleOutline)],
        },
    ]);
}
