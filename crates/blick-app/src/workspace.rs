//! Main Blick workspace window: transparent titlebar, session tabs, Home dashboard,
//! Quick Connect modal, and standalone popped-out session windows.

use blick_rfb::ConnectionConfig;
use blick_vault::{LocalAppConfig, RecentHost};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, MouseButton, SharedString, Subscription, Window,
    div, prelude::*, px,
};
use uuid::Uuid;

use crate::actions::{
    CloseTab, NextTab, PopOutSession, PrevTab, QuickConnect, ToggleKeyboardCapture,
    ToggleObserveOnly, ToggleScaling, ToggleTheme,
};
use crate::quick_connect::{QuickConnectEvent, QuickConnectModal};
use crate::screen_view::{ConnectionState, ScreenView, ScreenViewEvent};
use crate::theme::Theme;

struct SessionTab {
    id: Uuid,
    title: String,
    view: Entity<ScreenView>,
    _sub: Subscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Home,
    Session(Uuid),
}

/// Top-level window view for both the main tabbed workspace and standalone popped-out Mac windows.
pub struct Workspace {
    focus_handle: FocusHandle,
    config: LocalAppConfig,
    theme: Theme,
    is_standalone_window: bool,
    tabs: Vec<SessionTab>,
    active_tab: ActiveTab,
    quick_connect: Option<(Entity<QuickConnectModal>, Subscription)>,
}

impl Focusable for Workspace {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Workspace {
    pub fn new_main(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = LocalAppConfig::load();
        let theme = Theme::by_id(&config.theme_id);
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        Self {
            focus_handle,
            config,
            theme,
            is_standalone_window: false,
            tabs: Vec::new(),
            active_tab: ActiveTab::Home,
            quick_connect: None,
        }
    }

    pub fn new_standalone(
        initial_conn: ConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = LocalAppConfig::load();
        let theme = Theme::by_id(&config.theme_id);
        let focus_handle = cx.focus_handle();

        let mut ws = Self {
            focus_handle,
            config,
            theme,
            is_standalone_window: true,
            tabs: Vec::new(),
            active_tab: ActiveTab::Home,
            quick_connect: None,
        };
        ws.open_session_tab(initial_conn, window, cx);
        ws
    }

    fn open_quick_connect(
        &mut self,
        prefill_host: Option<&str>,
        prefill_port: Option<u16>,
        prefill_user: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let theme = self.theme.clone();
        let modal = cx.new(|cx| {
            QuickConnectModal::new(prefill_host, prefill_port, prefill_user, theme, window, cx)
        });
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _modal, event: &QuickConnectEvent, window, cx| match event {
                QuickConnectEvent::Connect {
                    config,
                    open_in_new_window,
                } => {
                    this.quick_connect = None;
                    this.config.record_recent(
                        &config.host,
                        config.port,
                        config.username.as_deref(),
                    );
                    let _ = this.config.save();

                    if *open_in_new_window {
                        crate::open_session_window(cx, config.clone());
                    } else {
                        this.open_session_tab(config.clone(), window, cx);
                    }
                    cx.notify();
                }
                QuickConnectEvent::Cancel => {
                    this.quick_connect = None;
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
            },
        );
        self.quick_connect = Some((modal, sub));
        cx.notify();
    }

    fn open_session_tab(
        &mut self,
        conn: ConnectionConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = Uuid::new_v4();
        let initial_title = conn.host.clone();
        let scaling = self.config.default_scaling;
        let sync_clipboard = self.config.sync_clipboard;
        let win_map = self.config.windows_modifier_map;
        let standalone = self.is_standalone_window;
        let theme = self.theme.clone();

        let view = cx.new(|cx| {
            ScreenView::new(
                conn,
                scaling,
                sync_clipboard,
                win_map,
                standalone,
                theme,
                window,
                cx,
            )
        });

        let sub = cx.subscribe_in(
            &view,
            window,
            move |this, _view, event: &ScreenViewEvent, window, cx| match event {
                ScreenViewEvent::TitleChanged(new_title) => {
                    if let Some(tab) = this.tabs.iter_mut().find(|t| t.id == id) {
                        tab.title = new_title.clone();
                    }
                    cx.notify();
                }
                ScreenViewEvent::PopOutRequested => {
                    this.pop_out_tab(id, window, cx);
                }
                ScreenViewEvent::CloseRequested => {
                    this.close_tab_by_id(id, window, cx);
                }
            },
        );

        self.tabs.push(SessionTab {
            id,
            title: initial_title,
            view,
            _sub: sub,
        });
        self.active_tab = ActiveTab::Session(id);
        cx.notify();
    }

    fn pop_out_tab(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pos) = self.tabs.iter().position(|t| t.id == id) {
            let tab = self.tabs.remove(pos);
            let cfg = tab.view.update(cx, |v, cx| {
                let cfg = v.connection_config();
                v.release_gpu_textures(window);
                v.disconnect(cx);
                cfg
            });
            if self.active_tab == ActiveTab::Session(id) {
                self.active_tab = self
                    .tabs
                    .get(pos.saturating_sub(1))
                    .map(|t| ActiveTab::Session(t.id))
                    .unwrap_or(ActiveTab::Home);
            }
            crate::open_session_window(cx, cfg);
            cx.notify();
        }
    }

