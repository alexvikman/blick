//! Slate dark and Daylight light UI theme tokens for Blick, with OS System Default resolution.

use gpui::{Hsla, WindowAppearance, rgb, rgba};

/// Resolved color and chrome metrics passed across all GPUI views.
#[derive(Debug, Clone)]
pub struct Theme {
    pub is_dark: bool,
    pub titlebar_height: f32,
    pub rail_width: f32,
    pub chrome_bg: Hsla,
    pub surface_bg: Hsla,
    pub list_bg: Hsla,
    pub card_bg: Hsla,
    pub card_hover_bg: Hsla,
    pub row_active_bg: Hsla,
    pub seg_bg: Hsla,
    pub input_bg: Hsla,
    pub border: Hsla,
    pub border_subtle: Hsla,
    pub tab_active_bg: Hsla,
    pub tab_hover_bg: Hsla,
    pub primary_btn_bg: Hsla,
    pub primary_btn_fg: Hsla,
    pub accent: Hsla,
    pub accent_soft: Hsla,
    pub accent_fg: Hsla,
    pub text_primary: Hsla,
    pub text_secondary: Hsla,
    pub text_muted: Hsla,
    pub status_connected: Hsla,
    pub status_connected_soft: Hsla,
    pub status_connecting: Hsla,
    pub status_error: Hsla,
    pub danger_soft: Hsla,
    pub overlay_backdrop: Hsla,
    pub canvas_bg: Hsla,
}

impl Default for Theme {
    fn default() -> Self {
        Self::slate()
    }
}

impl Theme {
    /// Resolve `"system"`, `"slate"` / `"dark"`, or `"daylight"` / `"light"` against the
    /// live OS window appearance.
    pub fn resolve(theme_id: &str, appearance: WindowAppearance) -> Self {
        match theme_id {
            "slate" | "dark" => Self::slate(),
            "daylight" | "light" => Self::daylight(),
            _ => match appearance {
                WindowAppearance::Dark | WindowAppearance::VibrantDark => Self::slate(),
                WindowAppearance::Light | WindowAppearance::VibrantLight => Self::daylight(),
            },
        }
    }

    pub fn slate() -> Self {
        Self {
            is_dark: true,
            titlebar_height: 40.0,
            rail_width: 76.0,
            chrome_bg: rgb(0x14161a).into(),
            surface_bg: rgb(0x191b20).into(),
            list_bg: rgb(0x17191e).into(),
            card_bg: rgb(0x1f2229).into(),
            card_hover_bg: rgba(0xffffff0b).into(),
            row_active_bg: rgba(0xffffff16).into(),
            seg_bg: rgb(0x14161a).into(),
            input_bg: rgb(0x14161a).into(),
            border: rgb(0x2a2d35).into(),
            border_subtle: rgb(0x23262e).into(),
            tab_active_bg: rgba(0xffffff17).into(),
            tab_hover_bg: rgba(0xffffff0c).into(),
            primary_btn_bg: rgb(0xeceef2).into(),
            primary_btn_fg: rgb(0x111318).into(),
            accent: rgb(0x58a6ff).into(),
            accent_soft: rgba(0x58a6ff24).into(),
            accent_fg: rgb(0x07101d).into(),
            text_primary: rgb(0xeceef2).into(),
            text_secondary: rgb(0xa6adb9).into(),
            text_muted: rgb(0x707887).into(),
            status_connected: rgb(0x4ade80).into(),
            status_connected_soft: rgba(0x4ade801f).into(),
            status_connecting: rgb(0xfbbf24).into(),
            status_error: rgb(0xf87171).into(),
            danger_soft: rgba(0xf871711a).into(),
            overlay_backdrop: rgba(0x04070db8).into(),
            canvas_bg: rgb(0x07090d).into(),
        }
    }

    pub fn daylight() -> Self {
        Self {
            is_dark: false,
            titlebar_height: 40.0,
            rail_width: 76.0,
            chrome_bg: rgb(0xf3f4f6).into(),
            surface_bg: rgb(0xffffff).into(),
            list_bg: rgb(0xfafbfc).into(),
            card_bg: rgb(0xffffff).into(),
            card_hover_bg: rgba(0x0f172a0a).into(),
            row_active_bg: rgba(0x0f172a13).into(),
            seg_bg: rgb(0xf1f2f5).into(),
            input_bg: rgb(0xffffff).into(),
            border: rgb(0xe5e7eb).into(),
            border_subtle: rgb(0xeceef2).into(),
            tab_active_bg: rgba(0x0f172a13).into(),
            tab_hover_bg: rgba(0x0f172a0a).into(),
            primary_btn_bg: rgb(0x181a1f).into(),
            primary_btn_fg: rgb(0xffffff).into(),
            accent: rgb(0x2563eb).into(),
            accent_soft: rgba(0x2563eb1a).into(),
            accent_fg: rgb(0xffffff).into(),
            text_primary: rgb(0x111318).into(),
            text_secondary: rgb(0x4b5563).into(),
            text_muted: rgb(0x7b8494).into(),
            status_connected: rgb(0x16a34a).into(),
            status_connected_soft: rgba(0x16a34a1a).into(),
            status_connecting: rgb(0xd97706).into(),
            status_error: rgb(0xdc2626).into(),
            danger_soft: rgba(0xdc262614).into(),
            overlay_backdrop: rgba(0x0f172a66).into(),
            canvas_bg: rgb(0x12151e).into(),
        }
    }
}
