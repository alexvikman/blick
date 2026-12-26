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
    pub danger_soft: Hsla,
    pub overlay_backdrop: Hsla,
    pub drawer_glass_bg: Hsla,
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
            chrome_bg: rgb(0x0d1016).into(),
            surface_bg: rgb(0x121620).into(),
            card_bg: rgb(0x181d29).into(),
            card_hover_bg: rgb(0x202636).into(),
            input_bg: rgb(0x0e121a).into(),
            border: rgba(0xffffff1a).into(),
            border_subtle: rgba(0xffffff0f).into(),
            tab_active_bg: rgba(0xffffff18).into(),
            tab_hover_bg: rgba(0xffffff10).into(),
            accent: rgb(0x58a6ff).into(),
            accent_soft: rgba(0x58a6ff28).into(),
            accent_fg: rgb(0x07101d).into(),
            text_primary: rgb(0xf2f5fa).into(),
            text_secondary: rgb(0x9ba6bc).into(),
            text_muted: rgb(0x69758d).into(),
            status_connected: rgb(0x34d399).into(),
            status_connecting: rgb(0xfbbf24).into(),
            status_error: rgb(0xf87171).into(),
            danger_soft: rgba(0xf8717124).into(),
            overlay_backdrop: rgba(0x04070db8).into(),
            drawer_glass_bg: rgba(0x121620ee).into(),
            canvas_bg: rgb(0x07090d).into(),
        }
    }

    pub fn daylight() -> Self {
        Self {
            is_dark: false,
            titlebar_height: 40.0,
            rail_width: 76.0,
            chrome_bg: rgb(0xedf0f5).into(),
            surface_bg: rgb(0xf8f9fc).into(),
            card_bg: rgb(0xffffff).into(),
            card_hover_bg: rgb(0xf1f4f9).into(),
            input_bg: rgb(0xffffff).into(),
            border: rgba(0x0f172a1a).into(),
            border_subtle: rgba(0x0f172a0f).into(),
            tab_active_bg: rgb(0xffffff).into(),
            tab_hover_bg: rgba(0x0f172a0e).into(),
            accent: rgb(0x2563eb).into(),
            accent_soft: rgba(0x2563eb1c).into(),
            accent_fg: rgb(0xffffff).into(),
            text_primary: rgb(0x0f172a).into(),
            text_secondary: rgb(0x475569).into(),
            text_muted: rgb(0x78869b).into(),
            status_connected: rgb(0x059669).into(),
            status_connecting: rgb(0xd97706).into(),
            status_error: rgb(0xdc2626).into(),
            danger_soft: rgba(0xdc26261c).into(),
            overlay_backdrop: rgba(0x0f172a66).into(),
            drawer_glass_bg: rgba(0xf8f9fcf2).into(),
            canvas_bg: rgb(0x12151e).into(),
        }
    }
}
