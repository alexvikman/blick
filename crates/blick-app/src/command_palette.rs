//! Fast keyboard-first Command Palette (`Cmd+K` / `Ctrl+K`) searching Saved Macs,
//! Nearby Bonjour Macs on LAN, Recent hosts, and workspace actions.

use blick_net::DiscoveredMac;
use blick_vault::{MacHost, RecentHost};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, SharedString, Window, div,
    prelude::*, px,
};
use uuid::Uuid;

use crate::text_input::TextField;
use crate::theme::Theme;

/// Result selected from [`CommandPalette`].
#[derive(Debug, Clone)]
pub enum PaletteAction {
    ConnectSaved { id: Uuid, use_vpn: bool },
    ConnectDiscovered(DiscoveredMac),
    ConnectRecent(RecentHost),
    QuickConnect,
    AddHost,
    OpenSettings,
    ToggleSidebar,
    ToggleTheme,
    LockOrUnlockVault,
}

#[derive(Debug, Clone)]
pub enum CommandPaletteEvent {
    Selected(PaletteAction),
    Cancel,
}

#[derive(Clone)]
struct PaletteEntry {
    title: String,
    subtitle: String,
    badge: &'static str,
    action: PaletteAction,
}

pub struct CommandPalette {
    theme: Theme,
    focus_handle: FocusHandle,
    query: TextField,
    all_entries: Vec<PaletteEntry>,
    selected_idx: usize,
}

impl EventEmitter<CommandPaletteEvent> for CommandPalette {}

impl Focusable for CommandPalette {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl CommandPalette {
    pub fn new(
        saved_hosts: &[MacHost],
        discovered: &[DiscoveredMac],
        recents: &[RecentHost],
        vault_unlocked: bool,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let mut entries = Vec::new();
        for host in saved_hosts {
            entries.push(PaletteEntry {
                title: host.name.clone(),
                subtitle: format!("{}:{}", host.hostname, host.port),
                badge: "SAVED",
                action: PaletteAction::ConnectSaved {
                    id: host.id,
                    use_vpn: false,
                },
            });
            if let Some(ref vpn) = host.vpn_hostname
                && !vpn.trim().is_empty()
            {
                entries.push(PaletteEntry {
                    title: format!("{} (VPN)", host.name),
                    subtitle: format!("{vpn}:{}", host.port),
                    badge: "VPN",
                    action: PaletteAction::ConnectSaved {
                        id: host.id,
                        use_vpn: true,
                    },
                });
            }
        }

        for mac in discovered {
            entries.push(PaletteEntry {
                title: mac.name.clone(),
                subtitle: format!("{}:{}", mac.preferred_address(), mac.port),
                badge: "LAN",
                action: PaletteAction::ConnectDiscovered(mac.clone()),
            });
        }

        for rec in recents {
            entries.push(PaletteEntry {
                title: rec.name.clone(),
                subtitle: format!("{}:{}", rec.host, rec.port),
                badge: "RECENT",
                action: PaletteAction::ConnectRecent(rec.clone()),
            });
        }

        entries.push(PaletteEntry {
            title: "Quick Connect…".to_string(),
            subtitle: "Connect to any Mac by hostname or VPN IP".to_string(),
            badge: "ACTION",
            action: PaletteAction::QuickConnect,
        });
        entries.push(PaletteEntry {
            title: "Save New Mac to Vault…".to_string(),
            subtitle: "Add a LAN/VPN Mac profile with encrypted credentials".to_string(),
            badge: "ACTION",
            action: PaletteAction::AddHost,
        });
        entries.push(PaletteEntry {
            title: "Open Settings".to_string(),
            subtitle: "Vault sync folder, themes, scaling, keyboard remapping".to_string(),
            badge: "ACTION",
            action: PaletteAction::OpenSettings,
        });
        entries.push(PaletteEntry {
            title: "Toggle Macs Sidebar".to_string(),
            subtitle: "Show or hide the left hosts panel".to_string(),
            badge: "ACTION",
            action: PaletteAction::ToggleSidebar,
        });
        entries.push(PaletteEntry {
            title: "Toggle Light / Dark Theme".to_string(),
            subtitle: "Switch between Slate Dark and Daylight Light".to_string(),
            badge: "ACTION",
            action: PaletteAction::ToggleTheme,
        });
        entries.push(PaletteEntry {
            title: if vault_unlocked {
                "Lock Vault".to_string()
            } else {
                "Unlock / Setup Vault…".to_string()
            },
            subtitle: "Protect saved Mac credentials in memory".to_string(),
            badge: "VAULT",
            action: PaletteAction::LockOrUnlockVault,
        });

        Self {
            theme,
            focus_handle,
            query: TextField::new(false),
            all_entries: entries,
            selected_idx: 0,
        }
    }

