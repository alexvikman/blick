//! Rendering for Blick's unified seamless chrome frame (40 px continuous topbar + collapsible
//! 76 px C2 hardware-icon sidebar rail + clean Home directory + inset rounded stage).

use blick_net::DiscoveredMac;
use blick_vault::{DisplayMode, HostIcon, MacHost, RecentHost};
use gpui::{
    App, Bounds, ClipboardItem, Context, Hsla, KeyDownEvent, MouseButton, PathBuilder, Pixels,
    SharedString, Window, WindowControlArea, canvas, div, point, prelude::*, px, rgb, rgba,
};

use super::{ActiveModal, ActiveTab, HomeSelection, Workspace};
use crate::actions::{
    AddHost, CheckForUpdates, CloseTab, LockVault, NextTab, OpenCommandPalette, OpenObserveGrid,
    OpenSettings, PopOutSession, PrevTab, QuickConnect, ToggleKeyboardCapture, ToggleObserveOnly,
    ToggleScaling, ToggleSidebar, ToggleTheme,
};
use crate::icons::{
    ICON_CLOSE, ICON_FILES, ICON_HOME, ICON_LOCK, ICON_OBSERVE, ICON_PANEL_LEFT, ICON_PANEL_RIGHT,
    ICON_PLUS, ICON_SEARCH, ICON_SETTINGS, ICON_SHIELD, ICON_SOUND_OFF, ICON_SOUND_ON,
    host_icon_path, render_icon,
};
use crate::theme::Theme;
use crate::updater::{UpdateChannel, UpdateState, can_self_install_release, relaunch_installed_app};

fn host_icon_tint(icon: HostIcon, is_dark: bool) -> (Hsla, Hsla) {
    match icon {
        HostIcon::MacMini | HostIcon::Server => (
            rgba(0x38bdf824).into(),
            if is_dark {
                rgb(0x38bdf8).into()
            } else {
                rgb(0x0284c7).into()
            },
        ),
        HostIcon::MacBook => (
            rgba(0xa855f724).into(),
            if is_dark {
                rgb(0xc084fc).into()
            } else {
                rgb(0x7c3aed).into()
            },
        ),
        HostIcon::MacStudio => (
            rgba(0x10b98124).into(),
            if is_dark {
                rgb(0x34d399).into()
            } else {
                rgb(0x059669).into()
            },
        ),
    }
}

fn normalize_host_id(s: &str) -> String {
    s.trim().trim_end_matches('.').to_ascii_lowercase()
}

fn is_discovered_mac_saved(mac: &DiscoveredMac, saved_hosts: &[MacHost]) -> bool {
    let mac_name = mac.name.trim().to_ascii_lowercase();
    let mac_host = normalize_host_id(&mac.hostname);
    let mac_ips: Vec<String> = mac.addresses.iter().map(|ip| ip.to_string()).collect();

    saved_hosts.iter().any(|h| {
        let h_name = h.name.trim().to_ascii_lowercase();
        let h_host = normalize_host_id(&h.hostname);
        let h_vpn = h
            .vpn_hostname
            .as_deref()
            .map(normalize_host_id)
            .filter(|v| !v.is_empty());

        (!mac_name.is_empty() && h_name == mac_name)
            || (!mac_host.is_empty() && (h_host == mac_host || h_vpn.as_deref() == Some(&mac_host)))
            || mac_ips
                .iter()
                .any(|ip| h_host == *ip || h_vpn.as_deref() == Some(ip.as_str()))
    })
}

impl Workspace {
    fn filtered_home_lists(&self) -> (Vec<MacHost>, Vec<DiscoveredMac>, Vec<RecentHost>) {
        let query = self.home_query.text().trim().to_ascii_lowercase();
        let saved: Vec<MacHost> = self
            .vault_snapshot
            .hosts
            .iter()
            .filter(|h| {
                if query.is_empty() {
                    return true;
                }
                h.name.to_ascii_lowercase().contains(&query)
                    || h.hostname.to_ascii_lowercase().contains(&query)
                    || h.vpn_hostname
                        .as_deref()
                        .is_some_and(|v| v.to_ascii_lowercase().contains(&query))
            })
            .cloned()
            .collect();
        let nearby: Vec<DiscoveredMac> = self
            .discovered_macs
            .iter()
            .filter(|mac| !is_discovered_mac_saved(mac, &self.vault_snapshot.hosts))
            .filter(|mac| {
                if query.is_empty() {
                    return true;
                }
                mac.name.to_ascii_lowercase().contains(&query)
                    || mac.hostname.to_ascii_lowercase().contains(&query)
                    || mac
                        .addresses
                        .iter()
                        .any(|ip| ip.to_string().contains(&query))
            })
            .cloned()
            .collect();
        let recents: Vec<RecentHost> = self
            .unsaved_recent_hosts()
            .into_iter()
            .filter(|r| {
                if query.is_empty() {
                    return true;
                }
                r.host.to_ascii_lowercase().contains(&query)
                    || r.username
                        .as_deref()
                        .is_some_and(|u| u.to_ascii_lowercase().contains(&query))
            })
            .collect();
        (saved, nearby, recents)
    }

    fn resolved_home_selection(
        &self,
        saved: &[MacHost],
        nearby: &[DiscoveredMac],
    ) -> Option<HomeSelection> {
        if let Some(ref sel) = self.selected_home_item {
            match sel {
                HomeSelection::Saved(id) if saved.iter().any(|h| h.id == *id) => {
                    return Some(sel.clone());
                }
                HomeSelection::Nearby(host) if nearby.iter().any(|m| m.hostname == *host) => {
                    return Some(sel.clone());
                }
                _ => {}
            }
        }
        if let Some(first) = saved.first() {
            return Some(HomeSelection::Saved(first.id));
        }
        if let Some(first) = nearby.first() {
            return Some(HomeSelection::Nearby(first.hostname.clone()));
        }
        None
    }

    fn handle_home_key_down(
        &mut self,
        event: &KeyDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if self.active_tab != ActiveTab::Home || self.modal.is_some() {
            return;
        }
        if !self.home_query_focused {
            let (saved, nearby, _) = self.filtered_home_lists();
            let mut order: Vec<HomeSelection> = saved
                .iter()
                .map(|h| HomeSelection::Saved(h.id))
                .collect();
            order.extend(
                nearby
                    .iter()
                    .map(|m| HomeSelection::Nearby(m.hostname.clone())),
            );
            if order.is_empty() {
                return;
            }
            let cur = self.resolved_home_selection(&saved, &nearby);
            let cur_idx = cur
                .as_ref()
                .and_then(|sel| order.iter().position(|x| x == sel))
                .unwrap_or(0);
            match event.keystroke.key.as_str() {
                "down" => {
                    let next = (cur_idx + 1) % order.len();
                    self.selected_home_item = Some(order[next].clone());
                    cx.notify();
                    cx.stop_propagation();
                }
                "up" => {
                    let next = (cur_idx + order.len() - 1) % order.len();
                    self.selected_home_item = Some(order[next].clone());
                    cx.notify();
                    cx.stop_propagation();
                }
                "enter" | "return" => {
                    match order.get(cur_idx) {
                        Some(HomeSelection::Saved(id)) => {
                            if let Some(tab_idx) = self.active_tab_for_saved_host(*id) {
                                let tab_id = self.tabs[tab_idx].id;
                                self.switch_to_tab(ActiveTab::Session(tab_id), window, cx);
                            } else if let Some(host) = saved.iter().find(|h| h.id == *id) {
                                self.connect_saved_host(host, false, false, window, cx);
                            }
                        }
                        Some(HomeSelection::Nearby(hostname)) => {
                            if let Some(mac) = nearby.iter().find(|m| m.hostname == *hostname) {
                                let addr = mac.preferred_address();
                                self.open_quick_connect(
                                    Some(&addr),
                                    Some(mac.port),
                                    None,
                                    window,
                                    cx,
                                );
                            }
                        }
                        None => {}
                    }
                    cx.stop_propagation();
                }
                _ => {}
            }
            return;
        }
        match event.keystroke.key.as_str() {
            "enter" | "return" => {
                let q = self.home_query.text().trim().to_string();
                self.home_query_focused = false;
                if !q.is_empty() {
                    if let Some(host) = self
                        .vault_snapshot
                        .hosts
                        .iter()
                        .find(|h| {
                            h.name.eq_ignore_ascii_case(&q) || h.hostname.eq_ignore_ascii_case(&q)
                        })
                        .cloned()
                    {
                        if let Some(tab_idx) = self.active_tab_for_saved_host(host.id) {
                            let tab_id = self.tabs[tab_idx].id;
                            self.switch_to_tab(ActiveTab::Session(tab_id), window, cx);
                        } else {
                            self.connect_saved_host(&host, false, false, window, cx);
                        }
                    } else {
                        let (host_part, port_part) = match q.rsplit_once(':') {
                            Some((h, p)) if p.parse::<u16>().is_ok() => {
                                (h.to_string(), p.parse::<u16>().ok())
                            }
                            _ => (q, None),
                        };
                        self.open_quick_connect(Some(&host_part), port_part, None, window, cx);
                    }
                }
                cx.stop_propagation();
            }
            "escape" => {
                self.home_query_focused = false;
                cx.notify();
                cx.stop_propagation();
            }
            _ => {
                if self.home_query.handle_key_down(event, cx) {
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }
    }

    fn render_unified_topbar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let in_session = matches!(self.active_tab, ActiveTab::Session(_));
        let active_session = self.active_session_view();
        let active_snap = active_session
            .as_ref()
            .map(|v| v.read(cx).toolbar_snapshot());

        let title_text: String = match self.active_tab {
            ActiveTab::Home => "Macs".to_string(),
            ActiveTab::ObserveGrid => "Observe".to_string(),
            ActiveTab::Settings => "Settings".to_string(),
            ActiveTab::Session(id) => self
                .tabs
                .iter()
                .find(|t| t.id == id)
                .map(|t| t.title.clone())
                .unwrap_or_else(|| "Session".to_string()),
        };

        let update_pill = match &self.update_state {
            UpdateState::Available { release, .. } => {
                let label = format!("Update {}", release.display_version());
                let self_install = can_self_install_release(release);
                Some(
                    div()
                        .id("titlebar-update-btn")
                        .flex_shrink_0()
                        .px(px(9.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(theme.accent_soft)
                        .border_1()
                        .border_color(theme.accent)
                        .text_size(px(11.5))
                        .text_color(theme.accent)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent).text_color(theme.accent_fg))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if self_install {
                                this.install_available_update(cx);
                            } else {
                                this.open_settings_tab(window, cx);
                            }
                        }))
                        .child(SharedString::from(label))
                        .into_any_element(),
                )
            }
            UpdateState::Downloading { progress, .. } => Some(
                div()
                    .id("titlebar-updating-badge")
                    .flex_shrink_0()
                    .px(px(9.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
                    .bg(theme.accent_soft)
                    .text_size(px(11.5))
                    .text_color(theme.accent)
                    .child(SharedString::from(format!(
                        "Updating {:.0}%…",
                        (progress * 100.0).clamp(0.0, 100.0)
                    )))
                    .into_any_element(),
            ),
            UpdateState::Installed { target, .. } => {
                let target = target.clone();
                Some(
                    div()
                        .id("titlebar-restart-update-btn")
                        .flex_shrink_0()
                        .px(px(9.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(theme.status_connected)
                        .text_size(px(11.5))
                        .text_color(theme.accent_fg)
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if relaunch_installed_app(&target).is_ok() {
                                cx.quit();
                            }
                        }))
                        .child("Restart to Update")
                        .into_any_element(),
                )
            }
            _ => None,
        };

