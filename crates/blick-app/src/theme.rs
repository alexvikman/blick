//! Slate dark and Daylight light UI theme tokens for Blick.

use gpui::{Hsla, rgb, rgba};

/// Resolved color and chrome metrics passed across all GPUI views.
#[derive(Debug, Clone)]
pub struct Theme {
    pub is_dark: bool,
    pub titlebar_height: f32,
    pub chrome_bg: Hsla,
    pub surface_bg: Hsla,
    pub card_bg: Hsla,
    pub card_hover_bg: Hsla,
    pub input_bg: Hsla,
    pub border: Hsla,
    pub border_subtle: Hsla,
    pub tab_active_bg: Hsla,
    pub tab_hover_bg: Hsla,
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub accent_fg: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub status_connected: Hsla,
    pub status_connecting: Hsla,
    pub status_error: Hsla,
    pub overlay_backdrop: Hsla,
    pub canvas_bg: Hsla,
}

impl Default for Theme {
    fn default() -> Self {
        Self::slate()
    }
}

impl Theme {
    pub fn by_id(id: &str) -> Self {
        match id {
            "daylight" => Self::daylight(),
            _ => Self::slate(),
        }
    }

    pub fn slate() -> Self {
        Self {
            is_dark: true,
            titlebar_height: 38.0,
            chrome_bg: rgb(0x0c0d11).into(),
            surface_bg: rgb(0x101218).into(),
            card_bg: rgb(0x151822).into(),
            card_hover_bg: rgb(0x1b202d).into(),
            input_bg: rgb(0x0d0f15).into(),
            border: rgba(0xffffff1c).into(),
            border_subtle: rgba(0xffffff0f).into(),
            tab_active_bg: rgb(0x1a1e2a).into(),
            tab_hover_bg: rgba(0xffffff0d).into(),
            accent: rgb(0x58a6ff).into(),
            accent_soft: rgba(0x58a6ff24).into(),
            accent_fg: rgb(0x090b10).into(),
            text_primary: rgb(0xf0f3f8).into(),
            text_secondary: rgb(0xa3adbf).into(),
            text_muted: rgb(0x6d7789).into(),
            status_connected: rgb(0x34d399).into(),
            status_connecting: rgb(0xfbbf24).into(),
            status_error: rgb(0xf87171).into(),
            overlay_backdrop: rgba(0x050609b8).into(),
            canvas_bg: rgb(0x08090c).into(),
        }
    }

    pub fn daylight() -> Self {
        Self {
            is_dark: false,
            titlebar_height: 38.0,
            chrome_bg: rgb(0xf2f4f8).into(),
            surface_bg: rgb(0xf8f9fc).into(),
            card_bg: rgb(0xffffff).into(),
            card_hover_bg: rgb(0xf1f5f9).into(),
            input_bg: rgb(0xffffff).into(),
            border: rgba(0x00000018).into(),
            border_subtle: rgba(0x0000000d).into(),
            tab_active_bg: rgb(0xffffff).into(),
            tab_hover_bg: rgba(0x0000000a).into(),
            accent: rgb(0x2563eb).into(),
            accent_soft: rgba(0x2563eb1a).into(),
            accent_fg: rgb(0xffffff).into(),
            text_primary: rgb(0x111827).into(),
            text_secondary: rgb(0x4b5563).into(),
            text_muted: rgb(0x6b7280).into(),
            status_connected: rgb(0x059669).into(),
            status_connecting: rgb(0xd97706).into(),
            status_error: rgb(0xdc2626).into(),
            overlay_backdrop: rgba(0x0f172a66).into(),
            canvas_bg: rgb(0x111318).into(),
        }
    }
}