    fn close_tab_by_id(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pos) = self.tabs.iter().position(|t| t.id == id) {
            let tab = self.tabs.remove(pos);
            tab.view.update(cx, |v, cx| {
                v.release_gpu_textures(window);
                v.disconnect(cx);
            });
            if self.is_standalone_window && self.tabs.is_empty() {
                window.remove_window();
                return;
            }
            if self.active_tab == ActiveTab::Session(id) {
                self.active_tab = self
                    .tabs
                    .get(pos.saturating_sub(1))
                    .map(|t| ActiveTab::Session(t.id))
                    .unwrap_or(ActiveTab::Home);
                self.focus_active_view(window, cx);
            }
            cx.notify();
        }
    }

    fn active_session_view(&self) -> Option<Entity<ScreenView>> {
        match self.active_tab {
            ActiveTab::Home => None,
            ActiveTab::Session(id) => self.tabs.iter().find(|t| t.id == id).map(|t| t.view.clone()),
        }
    }

    fn focus_active_view(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(view) = self.active_session_view() {
            view.update(cx, |v, cx| {
                v.mark_all_dirty();
                v.focus_handle(cx).focus(window, cx);
            });
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    fn switch_to_tab(&mut self, target: ActiveTab, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab = target;
        self.focus_active_view(window, cx);
        cx.notify();
    }

    fn cycle_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.tabs.is_empty() {
            return;
        }
        let mut order = Vec::with_capacity(self.tabs.len() + 1);
        if !self.is_standalone_window {
            order.push(ActiveTab::Home);
        }
        order.extend(self.tabs.iter().map(|t| ActiveTab::Session(t.id)));
        let cur = order.iter().position(|&t| t == self.active_tab).unwrap_or(0);
        let next = if forward {
            (cur + 1) % order.len()
        } else {
            (cur + order.len() - 1) % order.len()
        };
        self.switch_to_tab(order[next], window, cx);
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let next_id = if self.theme.is_dark {
            "daylight"
        } else {
            "slate"
        };
        self.theme = Theme::by_id(next_id);
        self.config.theme_id = next_id.to_string();
        let _ = self.config.save();
        for tab in &self.tabs {
            let t = self.theme.clone();
            tab.view.update(cx, |v, cx| v.set_theme(t, cx));
        }
        cx.notify();
    }

    fn render_titlebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let mac_inset = if cfg!(target_os = "macos") {
            px(76.0)
        } else {
            px(12.0)
        };

        let home_active = self.active_tab == ActiveTab::Home;

        div()
            .id("titlebar")
            .w_full()
            .h(px(theme.titlebar_height))
            .pl(mac_inset)
            .pr(px(12.0))
            .bg(theme.chrome_bg)
            .border_b_1()
            .border_color(theme.border_subtle)
            .flex()
            .items_center()
            .gap(px(6.0))
            .on_mouse_down(MouseButton::Left, |_, window, _| {
                window.start_window_move();
            })
            // Home pill tab (main workspace only)
            .when(!self.is_standalone_window, |el| {
                el.child(
                    div()
                        .id("tab-home")
                        .px(px(11.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(if home_active {
                            theme.tab_active_bg
                        } else {
                            gpui::transparent_black()
                        })
                        .border_1()
                        .border_color(if home_active {
                            theme.border
                        } else {
                            gpui::transparent_black()
                        })
                        .text_size(px(12.0))
                        .text_color(if home_active {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.tab_hover_bg).text_color(theme.text_primary))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.switch_to_tab(ActiveTab::Home, window, cx);
                        }))
                        .child("Blick"),
                )
            })
            // Open Mac session tabs
            .children(self.tabs.iter().map(|tab| {
                let id = tab.id;
                let active = self.active_tab == ActiveTab::Session(id);
                let dot_color = match tab.view.read(cx).connection_state() {
                    ConnectionState::Connected => theme.status_connected,
                    ConnectionState::Connecting(_) => theme.status_connecting,
                    ConnectionState::Error(_) => theme.status_error,
                    ConnectionState::Disconnected => theme.text_muted,
                };
                div()
                    .id(("session-tab", id.as_u128() as u64))
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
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
                    .items_center()
                    .gap(px(7.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.tab_hover_bg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_to_tab(ActiveTab::Session(id), window, cx);
                    }))
                    .child(div().w(px(6.0)).h(px(6.0)).rounded_full().bg(dot_color))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(if active {
                                theme.text_primary
                            } else {
                                theme.text_secondary
                            })
                            .child(SharedString::from(tab.title.clone())),
                    )
                    .child(
                        div()
                            .id(("close-tab", id.as_u128() as u64))
                            .px(px(4.0))
                            .rounded(px(4.0))
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.card_hover_bg).text_color(theme.text_primary))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab_by_id(id, window, cx);
                            }))
                            .child("×"),
                    )
            }))
            // Flexible drag spacer
            .child(div().flex_1())
            // Right-side titlebar actions
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .id("titlebar-theme")
                            .px(px(8.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .text_size(px(11.0))
                            .text_color(theme.text_secondary)
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.tab_hover_bg).text_color(theme.text_primary))
                            .on_click(cx.listener(|this, _, _, cx| this.toggle_theme(cx)))
                            .child(if theme.is_dark { "Light" } else { "Dark" }),
                    )
                    .child(
                        div()
                            .id("titlebar-connect")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(theme.accent)
                            .text_size(px(12.0))
                            .text_color(theme.accent_fg)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_quick_connect(None, None, None, window, cx);
                            }))
                            .child("+ Connect"),
                    ),
            )
    }

    fn render_home(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let recents: Vec<RecentHost> = self.config.recent_hosts.clone();
        let shortcut = if cfg!(target_os = "macos") {
            "⌘K"
        } else {
            "Ctrl+K"
        };

        div()
            .id("home-dashboard")
            .size_full()
            .bg(theme.surface_bg)
            .p(px(32.0))
            .flex()
            .flex_col()
            .items_center()
            .child(
                div()
                    .w_full()
                    .max_w(px(820.0))
                    .flex()
                    .flex_col()
                    .gap(px(24.0))
                    // Hero Header
                    .child(
                        div()
                            .p(px(24.0))
                            .rounded(px(14.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(16.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(22.0))
                                            .text_color(theme.text_primary)
                                            .child("Blick"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(13.0))
                                            .text_color(theme.text_secondary)
                                            .child(
                                                "Native Apple Remote Desktop & Screen Sharing client for LAN and VPN.",
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .id("home-quick-connect")
                                    .px(px(16.0))
                                    .py(px(10.0))
                                    .rounded(px(8.0))
                                    .bg(theme.accent)
                                    .text_size(px(13.0))
                                    .text_color(theme.accent_fg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.open_quick_connect(None, None, None, window, cx);
                                    }))
                                    .child(SharedString::from(format!(
                                        "Connect to Mac ({shortcut})"
                                    ))),
                            ),
                    )
                    // Recent Macs
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child("RECENT MACS"),
                            )
                            .child(if recents.is_empty() {
                                div()
                                    .p(px(20.0))
                                    .rounded(px(10.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .text_size(px(13.0))
                                    .text_color(theme.text_muted)
                                    .child(
                                        "No recent connections yet. Click Connect to Mac and enter a .local hostname or VPN IP (port 5900).",
                                    )
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.0))
                                    .children(recents.into_iter().map(|r| {
                                        let host_c = r.host.clone();
                                        let port_c = r.port;
                                        let user_c = r.username.clone();
                                        let subtitle = match &r.username {
                                            Some(u) => format!("{u}@{}:{}", r.host, r.port),
                                            None => format!("{}:{}", r.host, r.port),
                                        };
                                        div()
                                            .id(("recent-mac", r.id.as_u128() as u64))
                                            .w(px(260.0))
                                            .p(px(14.0))
                                            .rounded(px(10.0))
                                            .bg(theme.card_bg)
                                            .border_1()
                                            .border_color(theme.border_subtle)
                                            .flex()
                                            .flex_col()
                                            .gap(px(4.0))
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(theme.card_hover_bg)
                                                    .border_color(theme.border)
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_quick_connect(
                                                    Some(&host_c),
                                                    Some(port_c),
                                                    user_c.as_deref(),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(
                                                div()
                                                    .text_size(px(14.0))
                                                    .text_color(theme.text_primary)
                                                    .child(SharedString::from(r.name)),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(theme.text_muted)
                                                    .child(SharedString::from(subtitle)),
                                            )
                                    }))
                                    .into_any_element()
                            }),
                    )
                    // Helpful ARD setup tip
                    .child(
                        div()
                            .p(px(16.0))
                            .rounded(px(10.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_secondary)
                                    .child("Tip: Connecting to a Mac"),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child(
                                        "Enable System Settings -> General -> Sharing -> Screen Sharing (or Remote Management) on the target Mac, then sign in with your macOS username and password via ARD Diffie-Hellman (Type 30). Press Ctrl+Option+G inside a session to toggle Keyboard Capture.",
                                    ),
                            ),
                    ),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_session = self.active_session_view();
        let quick_connect_modal = self.quick_connect.as_ref().map(|(m, _)| m.clone());

        div()
            .id("workspace-root")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(self.theme.surface_bg)
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &QuickConnect, window, cx| {
                this.open_quick_connect(None, None, None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| {
                if let ActiveTab::Session(id) = this.active_tab {
                    this.close_tab_by_id(id, window, cx);
                } else {
                    window.remove_window();
                }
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
            .on_action(cx.listener(|this, _: &ToggleTheme, _, cx| {
                this.toggle_theme(cx);
            }))
            .child(self.render_titlebar(cx))
            .child(div().flex_1().w_full().overflow_hidden().child(
                if let Some(session_view) = active_session {
                    session_view.into_any_element()
                } else {
                    self.render_home(cx).into_any_element()
                },
            ))
            .when_some(quick_connect_modal, |el, modal| el.child(modal))
    }
}