        let right_inset = if cfg!(target_os = "windows") {
            px(0.0)
        } else {
            px(10.0)
        };

        let rail_toggle_in_left_slot =
            !cfg!(target_os = "macos") && !self.is_standalone_window && self.sidebar_open;

        let build_rail_toggle = |cx: &mut Context<Self>| {
            div()
                .id("titlebar-rail-toggle")
                .w(px(28.0))
                .h(px(28.0))
                .rounded(px(7.0))
                .bg(if !self.sidebar_open {
                    theme.accent_soft
                } else {
                    gpui::transparent_black()
                })
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .hover(|s| s.bg(theme.tab_hover_bg))
                .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
                .child(render_icon(
                    ICON_PANEL_LEFT,
                    15.0,
                    if !self.sidebar_open {
                        theme.accent
                    } else {
                        theme.text_secondary
                    },
                ))
        };

        // Single continuous 40 px topbar spanning 100% width in `theme.chrome_bg` — no vertical
        // seam splitting macOS traffic lights from the title, and no bottom divider cutting across
        // the C2 sidebar rail.
        div()
            .id("titlebar")
            .w_full()
            .h(px(theme.titlebar_height))
            .pr(right_inset)
            .bg(theme.chrome_bg)
            .flex()
            .items_center()
            // Left slot: holds macOS traffic lights, or on Windows/Linux aligns the rail toggle
            // cleanly over the 76 px C2 sidebar rail when open.
            .child(
                div()
                    .w(px(if cfg!(target_os = "macos") || rail_toggle_in_left_slot {
                        theme.rail_width
                    } else if self.is_standalone_window {
                        14.0
                    } else {
                        10.0
                    }))
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .when(rail_toggle_in_left_slot, |el| {
                        el.child(build_rail_toggle(cx))
                    }),
            )
            // Rail toggle button (macOS / collapsed Windows rail) + clean current view / Mac title
            .child(
                div()
                    .pl(px(if rail_toggle_in_left_slot { 2.0 } else { 6.0 }))
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .when(!self.is_standalone_window && !rail_toggle_in_left_slot, |el| {
                        el.child(build_rail_toggle(cx))
                    })
                    .child(
                        div()
                            .max_w(px(320.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(13.0))
                            .text_color(theme.text_primary)
                            .child(SharedString::from(title_text)),
                    )
                    .when(
                        active_snap.as_ref().is_some_and(|s| s.profiler_recording),
                        |el| {
                            el.child(
                                div()
                                    .px(px(8.0))
                                    .py(px(2.0))
                                    .rounded(px(999.0))
                                    .bg(theme.danger_soft)
                                    .text_size(px(11.0))
                                    .text_color(theme.status_error)
                                    .child("Recording"),
                            )
                        },
                    ),
            )
            // Drag spacer (never wraps child caption controls so Windows HTMIN/HTMAX/HTCLOSE work)
            .child(
                div()
                    .id("titlebar-drag-spacer")
                    .flex_1()
                    .min_w(px(24.0))
                    .h_full()
                    .window_control_area(WindowControlArea::Drag)
                    .when(cfg!(target_os = "macos"), |el| {
                        el.on_mouse_down(MouseButton::Left, |event, window, cx| {
                            if event.click_count >= 2 {
                                window.titlebar_double_click();
                            } else {
                                window.start_window_move();
                            }
                            cx.stop_propagation();
                        })
                    }),
            )
            // Right contextual actions
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .when(cfg!(target_os = "windows"), |el| el.mr(px(4.0)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .when_some(update_pill, |el, pill| el.child(pill))
                    .when_some(active_session.zip(active_snap), |el, (sv, snap)| {
                        let sv_audio = sv.clone();
                        let sv_files = sv.clone();
                        let sv_controls = sv.clone();
                        el.when(snap.high_performance_active, |row| {
                            row.child(
                                div()
                                    .id("tb-hp-audio")
                                    .w(px(28.0))
                                    .h(px(28.0))
                                    .rounded(px(7.0))
                                    .bg(if !snap.audio_muted {
                                        theme.accent_soft
                                    } else {
                                        gpui::transparent_black()
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.tab_hover_bg))
                                    .on_click(move |_, _, cx| {
                                        sv_audio.update(cx, |v, cx| v.toggle_audio_mute(cx));
                                    })
                                    .child(render_icon(
                                        if snap.audio_muted {
                                            ICON_SOUND_OFF
                                        } else {
                                            ICON_SOUND_ON
                                        },
                                        15.0,
                                        if !snap.audio_muted {
                                            theme.accent
                                        } else {
                                            theme.text_secondary
                                        },
                                    )),
                            )
                        })
                        .child(
                            div()
                                .id("tb-files")
                                .px(px(10.0))
                                .py(px(4.5))
                                .rounded(px(8.0))
                                .bg(theme.card_bg)
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.0))
                                .text_color(theme.text_primary)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.card_hover_bg))
                                .on_click(move |_, _, cx| {
                                    sv_files.update(cx, |v, cx| v.emit_open_files(cx));
                                })
                                .child(render_icon(ICON_FILES, 14.0, theme.text_secondary))
                                .child("Files"),
                        )
                        .child(
                            div()
                                .id("tb-session-controls")
                                .px(px(10.0))
                                .py(px(4.5))
                                .rounded(px(8.0))
                                .bg(if snap.session_menu_open {
                                    theme.accent_soft
                                } else {
                                    theme.card_bg
                                })
                                .border_1()
                                .border_color(if snap.session_menu_open {
                                    theme.accent
                                } else {
                                    theme.border
                                })
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .text_size(px(12.0))
                                .text_color(if snap.session_menu_open {
                                    theme.accent
                                } else {
                                    theme.text_primary
                                })
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.card_hover_bg))
                                .on_click(move |_, _, cx| {
                                    sv_controls.update(cx, |v, cx| v.toggle_special_keys(cx));
                                })
                                .child(render_icon(
                                    ICON_PANEL_RIGHT,
                                    14.0,
                                    if snap.session_menu_open {
                                        theme.accent
                                    } else {
                                        theme.text_secondary
                                    },
                                ))
                                .child("Controls"),
                        )
                    })
                    .when(!in_session && self.active_tab == ActiveTab::Home, |el| {
                        el.child(
                            div()
                                .id("tb-add-mac")
                                .px(px(10.0))
                                .py(px(4.5))
                                .rounded(px(8.0))
                                .bg(theme.card_bg)
                                .border_1()
                                .border_color(theme.border)
                                .text_size(px(12.0))
                                .text_color(theme.text_primary)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.card_hover_bg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_host_editor(None, window, cx);
                                }))
                                .child("+ Add Mac"),
                        )
                    }),
            )
            .when(cfg!(target_os = "windows"), |el| {
                el.child(render_windows_caption_controls(theme, window))
            })
    }

    fn render_c2_rail(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let home_active = self.active_tab == ActiveTab::Home;
        let observe_active = self.active_tab == ActiveTab::ObserveGrid;
        let settings_active = self.active_tab == ActiveTab::Settings;

        div()
            .id("c2-rail")
            .w(px(theme.rail_width))
            .flex_shrink_0()
            .h_full()
            .bg(theme.chrome_bg)
            .px(px(6.0))
            .pt(px(4.0))
            .pb(px(12.0))
            .flex()
            .flex_col()
            .items_center()
            .gap(px(3.0))
            .child(c2_rail_item(
                "rail-home",
                ICON_HOME,
                "Macs",
                home_active,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.switch_to_tab(ActiveTab::Home, window, cx);
                }),
            ))
            .child(c2_rail_item(
                "rail-observe",
                ICON_OBSERVE,
                "Observe",
                observe_active,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.open_observe_grid(window, cx);
                }),
            ))
            // Subtle divider separating navigation from active Mac sessions
            .child(
                div()
                    .w(px(30.0))
                    .h(px(1.0))
                    .my(px(6.0))
                    .bg(theme.border),
            )
            // Active Mac sessions (hardware silhouette icon + truncated name, zero abbreviations)
            .children(self.tabs.iter().map(|tab| {
                let id = tab.id;
                let active = self.active_tab == ActiveTab::Session(id);
                let icon_path = host_icon_path(tab.icon);
                let short_title = tab.title.clone();
                let icon_color = if active {
                    theme.accent
                } else {
                    theme.text_secondary
                };
                let label_color = if active {
                    theme.accent
                } else {
                    theme.text_secondary
                };
                div()
                    .id(("rail-session", id.as_u128() as u64))
                    .relative()
                    .w(px(66.0))
                    .px(px(3.0))
                    .py(px(6.0))
                    .rounded(px(10.0))
                    .bg(if active {
                        theme.tab_active_bg
                    } else {
                        gpui::transparent_black()
                    })
                    .border_1()
                    .border_color(if active {
                        theme.border
                    } else {
                        gpui::transparent_black()
                    })
                    .flex()
                    .flex_col()
                    .items_center()
                    .gap(px(3.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.tab_hover_bg))
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_to_tab(ActiveTab::Session(id), window, cx);
                    }))
                    .when(active, |el| {
                        el.child(
                            div()
                                .absolute()
                                .left(px(-5.0))
                                .top(px(10.0))
                                .bottom(px(10.0))
                                .w(px(3.0))
                                .rounded_r(px(3.0))
                                .bg(theme.accent),
                        )
                    })
                    .child(render_icon(icon_path, 18.0, icon_color))
                    .child(
                        div()
                            .max_w(px(60.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(10.0))
                            .text_color(label_color)
                            .child(SharedString::from(short_title)),
                    )
                    .child(
                        div()
                            .id(("rail-close", id.as_u128() as u64))
                            .absolute()
                            .top(px(3.0))
                            .right(px(3.0))
                            .w(px(16.0))
                            .h(px(16.0))
                            .rounded_full()
                            .flex()
                            .items_center()
                            .justify_center()
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.status_error).text_color(gpui::white()))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab_by_id(id, window, cx);
                            }))
                            .child(gpui::svg().path(ICON_CLOSE).size(px(8.0)).flex_shrink_0()),
                    )
            }))
            .child(c2_rail_item(
                "rail-new-connect",
                ICON_PLUS,
                "New",
                false,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.open_quick_connect(None, None, None, window, cx);
                }),
            ))
            .child(div().flex_1())
            .child(c2_rail_item(
                "rail-search",
                ICON_SEARCH,
                "Search",
                false,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.open_command_palette(window, cx);
                }),
            ))
            .child(c2_rail_item(
                "rail-settings",
                ICON_SETTINGS,
                "Settings",
                settings_active,
                theme,
                cx.listener(|this, _, window, cx| {
                    this.open_settings_tab(window, cx);
                }),
            ))
    }

    fn render_home(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let query = self.home_query.text().trim().to_ascii_lowercase();
        let (saved, nearby, recents) = self.filtered_home_lists();
        let vault_unlocked = self.vault.is_unlocked();
        let vault_exists = self.vault.exists();
        let selected = self.resolved_home_selection(&saved, &nearby);
        let show_scanning = vault_unlocked
            && saved.is_empty()
            && nearby.is_empty()
            && self.discovered_macs.is_empty();

        // Left pane: Filter + Saved Macs + Nearby + unsaved Recents + Quick Connect footer
        let left_pane = div()
            .w(px(312.0))
            .flex_shrink_0()
            .h_full()
            .border_r_1()
            .border_color(theme.border_subtle)
            .bg(theme.surface_bg)
            .p(px(14.0))
            .flex()
            .flex_col()
            .gap(px(12.0))
            // Search input
            .child(
                div()
                    .id("home-quickbar")
                    .flex_shrink_0()
                    .w_full()
                    .h(px(36.0))
                    .px(px(10.0))
                    .rounded(px(9.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(if self.home_query_focused {
                        theme.accent
                    } else {
                        theme.border
                    })
                    .flex()
                    .items_center()
                    .gap(px(8.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, window, cx| {
                            this.focus_handle.focus(window, cx);
                            this.home_query_focused = true;
                            cx.notify();
                            cx.stop_propagation();
                        }),
                    )
                    .child(render_icon(ICON_SEARCH, 15.0, theme.text_muted))
                    .child(div().flex_1().min_w_0().child(self.home_query.render(
                        "Filter Macs…",
                        self.home_query_focused,
                        theme,
                    ))),
            )
            // Scrollable host list
            .child(
                div()
                    .id("home-mac-list")
                    .flex_1()
                    .min_h_0()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    // Saved Macs section
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .px(px(4.0))
                                    .text_size(px(10.5))
                                    .text_color(theme.text_muted)
                                    .child("SAVED MACS"),
                            )
                            .child(if !vault_unlocked {
                                div()
                                    .p(px(12.0))
                                    .rounded(px(10.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(if vault_exists {
                                        theme.accent
                                    } else {
                                        theme.border
                                    })
                                    .flex()
                                    .flex_col()
                                    .gap(px(9.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(render_icon(
                                                ICON_LOCK,
                                                14.0,
                                                if vault_exists {
                                                    theme.accent
                                                } else {
                                                    theme.text_secondary
                                                },
                                            ))
                                            .child(
                                                div()
                                                    .text_size(px(12.5))
                                                    .text_color(theme.text_primary)
                                                    .child(if vault_exists {
                                                        "Vault is locked"
                                                    } else {
                                                        "Encrypted Vault"
                                                    }),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.5))
                                            .line_height(px(16.0))
                                            .text_color(theme.text_muted)
                                            .child(if vault_exists {
                                                "Unlock to view and connect to your saved Macs."
                                            } else {
                                                "Open an existing synced vault or create a new one."
                                            }),
                                    )
                                    .child(if vault_exists {
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .id("home-list-unlock-vault")
                                                    .flex_1()
                                                    .h(px(30.0))
                                                    .rounded(px(7.0))
                                                    .bg(theme.accent)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(12.0))
                                                    .text_color(theme.accent_fg)
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.open_vault_modal(window, cx);
                                                    }))
                                                    .child("Unlock Vault"),
                                            )
                                            .child(
                                                div()
                                                    .id("home-list-switch-vault")
                                                    .h(px(30.0))
                                                    .px(px(10.0))
                                                    .rounded(px(7.0))
                                                    .bg(theme.surface_bg)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(12.0))
                                                    .text_color(theme.text_secondary)
                                                    .cursor_pointer()
                                                    .hover(|s| {
                                                        s.bg(theme.card_hover_bg)
                                                            .text_color(theme.text_primary)
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.browse_for_existing_vault(window, cx);
                                                    }))
                                                    .child("Switch…"),
                                            )
                                            .into_any_element()
                                    } else {
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .id("home-list-open-existing-vault")
                                                    .flex_1()
                                                    .h(px(30.0))
                                                    .rounded(px(7.0))
                                                    .bg(theme.accent)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(12.0))
                                                    .text_color(theme.accent_fg)
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.browse_for_existing_vault(window, cx);
                                                    }))
                                                    .child("Open Existing…"),
                                            )
                                            .child(
                                                div()
                                                    .id("home-list-create-vault")
                                                    .h(px(30.0))
                                                    .px(px(10.0))
                                                    .rounded(px(7.0))
                                                    .bg(theme.surface_bg)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .text_size(px(12.0))
                                                    .text_color(theme.text_secondary)
                                                    .cursor_pointer()
                                                    .hover(|s| {
                                                        s.bg(theme.card_hover_bg)
                                                            .text_color(theme.text_primary)
                                                    })
                                                    .on_click(cx.listener(|this, _, window, cx| {
                                                        cx.stop_propagation();
                                                        this.open_vault_modal(window, cx);
                                                    }))
                                                    .child("Create"),
                                            )
                                            .into_any_element()
                                    })
                                    .into_any_element()
                            } else if saved.is_empty() {
                                div()
                                    .px(px(6.0))
                                    .py(px(6.0))
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child(if query.is_empty() {
                                        "No saved Macs yet."
                                    } else {
                                        "No matching saved Macs."
                                    })
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(3.0))
                                    .children(saved.iter().map(|host| {
                                        let host_id = host.id;
                                        let id_u64 = host_id.as_u128() as u64;
                                        let is_selected =
                                            selected == Some(HomeSelection::Saved(host_id));
                                        let is_open =
                                            self.active_tab_for_saved_host(host_id).is_some();
                                        let resolved_icon = host.resolved_icon();
                                        let (badge_bg, badge_fg) =
                                            host_icon_tint(resolved_icon, theme.is_dark);

                                        div()
                                            .id(("saved-list-item", id_u64))
                                            .px(px(10.0))
                                            .py(px(9.0))
                                            .rounded(px(10.0))
                                            .bg(if is_selected {
                                                theme.card_bg
                                            } else {
                                                gpui::transparent_black()
                                            })
                                            .border_1()
                                            .border_color(if is_selected {
                                                theme.border
                                            } else {
                                                gpui::transparent_black()
                                            })
                                            .flex()
                                            .items_center()
                                            .gap(px(10.0))
                                            .cursor_pointer()
                                            .hover(|s| {
                                                if is_selected {
                                                    s
                                                } else {
                                                    s.bg(theme.card_hover_bg)
                                                }
                                            })
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.home_query_focused = false;
                                                this.selected_home_item =
                                                    Some(HomeSelection::Saved(host_id));
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .w(px(34.0))
                                                    .h(px(34.0))
                                                    .flex_shrink_0()
                                                    .rounded(px(9.0))
                                                    .bg(badge_bg)
                                                    .flex()
                                                    .items_center()
                                                    .justify_center()
                                                    .child(render_icon(
                                                        host_icon_path(resolved_icon),
                                                        18.0,
                                                        badge_fg,
                                                    )),
                                            )
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .flex()
                                                    .flex_col()
                                                    .gap(px(1.0))
                                                    .child(
                                                        div()
                                                            .overflow_hidden()
                                                            .whitespace_nowrap()
                                                            .truncate()
                                                            .text_size(px(13.0))
                                                            .text_color(theme.text_primary)
                                                            .child(SharedString::from(
                                                                host.name.clone(),
                                                            )),
                                                    )
                                                    .child(
                                                        div()
                                                            .overflow_hidden()
                                                            .whitespace_nowrap()
                                                            .truncate()
                                                            .text_size(px(11.5))
                                                            .text_color(theme.text_muted)
                                                            .child(SharedString::from(
                                                                host.hostname.clone(),
                                                            )),
                                                    ),
                                            )
                                            .when(is_open, |el| {
                                                el.child(
                                                    div()
                                                        .flex_shrink_0()
                                                        .px(px(7.0))
                                                        .py(px(2.0))
                                                        .rounded(px(99.0))
                                                        .bg(theme.accent_soft)
                                                        .text_size(px(10.5))
                                                        .text_color(theme.accent)
                                                        .child("Open"),
                                                )
                                            })
                                    }))
                                    .into_any_element()
                            }),
                    )
                    // Nearby section (Bonjour / mDNS, unsaved only)
                    .when(!nearby.is_empty() || show_scanning, |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .px(px(4.0))
                                        .text_size(px(10.5))
                                        .text_color(theme.text_muted)
                                        .child("NEARBY"),
                                )
                                .child(if nearby.is_empty() {
                                    div()
                                        .px(px(6.0))
                                        .text_size(px(11.5))
                                        .text_color(theme.text_muted)
                                        .child("Scanning local network…")
                                        .into_any_element()
                                } else {
                                    div()
                                        .flex()
                                        .flex_col()
                                        .gap(px(3.0))
                                        .children(nearby.iter().enumerate().map(|(idx, mac)| {
                                            let hostname = mac.hostname.clone();
                                            let is_selected = selected
                                                == Some(HomeSelection::Nearby(hostname.clone()));
                                            let (badge_bg, badge_fg) = host_icon_tint(
                                                HostIcon::infer_from_name(
                                                    &mac.name,
                                                    &mac.hostname,
                                                ),
                                                theme.is_dark,
                                            );
                                            let inferred_icon = HostIcon::infer_from_name(
                                                &mac.name,
                                                &mac.hostname,
                                            );
                                            div()
                                                .id(("nearby-list-item", idx))
                                                .px(px(10.0))
                                                .py(px(9.0))
                                                .rounded(px(10.0))
                                                .bg(if is_selected {
                                                    theme.card_bg
                                                } else {
                                                    gpui::transparent_black()
                                                })
                                                .border_1()
                                                .border_color(if is_selected {
                                                    theme.border
                                                } else {
                                                    gpui::transparent_black()
                                                })
                                                .flex()
                                                .items_center()
                                                .gap(px(10.0))
                                                .cursor_pointer()
                                                .hover(|s| {
                                                    if is_selected {
                                                        s
                                                    } else {
                                                        s.bg(theme.card_hover_bg)
                                                    }
                                                })
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.home_query_focused = false;
                                                    this.selected_home_item =
                                                        Some(HomeSelection::Nearby(
                                                            hostname.clone(),
                                                        ));
                                                    cx.notify();
                                                }))
                                                .child(
                                                    div()
                                                        .w(px(34.0))
                                                        .h(px(34.0))
                                                        .flex_shrink_0()
                                                        .rounded(px(9.0))
                                                        .bg(badge_bg)
                                                        .flex()
                                                        .items_center()
                                                        .justify_center()
                                                        .child(render_icon(
                                                            host_icon_path(inferred_icon),
                                                            18.0,
                                                            badge_fg,
                                                        )),
                                                )
                                                .child(
                                                    div()
                                                        .flex_1()
                                                        .min_w_0()
                                                        .flex()
                                                        .flex_col()
                                                        .gap(px(1.0))
                                                        .child(
                                                            div()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_size(px(13.0))
                                                                .text_color(theme.text_primary)
                                                                .child(SharedString::from(
                                                                    mac.name.clone(),
                                                                )),
                                                        )
                                                        .child(
                                                            div()
                                                                .overflow_hidden()
                                                                .whitespace_nowrap()
                                                                .truncate()
                                                                .text_size(px(11.5))
                                                                .text_color(theme.text_muted)
                                                                .child(SharedString::from(format!(
                                                                    "{}:{}",
                                                                    mac.preferred_address(),
                                                                    mac.port
                                                                ))),
                                                        ),
                                                )
                                        }))
                                        .into_any_element()
                                }),
                        )
                    })
                    // Unsaved Recent quick-connect addresses (only shown if any exist)
                    .when(!recents.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(6.0))
                                .child(
                                    div()
                                        .px(px(4.0))
                                        .flex()
                                        .items_center()
                                        .justify_between()
                                        .child(
                                            div()
                                                .text_size(px(10.5))
                                                .text_color(theme.text_muted)
                                                .child("RECENT"),
                                        )
                                        .child(
                                            div()
                                                .id("home-recents-clear")
                                                .text_size(px(10.5))
                                                .text_color(theme.text_muted)
                                                .cursor_pointer()
                                                .hover(|s| s.text_color(theme.text_primary))
                                                .on_click(cx.listener(|this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    this.config.recent_hosts.clear();
                                                    let _ = this.config.save();
                                                    cx.notify();
                                                }))
                                                .child("Clear"),
                                        ),
                                )
                                .child(div().flex().flex_col().gap(px(3.0)).children(
                                    recents.into_iter().map(|r| {
                                        let host_c = r.host.clone();
                                        let port_c = r.port;
                                        let user_c = r.username.clone();
                                        div()
                                            .id(("recent-mac", r.id.as_u128() as u64))
                                            .px(px(10.0))
                                            .py(px(7.0))
                                            .rounded(px(8.0))
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(theme.card_hover_bg)
                                                    .text_color(theme.text_primary)
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                cx.stop_propagation();
                                                this.open_quick_connect(
                                                    Some(&host_c),
                                                    Some(port_c),
                                                    user_c.as_deref(),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(SharedString::from(format!(
                                                "{}:{}",
                                                r.host, r.port
                                            )))
                                    }),
                                )),
                        )
                    }),
            )
            // Bottom Quick Connect button
            .child(
                div()
                    .flex_shrink_0()
                    .pt(px(10.0))
                    .border_t_1()
                    .border_color(theme.border_subtle)
                    .child(
                        div()
                            .id("home-quick-connect-btn")
                            .w_full()
                            .h(px(34.0))
                            .rounded(px(9.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_center()
                            .gap(px(6.0))
                            .text_size(px(12.5))
                            .text_color(theme.text_secondary)
                            .cursor_pointer()
                            .hover(|s| {
                                s.bg(theme.card_hover_bg).text_color(theme.text_primary)
                            })
                            .on_click(cx.listener(|this, _, window, cx| {
                                cx.stop_propagation();
                                let q = this.home_query.text().trim().to_string();
                                if q.is_empty() {
                                    this.open_quick_connect(None, None, None, window, cx);
                                } else {
                                    this.open_quick_connect(Some(&q), None, None, window, cx);
                                }
                            }))
                            .child(render_icon(ICON_PLUS, 13.0, theme.text_muted))
                            .child("Quick Connect…"),
                    ),
            );

        // Right pane: C1 State-Aware Settings-Style Inspector
        let detail_body = match selected {
            Some(HomeSelection::Saved(host_id)) => {
                if let Some(host) = saved.iter().find(|h| h.id == host_id).cloned() {
                    self.render_saved_host_inspector(host, cx).into_any_element()
                } else {
                    self.render_empty_inspector(vault_unlocked, vault_exists, !query.is_empty(), cx)
                        .into_any_element()
                }
            }
            Some(HomeSelection::Nearby(ref hostname)) => {
                if let Some(mac) = nearby.iter().find(|m| m.hostname == *hostname).cloned() {
                    self.render_nearby_mac_inspector(mac, cx).into_any_element()
                } else {
                    self.render_empty_inspector(vault_unlocked, vault_exists, !query.is_empty(), cx)
                        .into_any_element()
                }
            }
            None => self
                .render_empty_inspector(vault_unlocked, vault_exists, !query.is_empty(), cx)
                .into_any_element(),
        };

        let right_pane = div()
            .id("home-detail-pane")
            .flex_1()
            .min_w_0()
            .h_full()
            .overflow_y_scroll()
            .px(px(40.0))
            .py(px(30.0))
            .child(
                div()
                    .w_full()
                    .max_w(px(740.0))
                    .flex()
                    .flex_col()
                    .gap(px(22.0))
                    // Optional toast banner
                    .when_some(self.toast.clone(), |el, msg| {
                        el.child(
                            div()
                                .px(px(14.0))
                                .py(px(9.0))
                                .rounded(px(10.0))
                                .bg(theme.accent_soft)
                                .border_1()
                                .border_color(theme.accent)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.text_primary)
                                        .child(SharedString::from(msg)),
                                )
                                .child(
                                    div()
                                        .id("dismiss-toast")
                                        .flex_shrink_0()
                                        .text_size(px(11.0))
                                        .text_color(theme.accent)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toast = None;
                                            cx.notify();
                                        }))
                                        .child("Dismiss"),
                                ),
                        )
                    })
                    .child(detail_body),
            );

        div()
            .id("home-dashboard")
            .size_full()
            .bg(theme.surface_bg)
            .flex()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    if this.home_query_focused {
                        this.home_query_focused = false;
                        cx.notify();
                    }
                }),
            )
            .child(left_pane)
            .child(right_pane)
    }

    fn render_saved_host_inspector(
        &self,
        host: MacHost,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = &self.theme;
        let host_id = host.id;
        let id_u64 = host_id.as_u128() as u64;
        let resolved_icon = host.resolved_icon();
        let (badge_bg, badge_fg) = host_icon_tint(resolved_icon, theme.is_dark);
        let addr_full = format!("{}:{}", host.hostname, host.port);
        let addr_copy = addr_full.clone();
        let account = host
            .username
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let vpn_addr = host
            .vpn_hostname
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let wol_mac = host
            .mac_address
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let rsa_short = host
            .rsa_host_fingerprint
            .as_deref()
            .map(blick_rfb::short_rsa_fingerprint);

        let active_tab = self
            .active_tab_for_saved_host(host_id)
            .map(|idx| (self.tabs[idx].id, self.tabs[idx].view.clone()));

        if let Some((tab_id, view)) = active_tab {
            let live_virtual = view.read(cx).is_virtual_display();
            let live_view_only = view.read(cx).is_observe_only();
            let h_edit = host.clone();
            let view_match = view.clone();
            let view_screen = view.clone();
            let view_obs = view.clone();
            let view_files = view.clone();

            // CONNECTED STATE: every control in Active Session acts live on the running session
            div()
                .flex()
                .flex_col()
                .gap(px(24.0))
                // Header
                .child(
                    div()
                        .pb(px(20.0))
                        .border_b_1()
                        .border_color(theme.border_subtle)
                        .flex()
                        .items_center()
                        .gap(px(16.0))
                        .child(
                            div()
                                .w(px(46.0))
                                .h(px(46.0))
                                .flex_shrink_0()
                                .rounded(px(12.0))
                                .bg(badge_bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(render_icon(
                                    host_icon_path(resolved_icon),
                                    24.0,
                                    badge_fg,
                                )),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(10.0))
                                        .child(
                                            div()
                                                .text_size(px(20.0))
                                                .text_color(theme.text_primary)
                                                .truncate()
                                                .child(SharedString::from(host.name.clone())),
                                        )
                                        .child(
                                            div()
                                                .flex_shrink_0()
                                                .px(px(8.0))
                                                .py(px(2.0))
                                                .rounded(px(99.0))
                                                .bg(theme.accent_soft)
                                                .text_size(px(11.0))
                                                .text_color(theme.accent)
                                                .child("Connected"),
                                        ),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(theme.text_muted)
                                        .truncate()
                                        .child(SharedString::from(addr_full.clone())),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .id(("insp-switch", id_u64))
                                        .h(px(34.0))
                                        .px(px(15.0))
                                        .rounded(px(9.0))
                                        .bg(theme.accent)
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.5))
                                        .text_color(theme.accent_fg)
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.switch_to_tab(
                                                ActiveTab::Session(tab_id),
                                                window,
                                                cx,
                                            );
                                        }))
                                        .child("Switch to Session"),
                                )
                                .child(
                                    div()
                                        .id(("insp-disconnect", id_u64))
                                        .h(px(34.0))
                                        .px(px(13.0))
                                        .rounded(px(9.0))
                                        .bg(theme.danger_soft)
                                        .border_1()
                                        .border_color(theme.status_error)
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.5))
                                        .text_color(theme.status_error)
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.close_tab_by_id(tab_id, window, cx);
                                        }))
                                        .child("Disconnect"),
                                )
                                .child(
                                    div()
                                        .id(("insp-edit-live", id_u64))
                                        .h(px(34.0))
                                        .px(px(13.0))
                                        .rounded(px(9.0))
                                        .bg(theme.card_bg)
                                        .border_1()
                                        .border_color(theme.border)
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.5))
                                        .text_color(theme.text_primary)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.card_hover_bg))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_host_editor(Some(h_edit.clone()), window, cx);
                                        }))
                                        .child("Edit"),
                                ),
                        ),
                )
                // Active Session live controls
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .px(px(4.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("ACTIVE SESSION"),
                        )
                        .child(
                            div()
                                .rounded(px(12.0))
                                .bg(theme.card_bg)
                                .border_1()
                                .border_color(theme.border_subtle)
                                .flex()
                                .flex_col()
                                .child(inspector_row(
                                    "Display Mode",
                                    Some("Applies immediately to the running session"),
                                    div()
                                        .p(px(3.0))
                                        .rounded(px(8.0))
                                        .bg(theme.surface_bg)
                                        .border_1()
                                        .border_color(theme.border_subtle)
                                        .flex()
                                        .items_center()
                                        .gap(px(2.0))
                                        .child(
                                            div()
                                                .id(("insp-live-match", id_u64))
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(6.0))
                                                .bg(if live_virtual {
                                                    theme.card_bg
                                                } else {
                                                    gpui::transparent_black()
                                                })
                                                .text_size(px(12.0))
                                                .text_color(if live_virtual {
                                                    theme.text_primary
                                                } else {
                                                    theme.text_secondary
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    view_match.update(cx, |v, cx| {
                                                        v.set_virtual_display(true, cx);
                                                    });
                                                    cx.notify();
                                                }))
                                                .child("Match Window"),
                                        )
                                        .child(
                                            div()
                                                .id(("insp-live-phys", id_u64))
                                                .px(px(10.0))
                                                .py(px(5.0))
                                                .rounded(px(6.0))
                                                .bg(if !live_virtual {
                                                    theme.card_bg
                                                } else {
                                                    gpui::transparent_black()
                                                })
                                                .text_size(px(12.0))
                                                .text_color(if !live_virtual {
                                                    theme.text_primary
                                                } else {
                                                    theme.text_secondary
                                                })
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |_, _, _, cx| {
                                                    view_screen.update(cx, |v, cx| {
                                                        v.set_virtual_display(false, cx);
                                                    });
                                                    cx.notify();
                                                }))
                                                .child("Mac's Screen"),
                                        ),
                                    theme,
                                    true,
                                ))
                                .child(inspector_row(
                                    "View Only",
                                    Some("Disable keyboard and pointer input on this session"),
                                    inspector_toggle(
                                        ("insp-live-viewonly", id_u64),
                                        live_view_only,
                                        theme,
                                        cx.listener(move |_, _, _, cx| {
                                            view_obs.update(cx, |v, cx| {
                                                v.set_observe_only(!live_view_only, cx);
                                            });
                                            cx.notify();
                                        }),
                                    ),
                                    theme,
                                    true,
                                ))
                                .child(inspector_row(
                                    "Window & Files",
                                    Some("Pop this session into its own window or transfer files"),
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .id(("insp-live-popout", id_u64))
                                                .h(px(28.0))
                                                .px(px(10.0))
                                                .rounded(px(7.0))
                                                .bg(theme.surface_bg)
                                                .border_1()
                                                .border_color(theme.border)
                                                .flex()
                                                .items_center()
                                                .text_size(px(12.0))
                                                .text_color(theme.text_primary)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.card_hover_bg))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.pop_out_tab(tab_id, window, cx);
                                                }))
                                                .child("Separate Window"),
                                        )
                                        .child(
                                            div()
                                                .id(("insp-live-files", id_u64))
                                                .h(px(28.0))
                                                .px(px(10.0))
                                                .rounded(px(7.0))
                                                .bg(theme.surface_bg)
                                                .border_1()
                                                .border_color(theme.border)
                                                .flex()
                                                .items_center()
                                                .text_size(px(12.0))
                                                .text_color(theme.text_primary)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.card_hover_bg))
                                                .on_click(cx.listener(move |this, _, window, cx| {
                                                    this.switch_to_tab(
                                                        ActiveTab::Session(tab_id),
                                                        window,
                                                        cx,
                                                    );
                                                    view_files.update(cx, |v, cx| {
                                                        v.emit_open_files(cx);
                                                    });
                                                }))
                                                .child("Files"),
                                        ),
                                    theme,
                                    false,
                                )),
                        ),
                )
                // Host Details card
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .px(px(4.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("HOST DETAILS"),
                        )
                        .child(
                            div()
                                .rounded(px(12.0))
                                .bg(theme.card_bg)
                                .border_1()
                                .border_color(theme.border_subtle)
                                .flex()
                                .flex_col()
                                .child(inspector_row(
                                    "Address",
                                    None,
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(theme.text_secondary)
                                                .child(SharedString::from(addr_full)),
                                        )
                                        .child(
                                            div()
                                                .id(("insp-copy-live", id_u64))
                                                .h(px(26.0))
                                                .px(px(9.0))
                                                .rounded(px(7.0))
                                                .bg(theme.surface_bg)
                                                .border_1()
                                                .border_color(theme.border)
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.5))
                                                .text_color(theme.text_primary)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.card_hover_bg))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            addr_copy.clone(),
                                                        ),
                                                    );
                                                    this.toast = Some("Copied address.".into());
                                                    cx.notify();
                                                }))
                                                .child("Copy"),
                                        ),
                                    theme,
                                    true,
                                ))
                                .when_some(account, |card, acct| {
                                    card.child(inspector_row(
                                        "Account",
                                        None,
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(theme.text_secondary)
                                            .child(SharedString::from(acct)),
                                        theme,
                                        true,
                                    ))
                                })
                                .child(inspector_row(
                                    "Pin to Observe Grid",
                                    Some("Include this Mac in the multi-Mac live overview"),
                                    inspector_toggle(
                                        ("insp-pin-live", id_u64),
                                        host.pinned_observe,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.update_saved_host_pref(
                                                host_id,
                                                |h| h.pinned_observe = !h.pinned_observe,
                                                cx,
                                            );
                                        }),
                                    ),
                                    theme,
                                    rsa_short.is_some(),
                                ))
                                .when_some(rsa_short, |card, fp| {
                                    card.child(inspector_row(
                                        "Pinned RSA Host Key",
                                        None,
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child(render_icon(
                                                ICON_SHIELD,
                                                14.0,
                                                theme.text_muted,
                                            ))
                                            .child(SharedString::from(fp)),
                                        theme,
                                        false,
                                    ))
                                }),
                        ),
                )
        } else {
            // DISCONNECTED STATE: Connection actions + saved per-Mac defaults for next connect
            let h_conn = host.clone();
            let h_obs = host.clone();
            let h_vpn = host.clone();
            let h_wol = host.clone();
            let h_edit = host.clone();
            let has_account = account.is_some();
            let has_vpn = vpn_addr.is_some();
            let has_wol = wol_mac.is_some();
            let has_rsa = rsa_short.is_some();

            div()
                .flex()
                .flex_col()
                .gap(px(24.0))
                // Header
                .child(
                    div()
                        .pb(px(20.0))
                        .border_b_1()
                        .border_color(theme.border_subtle)
                        .flex()
                        .items_center()
                        .gap(px(16.0))
                        .child(
                            div()
                                .w(px(46.0))
                                .h(px(46.0))
                                .flex_shrink_0()
                                .rounded(px(12.0))
                                .bg(badge_bg)
                                .flex()
                                .items_center()
                                .justify_center()
                                .child(render_icon(
                                    host_icon_path(resolved_icon),
                                    24.0,
                                    badge_fg,
                                )),
                        )
                        .child(
                            div()
                                .flex_1()
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(3.0))
                                .child(
                                    div()
                                        .text_size(px(20.0))
                                        .text_color(theme.text_primary)
                                        .truncate()
                                        .child(SharedString::from(host.name.clone())),
                                )
                                .child(
                                    div()
                                        .text_size(px(12.5))
                                        .text_color(theme.text_muted)
                                        .truncate()
                                        .child(SharedString::from(addr_full.clone())),
                                ),
                        )
                        .child(
                            div()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .id(("insp-connect", id_u64))
                                        .h(px(34.0))
                                        .px(px(16.0))
                                        .rounded(px(9.0))
                                        .bg(theme.accent)
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.5))
                                        .text_color(theme.accent_fg)
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.connect_saved_host(
                                                &h_conn, false, false, window, cx,
                                            );
                                        }))
                                        .child("Connect"),
                                )
                                .child(
                                    div()
                                        .id(("insp-observe", id_u64))
                                        .h(px(34.0))
                                        .px(px(13.0))
                                        .rounded(px(9.0))
                                        .bg(theme.card_bg)
                                        .border_1()
                                        .border_color(theme.border)
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.5))
                                        .text_color(theme.text_primary)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.card_hover_bg))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.connect_saved_host(
                                                &h_obs, false, true, window, cx,
                                            );
                                        }))
                                        .child("Observe"),
                                )
                                .child(
                                    div()
                                        .id(("insp-edit", id_u64))
                                        .h(px(34.0))
                                        .px(px(13.0))
                                        .rounded(px(9.0))
                                        .bg(theme.card_bg)
                                        .border_1()
                                        .border_color(theme.border)
                                        .flex()
                                        .items_center()
                                        .text_size(px(12.5))
                                        .text_color(theme.text_primary)
                                        .cursor_pointer()
                                        .hover(|s| s.bg(theme.card_hover_bg))
                                        .on_click(cx.listener(move |this, _, window, cx| {
                                            this.open_host_editor(Some(h_edit.clone()), window, cx);
                                        }))
                                        .child("Edit"),
                                ),
                        ),
                )
                // Connection Defaults section
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .px(px(4.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("CONNECTION DEFAULTS"),
                        )
                        .child(
                            div()
                                .rounded(px(12.0))
                                .bg(theme.card_bg)
                                .border_1()
                                .border_color(theme.border_subtle)
                                .flex()
                                .flex_col()
                                .child(inspector_row(
                                    "Display Mode",
                                    Some("Used when opening a new session to this Mac"),
                                    div()
                                        .p(px(3.0))
                                        .rounded(px(8.0))
                                        .bg(theme.surface_bg)
                                        .border_1()
                                        .border_color(theme.border_subtle)
                                        .flex()
                                        .items_center()
                                        .gap(px(2.0))
                                        .children(
                                            [
                                                ("Use Default", None),
                                                (
                                                    "Match Window",
                                                    Some(DisplayMode::VirtualHighPerformance),
                                                ),
                                                ("Mac's Screen", Some(DisplayMode::Physical)),
                                            ]
                                            .into_iter()
                                            .enumerate()
                                            .map(|(m_idx, (label, mode_opt))| {
                                                let active = host.display_mode == mode_opt;
                                                div()
                                                    .id((
                                                        "insp-def-dm",
                                                        id_u64.wrapping_add(m_idx as u64),
                                                    ))
                                                    .px(px(10.0))
                                                    .py(px(5.0))
                                                    .rounded(px(6.0))
                                                    .bg(if active {
                                                        theme.card_bg
                                                    } else {
                                                        gpui::transparent_black()
                                                    })
                                                    .text_size(px(12.0))
                                                    .text_color(if active {
                                                        theme.text_primary
                                                    } else {
                                                        theme.text_secondary
                                                    })
                                                    .cursor_pointer()
                                                    .on_click(cx.listener(
                                                        move |this, _, _, cx| {
                                                            this.update_saved_host_pref(
                                                                host_id,
                                                                |h| h.display_mode = mode_opt,
                                                                cx,
                                                            );
                                                        },
                                                    ))
                                                    .child(label)
                                            }),
                                        ),
                                    theme,
                                    true,
                                ))
                                .child(inspector_row(
                                    "Pin to Observe Grid",
                                    Some("Include this Mac in the multi-Mac live overview"),
                                    inspector_toggle(
                                        ("insp-pin", id_u64),
                                        host.pinned_observe,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.update_saved_host_pref(
                                                host_id,
                                                |h| h.pinned_observe = !h.pinned_observe,
                                                cx,
                                            );
                                        }),
                                    ),
                                    theme,
                                    true,
                                ))
                                .child(inspector_row(
                                    "Ask for Permission",
                                    Some(
                                        "Request access on this Mac instead of signing in with a password",
                                    ),
                                    inspector_toggle(
                                        ("insp-ask", id_u64),
                                        host.ask_for_permission,
                                        theme,
                                        cx.listener(move |this, _, _, cx| {
                                            this.update_saved_host_pref(
                                                host_id,
                                                |h| h.ask_for_permission = !h.ask_for_permission,
                                                cx,
                                            );
                                        }),
                                    ),
                                    theme,
                                    false,
                                )),
                        ),
                )
                // Connection details card (omits unconfigured optional rows)
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .px(px(4.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child("CONNECTION"),
                        )
                        .child(
                            div()
                                .rounded(px(12.0))
                                .bg(theme.card_bg)
                                .border_1()
                                .border_color(theme.border_subtle)
                                .flex()
                                .flex_col()
                                .child(inspector_row(
                                    "Address",
                                    None,
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(
                                            div()
                                                .text_size(px(12.5))
                                                .text_color(theme.text_secondary)
                                                .child(SharedString::from(addr_full)),
                                        )
                                        .child(
                                            div()
                                                .id(("insp-copy", id_u64))
                                                .h(px(26.0))
                                                .px(px(9.0))
                                                .rounded(px(7.0))
                                                .bg(theme.surface_bg)
                                                .border_1()
                                                .border_color(theme.border)
                                                .flex()
                                                .items_center()
                                                .text_size(px(11.5))
                                                .text_color(theme.text_primary)
                                                .cursor_pointer()
                                                .hover(|s| s.bg(theme.card_hover_bg))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            addr_copy.clone(),
                                                        ),
                                                    );
                                                    this.toast = Some("Copied address.".into());
                                                    cx.notify();
                                                }))
                                                .child("Copy"),
                                        ),
                                    theme,
                                    has_account || has_vpn || has_wol || has_rsa,
                                ))
                                .when_some(account, |card, acct| {
                                    card.child(inspector_row(
                                        "Account",
                                        None,
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(theme.text_secondary)
                                            .child(SharedString::from(acct)),
                                        theme,
                                        has_vpn || has_wol || has_rsa,
                                    ))
                                })
                                .when_some(vpn_addr, |card, vpn| {
                                    let vpn_label = format!("{vpn}:{}", host.port);
                                    card.child(inspector_row(
                                        "Alternate / VPN",
                                        Some(&vpn_label),
                                        div()
                                            .id(("insp-vpn", id_u64))
                                            .h(px(28.0))
                                            .px(px(10.0))
                                            .rounded(px(7.0))
                                            .bg(theme.surface_bg)
                                            .border_1()
                                            .border_color(theme.border)
                                            .flex()
                                            .items_center()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_primary)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.card_hover_bg))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.connect_saved_host(
                                                    &h_vpn, true, false, window, cx,
                                                );
                                            }))
                                            .child("Connect via VPN"),
                                        theme,
                                        has_wol || has_rsa,
                                    ))
                                })
                                .when_some(wol_mac, |card, mac_str| {
                                    card.child(inspector_row(
                                        "Wake-on-LAN",
                                        Some(&mac_str),
                                        div()
                                            .id(("insp-wol", id_u64))
                                            .h(px(28.0))
                                            .px(px(10.0))
                                            .rounded(px(7.0))
                                            .bg(theme.surface_bg)
                                            .border_1()
                                            .border_color(theme.border)
                                            .flex()
                                            .items_center()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_primary)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.card_hover_bg))
                                            .on_click(cx.listener(move |this, _, _, cx| {
                                                this.send_wol_for_host(&h_wol, cx);
                                            }))
                                            .child("Wake Mac"),
                                        theme,
                                        has_rsa,
                                    ))
                                })
                                .when_some(rsa_short, |card, fp| {
                                    card.child(inspector_row(
                                        "Pinned RSA Host Key",
                                        None,
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(6.0))
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child(render_icon(
                                                ICON_SHIELD,
                                                14.0,
                                                theme.text_muted,
                                            ))
                                            .child(SharedString::from(fp)),
                                        theme,
                                        false,
                                    ))
                                }),
                        ),
                )
        }
    }

    fn render_nearby_mac_inspector(
        &self,
        mac: DiscoveredMac,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = &self.theme;
        let inferred_icon = HostIcon::infer_from_name(&mac.name, &mac.hostname);
        let (badge_bg, badge_fg) = host_icon_tint(inferred_icon, theme.is_dark);
        let addr = mac.preferred_address();
        let addr_connect = addr.clone();
        let port = mac.port;
        let save_draft = MacHost::new(mac.name.clone(), mac.hostname.clone(), mac.port, None);
        let full_addr = format!("{addr}:{port}");

        div()
            .flex()
            .flex_col()
            .gap(px(24.0))
            .child(
                div()
                    .pb(px(20.0))
                    .border_b_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .items_center()
                    .gap(px(16.0))
                    .child(
                        div()
                            .w(px(46.0))
                            .h(px(46.0))
                            .flex_shrink_0()
                            .rounded(px(12.0))
                            .bg(badge_bg)
                            .flex()
                            .items_center()
                            .justify_center()
                            .child(render_icon(
                                host_icon_path(inferred_icon),
                                24.0,
                                badge_fg,
                            )),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(20.0))
                                    .text_color(theme.text_primary)
                                    .truncate()
                                    .child(SharedString::from(mac.name.clone())),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme.text_muted)
                                    .truncate()
                                    .child(SharedString::from(full_addr.clone())),
                            ),
                    )
                    .child(
                        div()
                            .flex_shrink_0()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("insp-nearby-connect")
                                    .h(px(34.0))
                                    .px(px(16.0))
                                    .rounded(px(9.0))
                                    .bg(theme.accent)
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.5))
                                    .text_color(theme.accent_fg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_quick_connect(
                                            Some(&addr_connect),
                                            Some(port),
                                            None,
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child("Connect"),
                            )
                            .child(
                                div()
                                    .id("insp-nearby-save")
                                    .h(px(34.0))
                                    .px(px(13.0))
                                    .rounded(px(9.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border)
                                    .flex()
                                    .items_center()
                                    .text_size(px(12.5))
                                    .text_color(theme.text_primary)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.card_hover_bg))
                                    .on_click(cx.listener(move |this, _, window, cx| {
                                        this.open_host_editor(
                                            Some(save_draft.clone()),
                                            window,
                                            cx,
                                        );
                                    }))
                                    .child("Save to Vault"),
                            ),
                    ),
            )
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .px(px(4.0))
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child("DISCOVERED ON LOCAL NETWORK"),
                    )
                    .child(
                        div()
                            .rounded(px(12.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .flex()
                            .flex_col()
                            .child(inspector_row(
                                "Hostname",
                                None,
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(mac.hostname)),
                                theme,
                                true,
                            ))
                            .child(inspector_row(
                                "Address",
                                None,
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme.text_secondary)
                                    .child(SharedString::from(full_addr)),
                                theme,
                                false,
                            )),
                    ),
            )
    }

    fn render_empty_inspector(
        &self,
        vault_unlocked: bool,
        vault_exists: bool,
        has_filter: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = &self.theme;
        if !vault_unlocked {
            return div()
                .p(px(24.0))
                .rounded(px(14.0))
                .bg(theme.card_bg)
                .border_1()
                .border_color(theme.border_subtle)
                .flex()
                .flex_col()
                .gap(px(14.0))
                .child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(4.0))
                        .child(
                            div()
                                .text_size(px(16.0))
                                .text_color(theme.text_primary)
                                .child(if vault_exists {
                                    "Encrypted vault is locked"
                                } else {
                                    "Set up your encrypted vault"
                                }),
                        )
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.text_secondary)
                                .child(if vault_exists {
                                    "Unlock to view and connect to your saved Macs."
                                } else {
                                    "Store Macs encrypted and sync across macOS and Windows via iCloud, OneDrive, Dropbox, or Git."
                                }),
                        ),
                )
                .child(if vault_exists {
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("home-vault-unlock-btn")
                                .h(px(34.0))
                                .px(px(16.0))
                                .rounded(px(9.0))
                                .bg(theme.accent)
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .text_color(theme.accent_fg)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_vault_modal(window, cx);
                                }))
                                .child("Unlock Vault"),
                        )
                        .child(
                            div()
                                .id("home-vault-switch-btn")
                                .h(px(34.0))
                                .px(px(14.0))
                                .rounded(px(9.0))
                                .bg(theme.surface_bg)
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .text_color(theme.text_primary)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.card_hover_bg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.browse_for_existing_vault(window, cx);
                                }))
                                .child("Switch Folder…"),
                        )
                        .into_any_element()
                } else {
                    div()
                        .flex()
                        .gap(px(8.0))
                        .child(
                            div()
                                .id("home-vault-open-existing-btn")
                                .h(px(34.0))
                                .px(px(16.0))
                                .rounded(px(9.0))
                                .bg(theme.accent)
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .text_color(theme.accent_fg)
                                .cursor_pointer()
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.browse_for_existing_vault(window, cx);
                                }))
                                .child("Open Existing Vault…"),
                        )
                        .child(
                            div()
                                .id("home-vault-unlock-btn")
                                .h(px(34.0))
                                .px(px(14.0))
                                .rounded(px(9.0))
                                .bg(theme.surface_bg)
                                .border_1()
                                .border_color(theme.border)
                                .flex()
                                .items_center()
                                .text_size(px(12.5))
                                .text_color(theme.text_primary)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.card_hover_bg))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_vault_modal(window, cx);
                                }))
                                .child("Create Vault"),
                        )
                        .into_any_element()
                })
                .into_any_element();
        }

        div()
            .p(px(24.0))
            .rounded(px(14.0))
            .bg(theme.card_bg)
            .border_1()
            .border_color(theme.border_subtle)
            .flex()
            .flex_col()
            .gap(px(14.0))
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .child(
                        div()
                            .text_size(px(15.0))
                            .text_color(theme.text_primary)
                            .child(if has_filter {
                                "No matching Macs"
                            } else {
                                "No saved Macs yet"
                            }),
                    )
                    .child(
                        div()
                            .text_size(px(12.5))
                            .text_color(theme.text_secondary)
                            .child(if has_filter {
                                "Try a different filter or press Enter to Quick Connect directly."
                            } else {
                                "Add a Mac to your encrypted vault or connect directly by hostname or IP."
                            }),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(8.0))
                    .child(
                        div()
                            .id("empty-add-mac-btn")
                            .h(px(34.0))
                            .px(px(15.0))
                            .rounded(px(9.0))
                            .bg(theme.accent)
                            .flex()
                            .items_center()
                            .text_size(px(12.5))
                            .text_color(theme.accent_fg)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_host_editor(None, window, cx);
                            }))
                            .child("Add Mac"),
                    )
                    .child(
                        div()
                            .id("empty-quick-connect-btn")
                            .h(px(34.0))
                            .px(px(14.0))
                            .rounded(px(9.0))
                            .bg(theme.surface_bg)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .text_size(px(12.5))
                            .text_color(theme.text_primary)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.card_hover_bg))
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_quick_connect(None, None, None, window, cx);
                            }))
                            .child("Quick Connect"),
                    ),
            )
            .into_any_element()
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_session = self.active_session_view();
        let in_session = active_session.is_some();
        let hide_titlebar = in_session && window.is_fullscreen();
        let show_rail = !self.is_standalone_window && self.sidebar_open && !hide_titlebar;

        // Keep native macOS 10-bit EDR sublayers hidden whenever another view is active or any
        // workspace modal or toast notification covers the session canvas.
        #[cfg(target_os = "macos")]
        {
            let covered = self.modal.is_some() || self.toast.is_some();
            for tab in &self.tabs {
                let is_active = self.active_tab == ActiveTab::Session(tab.id);
                tab.view.update(cx, |v, _| {
                    v.sync_workspace_visibility(is_active, covered);
                });
            }
        }

        let active_observe = if self.active_tab == ActiveTab::ObserveGrid {
            self.observe_grid.as_ref().map(|(v, _)| v.clone())
        } else {
            None
        };
        let active_settings = if self.active_tab == ActiveTab::Settings {
            self.settings_view.as_ref().map(|(v, _)| v.clone())
        } else {
            None
        };
        let modal_el = self.modal.as_ref().map(|m| match m {
            ActiveModal::QuickConnect { view, .. } => view.clone().into_any_element(),
            ActiveModal::CommandPalette { view, .. } => view.clone().into_any_element(),
            ActiveModal::HostEditor { view, .. } => view.clone().into_any_element(),
            ActiveModal::Vault { view, .. } => view.clone().into_any_element(),
            ActiveModal::FileTransfer { view, .. } => view.clone().into_any_element(),
        });

        let draw_manual_border =
            !cfg!(target_os = "macos") && !window.is_fullscreen() && !window.is_maximized();
        let border_color = self.theme.border;

        div()
            .id("workspace-root")
            .key_context("Workspace")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(self.theme.chrome_bg)
            .when(draw_manual_border, |el| {
                el.border_1().border_color(border_color).overflow_hidden()
            })
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" && this.toast.take().is_some() {
                    cx.notify();
                    cx.stop_propagation();
                    return;
                }
                this.handle_home_key_down(event, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenObserveGrid, window, cx| {
                this.open_observe_grid(window, cx);
            }))
            .on_action(cx.listener(|this, _: &QuickConnect, window, cx| {
                this.open_quick_connect(None, None, None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AddHost, window, cx| {
                this.open_host_editor(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings_tab(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CheckForUpdates, window, cx| {
                let channel = UpdateChannel::from_name(&this.config.update_channel);
                this.open_settings_tab(window, cx);
                this.check_for_updates(channel, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.toggle_sidebar(cx);
            }))
            .on_action(cx.listener(|this, _: &LockVault, _, cx| {
                this.lock_vault(cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| match this.active_tab {
                ActiveTab::Session(id) => this.close_tab_by_id(id, window, cx),
                ActiveTab::ObserveGrid => {
                    if let Some((grid, _)) = this.observe_grid.take() {
                        grid.update(cx, |g, _| g.release_gpu_textures(window));
                    }
                    this.switch_to_tab(ActiveTab::Home, window, cx);
                }
                ActiveTab::Settings => {
                    this.settings_view = None;
                    this.switch_to_tab(ActiveTab::Home, window, cx);
                }
                ActiveTab::Home => window.remove_window(),
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.cycle_tab(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                this.cycle_tab(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PopOutSession, window, cx| {
                if !this.is_standalone_window
                    && let ActiveTab::Session(id) = this.active_tab
                {
                    this.pop_out_tab(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleScaling, _, cx| {
                if let Some(view) = this.active_session_view() {
                    view.update(cx, |v, cx| v.toggle_scaling(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleKeyboardCapture, _, cx| {
                if let Some(view) = this.active_session_view() {
                    view.update(cx, |v, cx| v.toggle_keyboard_capture(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleObserveOnly, _, cx| {
                if let Some(view) = this.active_session_view() {
                    view.update(cx, |v, cx| v.toggle_observe_only(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleTheme, window, cx| {
                this.toggle_theme(window, cx);
            }))
            .when(!hide_titlebar, |el| {
                el.child(self.render_unified_topbar(window, cx))
            })
            .child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .min_h_0()
                    .flex()
                    .bg(self.theme.chrome_bg)
                    .overflow_hidden()
                    .when(show_rail, |el| el.child(self.render_c2_rail(cx)))
                    // Inset stage frame with top-left rounded corner merging cleanly into topbar+rail
                    .child(
                        div()
                            .flex_1()
                            .min_w_0()
                            .h_full()
                            .overflow_hidden()
                            .bg(self.theme.surface_bg)
                            .when(!hide_titlebar, |el| {
                                el.border_t_1().border_color(self.theme.border)
                            })
                            .when(show_rail, |el| {
                                el.border_l_1()
                                    .border_color(self.theme.border)
                                    .rounded_tl(px(11.0))
                            })
                            .child(if let Some(session_view) = active_session {
                                session_view.into_any_element()
                            } else if let Some(observe) = active_observe {
                                observe.into_any_element()
                            } else if let Some(settings) = active_settings {
                                settings.into_any_element()
                            } else {
                                self.render_home(cx).into_any_element()
                            }),
                    ),
            )
            .when_some(modal_el, |el, m| {
                el.child(
                    div()
                        .id("workspace-modal-layer")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                        .on_mouse_move(|_, _, cx| cx.stop_propagation())
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .child(m),
                )
            })
    }
}

fn c2_rail_item<F>(
    id: &'static str,
    icon: &'static str,
    label: &'static str,
    active: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    let color = if active {
        theme.accent
    } else {
        theme.text_secondary
    };
    div()
        .id(id)
        .relative()
        .w(px(64.0))
        .px(px(4.0))
        .py(px(6.0))
        .rounded(px(10.0))
        .bg(if active {
            theme.tab_active_bg
        } else {
            gpui::transparent_black()
        })
        .border_1()
        .border_color(if active {
            theme.border
        } else {
            gpui::transparent_black()
        })
        .flex()
        .flex_col()
        .items_center()
        .gap(px(3.0))
        .cursor_pointer()
        .hover(|s| s.bg(theme.tab_hover_bg))
        .on_click(on_click)
        .when(active, |el| {
            el.child(
                div()
                    .absolute()
                    .left(px(-6.0))
                    .top(px(10.0))
                    .bottom(px(10.0))
                    .w(px(3.0))
                    .rounded_r(px(3.0))
                    .bg(theme.accent),
            )
        })
        .child(render_icon(icon, 18.0, color))
        .child(
            div()
                .max_w(px(58.0))
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(10.0))
                .text_color(color)
                .child(label),
        )
}

fn inspector_row(
    title: &'static str,
    description: Option<&str>,
    control: impl IntoElement,
    theme: &Theme,
    bottom_border: bool,
) -> impl IntoElement {
    let desc = description.map(|s| SharedString::from(s.to_owned()));
    div()
        .px(px(16.0))
        .py(px(13.0))
        .when(bottom_border, |el| {
            el.border_b_1().border_color(theme.border_subtle)
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(16.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(13.0))
                        .text_color(theme.text_primary)
                        .child(title),
                )
                .when_some(desc, |el, d| {
                    el.child(
                        div()
                            .text_size(px(11.5))
                            .text_color(theme.text_muted)
                            .child(d),
                    )
                }),
        )
        .child(div().flex_shrink_0().child(control))
}

fn inspector_toggle<F>(
    id: (&'static str, u64),
    on: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .w(px(38.0))
        .h(px(22.0))
        .p(px(2.0))
        .rounded_full()
        .bg(if on { theme.accent } else { theme.surface_bg })
        .border_1()
        .border_color(if on { theme.accent } else { theme.border })
        .flex()
        .items_center()
        .when(on, |el| el.justify_end())
        .cursor_pointer()
        .on_click(on_click)
        .child(div().w(px(16.0)).h(px(16.0)).rounded_full().bg(gpui::white()))
}

fn render_windows_caption_controls(theme: &Theme, window: &Window) -> impl IntoElement {
    #[derive(Clone, Copy)]
    enum CaptionGlyph {
        Minimize,
        Maximize,
        Restore,
        Close,
    }

    fn caption_glyph_canvas(glyph: CaptionGlyph) -> impl IntoElement {
        canvas(
            move |_bounds, _window, _cx| {},
            move |bounds: Bounds<Pixels>, _, window, _cx| {
                let color = window.text_style().color;
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);
                let mut pb = PathBuilder::stroke(px(match glyph {
                    CaptionGlyph::Close => 1.15,
                    _ => 1.0,
                }));
                match glyph {
                    CaptionGlyph::Minimize => {
                        pb.move_to(point(px(x0), px(y0 + 5.0)));
                        pb.line_to(point(px(x0 + 10.0), px(y0 + 5.0)));
                    }
                    CaptionGlyph::Maximize => {
                        pb.move_to(point(px(x0 + 0.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 9.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 9.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 0.5)));
                    }
                    CaptionGlyph::Restore => {
                        pb.move_to(point(px(x0 + 2.5), px(y0 + 2.5)));
                        pb.line_to(point(px(x0 + 2.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 7.5)));
                        pb.line_to(point(px(x0 + 7.5), px(y0 + 7.5)));
                        pb.move_to(point(px(x0 + 0.5), px(y0 + 2.5)));
                        pb.line_to(point(px(x0 + 7.5), px(y0 + 2.5)));
                        pb.line_to(point(px(x0 + 7.5), px(y0 + 9.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 9.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 2.5)));
                    }
                    CaptionGlyph::Close => {
                        pb.move_to(point(px(x0 + 0.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 9.5)));
                        pb.move_to(point(px(x0 + 9.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 9.5)));
                    }
                }
                if let Ok(path) = pb.build() {
                    window.paint_path(path, color);
                }
            },
        )
        .w(px(10.0))
        .h(px(10.0))
    }

    let is_maximized = window.is_maximized();
    let hover_bg: Hsla = if theme.is_dark {
        rgba(0xffffff1a).into()
    } else {
        rgba(0x00000014).into()
    };

    div()
        .flex_none()
        .h_full()
        .flex()
        .items_center()
        .child(
            div()
                .id("win-btn-min")
                .w(px(46.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.text_primary)
                .hover(move |s| s.bg(hover_bg))
                .window_control_area(WindowControlArea::Min)
                .child(caption_glyph_canvas(CaptionGlyph::Minimize)),
        )
        .child(
            div()
                .id("win-btn-max")
                .w(px(46.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.text_primary)
                .hover(move |s| s.bg(hover_bg))
                .window_control_area(WindowControlArea::Max)
                .child(caption_glyph_canvas(if is_maximized {
                    CaptionGlyph::Restore
                } else {
                    CaptionGlyph::Maximize
                })),
        )
        .child(
            div()
                .id("win-btn-close")
                .w(px(46.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.text_primary)
                .hover(|s| s.bg(rgb(0xc42b1c)).text_color(gpui::white()))
                .window_control_area(WindowControlArea::Close)
                .child(caption_glyph_canvas(CaptionGlyph::Close)),
        )
}
