//! Colors and typography. Follows the system light/dark appearance.

use gpui::{Hsla, WindowAppearance, rgb};

#[derive(Clone, Debug)]
pub struct Theme {
    pub background: Hsla,
    pub sidebar_background: Hsla,
    pub border: Hsla,
    pub text: Hsla,
    pub text_muted: Hsla,
    /// Secondary copy that must stay readable, such as the find count.
    pub text_secondary: Hsla,
    pub syntax: Hsla,
    pub heading: Hsla,
    pub accent: Hsla,
    pub link: Hsla,
    pub code_text: Hsla,
    pub code_background: Hsla,
    /// Front matter text, quieter than code but readable on its band.
    pub meta: Hsla,
    pub quote: Hsla,
    pub cursor: Hsla,
    pub selection: Hsla,
    /// Selection in a window or editor without the keyboard, like AppKit's
    /// `unemphasizedSelectedTextBackgroundColor`.
    pub selection_inactive: Hsla,
    /// Window title in a window that isn't key.
    pub title_inactive: Hsla,
    pub hover: Hsla,
    /// Background of every find match.
    pub find_match: Hsla,
    /// Background and text of the selected find match.
    pub find_current: Hsla,
    pub find_current_text: Hsla,
}

/// Typography shared by the editor and chrome.
pub mod fonts {
    /// Proportional body font. `.SystemUIFont` resolves to SF Pro on macOS.
    pub const BODY: &str = ".SystemUIFont";
    /// Monospace font for code spans and blocks.
    pub const MONO: &str = "Menlo";
    pub const BODY_SIZE: f32 = 16.0;
    /// Line height as a multiple of font size.
    pub const LINE_HEIGHT: f32 = 1.6;
    /// Maximum width of the text column: ~70 characters, the classic
    /// comfortable measure for long-form reading and writing.
    pub const MAX_TEXT_WIDTH: f32 = 720.0;

    /// Font-size multiplier per heading level (index 0 = body).
    pub fn heading_scale(level: u8) -> f32 {
        match level {
            1 => 1.75,
            2 => 1.45,
            3 => 1.25,
            4 => 1.1,
            _ => 1.0,
        }
    }
}

impl Theme {
    pub fn for_appearance(appearance: WindowAppearance) -> Self {
        match appearance {
            WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::dark(),
            WindowAppearance::Light | WindowAppearance::VibrantLight => Self::light(),
        }
    }

    pub fn dark() -> Self {
        Self {
            background: rgb(0x1c1c1e).into(),
            sidebar_background: rgb(0x161618).into(),
            border: rgb(0x2c2c2e).into(),
            text: rgb(0xe6e6e8).into(),
            text_muted: rgb(0x8e8e93).into(),
            text_secondary: rgb(0x98989d).into(),
            syntax: rgb(0x5a5a60).into(),
            heading: rgb(0xffffff).into(),
            accent: rgb(0x6aa9ff).into(),
            link: rgb(0x6aa9ff).into(),
            code_text: rgb(0xf0a37a).into(),
            code_background: rgb(0x2a2a2d).into(),
            meta: rgb(0x98989e).into(),
            quote: rgb(0xa1a1a8).into(),
            cursor: rgb(0x6aa9ff).into(),
            selection: gpui::rgba(0x3a6bd455).into(),
            selection_inactive: gpui::rgba(0xffffff2e).into(),
            title_inactive: rgb(0x5a5a60).into(),
            hover: gpui::rgba(0xffffff10).into(),
            find_match: gpui::rgba(0xffd60a42).into(),
            find_current: rgb(0xffd60a).into(),
            find_current_text: rgb(0x1c1c1e).into(),
        }
    }

    pub fn light() -> Self {
        Self {
            background: rgb(0xfdfdfc).into(),
            sidebar_background: rgb(0xf4f4f2).into(),
            border: rgb(0xe4e4e1).into(),
            text: rgb(0x2b2b2e).into(),
            text_muted: rgb(0x86868b).into(),
            text_secondary: rgb(0x6e6e73).into(),
            syntax: rgb(0xb8b8bc).into(),
            heading: rgb(0x111113).into(),
            accent: rgb(0x0a66d8).into(),
            link: rgb(0x0a66d8).into(),
            code_text: rgb(0xb3461b).into(),
            code_background: rgb(0xf0efec).into(),
            meta: rgb(0x6a6a6f).into(),
            quote: rgb(0x6e6e73).into(),
            cursor: rgb(0x0a66d8).into(),
            selection: gpui::rgba(0x0a66d833).into(),
            selection_inactive: gpui::rgba(0x00000024).into(),
            title_inactive: rgb(0xb8b8bc).into(),
            hover: gpui::rgba(0x0000000a).into(),
            find_match: gpui::rgba(0xffcc0059).into(),
            find_current: rgb(0xffcc00).into(),
            find_current_text: rgb(0x1d1d1f).into(),
        }
    }
}
