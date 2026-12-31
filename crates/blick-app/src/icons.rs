//! Embedded vector SVG icon set (`gpui::AssetSource`) for Blick's unified chrome & C2 rail.

use std::borrow::Cow;

use blick_vault::HostIcon;
use gpui::{AssetSource, Hsla, Result, SharedString, Svg, prelude::*, px, svg};

pub const ICON_HOME: &str = "icons/home.svg";
pub const ICON_OBSERVE: &str = "icons/observe.svg";
pub const ICON_PLUS: &str = "icons/plus.svg";
pub const ICON_SEARCH: &str = "icons/search.svg";
pub const ICON_SETTINGS: &str = "icons/settings.svg";
pub const ICON_FILES: &str = "icons/files.svg";
pub const ICON_PANEL_LEFT: &str = "icons/panel-left.svg";
pub const ICON_PANEL_RIGHT: &str = "icons/panel-right.svg";
pub const ICON_SOUND_ON: &str = "icons/sound-on.svg";
pub const ICON_SOUND_OFF: &str = "icons/sound-off.svg";
pub const ICON_MAC_MINI: &str = "icons/mac-mini.svg";
pub const ICON_MACBOOK: &str = "icons/macbook.svg";
pub const ICON_MAC_STUDIO: &str = "icons/mac-studio.svg";
pub const ICON_SERVER: &str = "icons/server.svg";
pub const ICON_CHECK: &str = "icons/check.svg";
pub const ICON_CLOSE: &str = "icons/close.svg";
pub const ICON_SHIELD: &str = "icons/shield.svg";
pub const ICON_LOCK: &str = "icons/lock.svg";

const SVG_HOME: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="12" rx="2.5"/><path d="M8 20h8"/><path d="M12 16v4"/></svg>"##;
const SVG_OBSERVE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="3" width="7.5" height="7.5" rx="2"/><rect x="13.5" y="3" width="7.5" height="7.5" rx="2"/><rect x="3" y="13.5" width="7.5" height="7.5" rx="2"/><rect x="13.5" y="13.5" width="7.5" height="7.5" rx="2"/></svg>"##;
const SVG_PLUS: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.9" stroke-linecap="round"><path d="M12 5v14M5 12h14"/></svg>"##;
const SVG_SEARCH: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><circle cx="11" cy="11" r="6.5"/><path d="m20 20-3.8-3.8"/></svg>"##;
const SVG_SETTINGS: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="3"/><path d="M19.4 15a1.65 1.65 0 0 0 .33 1.82l.06.06a2 2 0 1 1-2.83 2.83l-.06-.06a1.65 1.65 0 0 0-1.82-.33 1.65 1.65 0 0 0-1 1.51V21a2 2 0 1 1-4 0v-.09a1.65 1.65 0 0 0-1-1.51 1.65 1.65 0 0 0-1.82.33l-.06.06a2 2 0 1 1-2.83-2.83l.06-.06a1.65 1.65 0 0 0 .33-1.82 1.65 1.65 0 0 0-1.51-1H3a2 2 0 1 1 0-4h.09a1.65 1.65 0 0 0 1.51-1 1.65 1.65 0 0 0-.33-1.82l-.06-.06a2 2 0 1 1 2.83-2.83l.06.06a1.65 1.65 0 0 0 1.82.33h.01a1.65 1.65 0 0 0 1-1.51V3a2 2 0 1 1 4 0v.09a1.65 1.65 0 0 0 1 1.51h.01a1.65 1.65 0 0 0 1.82-.33l.06-.06a2 2 0 1 1 2.83 2.83l-.06.06a1.65 1.65 0 0 0-.33 1.82v.01a1.65 1.65 0 0 0 1.51 1H21a2 2 0 1 1 0 4h-.09a1.65 1.65 0 0 0-1.51 1Z"/></svg>"##;
const SVG_FILES: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M7 16V4m0 0-3 3m3-3 3 3"/><path d="M17 8v12m0 0 3-3m-3 3-3-3"/></svg>"##;
const SVG_PANEL_LEFT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M9 4v16"/></svg>"##;
const SVG_PANEL_RIGHT: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="4" width="18" height="16" rx="2.5"/><path d="M15 4v16"/></svg>"##;
const SVG_SOUND_ON: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M11 5 6 9H3v6h3l5 4V5Z"/><path d="M15.5 8.5a5 5 0 0 1 0 7"/><path d="M18.5 5.5a9 9 0 0 1 0 13"/></svg>"##;
const SVG_SOUND_OFF: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M11 5 6 9H3v6h3l5 4V5Z"/><path d="m22 9-6 6M16 9l6 6"/></svg>"##;
const SVG_MAC_MINI: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect x="3" y="8" width="18" height="8" rx="2.5"/><path d="M7 16v1.5M17 16v1.5"/><circle cx="17.5" cy="12" r="0.9" fill="currentColor" stroke="none"/><path d="M6.5 12h4.5"/></svg>"##;
const SVG_MACBOOK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect x="4.5" y="5" width="15" height="10.5" rx="2"/><path d="M2.5 18.5h19"/></svg>"##;
const SVG_MAC_STUDIO: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect x="4" y="5" width="16" height="13" rx="3"/><path d="M8 18v1.5M16 18v1.5"/><path d="M7.5 14h2.5M12.5 14h1"/><circle cx="16.5" cy="14" r="0.8" fill="currentColor" stroke="none"/></svg>"##;
const SVG_SERVER: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.75" stroke-linecap="round" stroke-linejoin="round"><rect x="3.5" y="5" width="17" height="6" rx="2"/><rect x="3.5" y="13" width="17" height="6" rx="2"/><circle cx="17" cy="8" r="0.8" fill="currentColor" stroke="none"/><circle cx="17" cy="16" r="0.8" fill="currentColor" stroke="none"/></svg>"##;
const SVG_CHECK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="3" stroke-linecap="round" stroke-linejoin="round"><path d="M5 13l4 4L19 7"/></svg>"##;
const SVG_CLOSE: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2.6" stroke-linecap="round"><path d="M6.5 6.5 17.5 17.5M17.5 6.5 6.5 17.5"/></svg>"##;
const SVG_SHIELD: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><path d="M12 3l7 3v5c0 4.5-3 8.3-7 10-4-1.7-7-5.5-7-10V6l7-3Z"/><path d="m9.5 12 1.8 1.8L15 10"/></svg>"##;
const SVG_LOCK: &[u8] = br##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="1.8" stroke-linecap="round" stroke-linejoin="round"><rect x="5" y="11" width="14" height="10" rx="2.5"/><path d="M8 11V7a4 4 0 0 1 8 0v4"/></svg>"##;

