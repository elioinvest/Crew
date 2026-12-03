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

    pub fn dark() -> Self {
        Self {
            side_bg: c(0x1b1b1c),
            main_bg: c(0x151517),
            text: c(0xf9fafb),
            muted: c(0xadb2b8),
            hover: c(0x353638),
            border: rgba(0xffffff1f).into(),
            accent: c(0x7aaaff),
            primary: c(0xf9fafb),
            on_primary: c(0x0f1115),
            claude: c(0xd97757),
            running: c(0x4ed17e),
            card: c(0x232324),
            card_edge: rgba(0xffffff14).into(),
        }
    }
}
