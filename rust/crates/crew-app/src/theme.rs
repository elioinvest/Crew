//! Crew's colours: neutral greys with a blue accent and near-black primary buttons, after DeepSeek
//! Harness's palette (MIT; github.com/deepseek-ai/deepseek-harness, ui-theme design-platform.css).

use gpui::{Hsla, rgb, rgba};

#[derive(Clone, Copy)]
pub struct Colors {
    pub side_bg: Hsla,
    pub main_bg: Hsla,
    pub text: Hsla,
    pub muted: Hsla,
    pub hover: Hsla,
    pub border: Hsla,
    /// Links, focus, toggles that are on, the "working" spinner.
    pub accent: Hsla,
    /// Main buttons and the send button, and the text on them.
    pub primary: Hsla,
    pub on_primary: Hsla,
    /// Claude's own mark keeps Claude's colour.
    pub claude: Hsla,
    pub running: Hsla,
    pub card: Hsla,
    pub card_edge: Hsla,
}

fn c(v: u32) -> Hsla {
    rgb(v).into()
}

impl Colors {
    pub fn light() -> Self {
        Self {
            side_bg: c(0xf5f6f7),
            main_bg: c(0xffffff),
            text: c(0x0f1115),
            muted: c(0x81858c),
            hover: c(0xebeef2),
            border: rgba(0x0000001a).into(),
            accent: c(0x4176e6),
            primary: c(0x0f1115),
            on_primary: c(0xffffff),
            claude: c(0xd97757),
            running: c(0x22c55e),
            card: c(0xffffff),
            card_edge: rgba(0x0000001f).into(),
        }
    }

    /// The colours for a theme setting: light (the default) or dark.
    pub fn for_theme(_theme: &str, dark: bool) -> Self {
        if dark { Self::dark() } else { Self::light() }
    }

    /// Dark: Catppuccin Mocha (MIT; github.com/catppuccin/catppuccin), one of the most used dark
    /// palettes: layered blue-grey surfaces, soft text, lavender and blue accents. Borders are solid,
    /// so a line never shows what's behind a see-through window.
    pub fn dark() -> Self {
        Self {
            side_bg: c(0x181825),   // mantle
            main_bg: c(0x1e1e2e),   // base
            text: c(0xcdd6f4),      // text
            muted: c(0x9399b2),     // overlay2
            hover: c(0x313244),     // surface0
            border: c(0x313244),    // surface0
            accent: c(0x89b4fa),    // blue
            primary: c(0xb4befe),   // lavender
            on_primary: c(0x11111b), // crust
            claude: c(0xd97757),
            running: c(0xa6e3a1),   // green
            card: c(0x24243a),
            card_edge: c(0x45475a), // surface1
        }
    }
}

/// The component library's own surfaces (code blocks, tables, menus, inputs, selection) in the dark
/// theme's colours, so nothing in it stays a plain grey.
pub fn tint_components(c: &Colors, cx: &mut gpui::App) {
    let th = &mut gpui_component::Theme::global_mut(cx).colors;
    th.background = c.main_bg;
    th.foreground = c.text;
    th.border = c.border;
    th.input = c.border;
    th.muted = c.card;
    th.muted_foreground = c.muted;
    th.secondary = c.hover;
    th.secondary_hover = c.card_edge;
    th.secondary_foreground = c.text;
    th.accent = c.hover;
    th.accent_foreground = c.text;
    th.popover = c.card;
    th.popover_foreground = c.text;
    th.list = c.main_bg;
    th.list_hover = c.hover;
    th.list_active = c.hover;
    th.table = c.main_bg;
    th.table_head = c.card;
    th.table_head_foreground = c.muted;
    th.table_even = c.side_bg;
    th.table_hover = c.hover;
    th.table_row_border = c.border;
    th.title_bar = c.main_bg;
    th.title_bar_border = c.border;
    th.sidebar = c.side_bg;
    th.sidebar_border = c.border;
    th.primary = c.primary;
    th.primary_hover = c.accent;
    th.primary_foreground = c.on_primary;
    th.link = c.accent;
    th.ring = c.accent;
    th.caret = c.text;
    th.selection = c.accent.opacity(0.3);
    th.scrollbar_thumb = c.card_edge;
    th.scrollbar_thumb_hover = c.muted;
}