const ALL_ICONS: &[(&str, &[u8])] = &[
    (ICON_HOME, SVG_HOME),
    (ICON_OBSERVE, SVG_OBSERVE),
    (ICON_PLUS, SVG_PLUS),
    (ICON_SEARCH, SVG_SEARCH),
    (ICON_SETTINGS, SVG_SETTINGS),
    (ICON_FILES, SVG_FILES),
    (ICON_PANEL_LEFT, SVG_PANEL_LEFT),
    (ICON_PANEL_RIGHT, SVG_PANEL_RIGHT),
    (ICON_SOUND_ON, SVG_SOUND_ON),
    (ICON_SOUND_OFF, SVG_SOUND_OFF),
    (ICON_MAC_MINI, SVG_MAC_MINI),
    (ICON_MACBOOK, SVG_MACBOOK),
    (ICON_MAC_STUDIO, SVG_MAC_STUDIO),
    (ICON_SERVER, SVG_SERVER),
    (ICON_CHECK, SVG_CHECK),
    (ICON_CLOSE, SVG_CLOSE),
    (ICON_SHIELD, SVG_SHIELD),
    (ICON_LOCK, SVG_LOCK),
];

/// Map a [`HostIcon`] to its embedded SVG asset path.
pub fn host_icon_path(icon: HostIcon) -> &'static str {
    match icon {
        HostIcon::MacMini => ICON_MAC_MINI,
        HostIcon::MacBook => ICON_MACBOOK,
        HostIcon::MacStudio => ICON_MAC_STUDIO,
        HostIcon::Server => ICON_SERVER,
    }
}

/// Render a crisp embedded SVG icon tinted with `color`.
pub fn render_icon(path: &'static str, size_px: f32, color: Hsla) -> Svg {
    svg()
        .path(path)
        .size(px(size_px))
        .flex_shrink_0()
        .text_color(color)
}

/// Zero-I/O embedded GPUI asset provider for Blick icons.
pub struct BlickAssets;

impl AssetSource for BlickAssets {
    fn load(&self, path: &str) -> Result<Option<Cow<'static, [u8]>>> {
        Ok(ALL_ICONS
            .iter()
            .find(|(name, _)| *name == path)
            .map(|(_, bytes)| Cow::Borrowed(*bytes)))
    }

    fn list(&self, path: &str) -> Result<Vec<SharedString>> {
        Ok(ALL_ICONS
            .iter()
            .filter(|(name, _)| name.starts_with(path))
            .map(|(name, _)| SharedString::from(*name))
            .collect())
    }
}