    fn filtered(&self) -> Vec<PaletteEntry> {
        let q = self.query.text().trim().to_lowercase();
        if q.is_empty() {
            return self.all_entries.clone();
        }
        self.all_entries
            .iter()
            .filter(|e| {
                e.title.to_lowercase().contains(&q)
                    || e.subtitle.to_lowercase().contains(&q)
                    || e.badge.to_lowercase().contains(&q)
            })
            .cloned()
            .collect()
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let items = self.filtered();
        match event.keystroke.key.as_str() {
            "escape" => {
                cx.emit(CommandPaletteEvent::Cancel);
                cx.stop_propagation();
            }
            "down" => {
                if !items.is_empty() {
                    self.selected_idx = (self.selected_idx + 1) % items.len();
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "up" => {
                if !items.is_empty() {
                    self.selected_idx = (self.selected_idx + items.len() - 1) % items.len();
                    cx.notify();
                }
                cx.stop_propagation();
            }
            "enter" | "return" => {
                if let Some(entry) = items.get(self.selected_idx) {
                    cx.emit(CommandPaletteEvent::Selected(entry.action.clone()));
                }
                cx.stop_propagation();
            }
            _ => {
                if self.query.handle_key_down(event, cx) {
                    self.selected_idx = 0;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }
    }
}

impl Render for CommandPalette {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let items = self.filtered();
        let selected = self.selected_idx.min(items.len().saturating_sub(1));

        div()
            .id("palette-backdrop")
            .absolute()
            .inset_0()
            .bg(theme.overlay_backdrop)
            .flex()
            .items_start()
            .justify_center()
            .pt(px(90.0))
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                gpui::MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(CommandPaletteEvent::Cancel)),
            )
            .child(
                div()
                    .id("palette-card")
                    .w(px(540.0))
                    .max_h(px(460.0))
                    .p(px(14.0))
                    .rounded(px(14.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .occlude()
                    .overflow_hidden()
                    .flex()
                    .flex_col()
                    .gap(px(10.0))
                    .on_mouse_down(gpui::MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div().flex_shrink_0().child(self.query.render(
                            "Search Macs, hosts, or commands…",
                            true,
                            theme,
                        )),
                    )
                    .child(if items.is_empty() {
                        div()
                            .id("palette-empty")
                            .px(px(10.0))
                            .py(px(16.0))
                            .text_size(px(12.0))
                            .text_color(theme.text_muted)
                            .child("No matching Macs or commands.")
                    } else {
                        div()
                            .id("palette-results")
                            .flex_1()
                            .min_h_0()
                            .max_h(px(370.0))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .children(items.into_iter().enumerate().map(|(idx, item)| {
                                let is_sel = idx == selected;
                                let action = item.action.clone();
                                div()
                                    .id(("palette-row", idx))
                                    .flex_shrink_0()
                                    .px(px(10.0))
                                    .py(px(8.0))
                                    .rounded(px(8.0))
                                    .bg(if is_sel {
                                        theme.accent_soft
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(12.0))
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.card_hover_bg))
                                    .on_click(cx.listener(move |_, _, _, cx| {
                                        cx.emit(CommandPaletteEvent::Selected(action.clone()));
                                    }))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .flex()
                                            .flex_col()
                                            .gap(px(1.0))
                                            .child(
                                                div()
                                                    .text_size(px(13.0))
                                                    .text_color(theme.text_primary)
                                                    .truncate()
                                                    .child(SharedString::from(item.title)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(theme.text_muted)
                                                    .truncate()
                                                    .child(SharedString::from(item.subtitle)),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .flex_shrink_0()
                                            .px(px(7.0))
                                            .py(px(2.0))
                                            .rounded(px(5.0))
                                            .bg(theme.input_bg)
                                            .text_size(px(10.0))
                                            .text_color(if is_sel {
                                                theme.accent
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(item.badge),
                                    )
                            }))
                    }),
            )
    }
}
