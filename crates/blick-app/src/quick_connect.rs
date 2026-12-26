//! Keyboard-first Quick Connect modal for Apple Remote Desktop / macOS Screen Sharing.

use blick_rfb::{ConnectionConfig, QualityProfile};
use blick_vault::DisplayMode;
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, MouseButton, SharedString,
    Window, div, prelude::*, px,
};

use crate::text_input::TextField;
use crate::theme::Theme;

/// Events emitted by [`QuickConnectModal`].
#[derive(Debug, Clone)]
pub enum QuickConnectEvent {
    Connect {
        config: ConnectionConfig,
        open_in_new_window: bool,
    },
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    Host,
    Port,
    Username,
    Password,
}

impl ActiveField {
    fn next(self) -> Self {
        match self {
            Self::Host => Self::Port,
            Self::Port => Self::Username,
            Self::Username => Self::Password,
            Self::Password => Self::Host,
        }
    }

    fn prev(self) -> Self {
        match self {
            Self::Host => Self::Password,
            Self::Port => Self::Host,
            Self::Username => Self::Port,
            Self::Password => Self::Username,
        }
    }
}

/// Modal dialog for connecting to a Mac over LAN or VPN.
pub struct QuickConnectModal {
    theme: Theme,
    focus_handle: FocusHandle,
    host: TextField,
    port: TextField,
    username: TextField,
    password: TextField,
    active_field: ActiveField,
    quality: QualityProfile,
    display_mode: DisplayMode,
    observe_only: bool,
    ask_for_permission: bool,
    open_in_new_window: bool,
    error: Option<String>,
}

impl EventEmitter<QuickConnectEvent> for QuickConnectModal {}

impl Focusable for QuickConnectModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl QuickConnectModal {
    pub fn new(
        prefill_host: Option<&str>,
        prefill_port: Option<u16>,
        prefill_user: Option<&str>,
        default_display_mode: DisplayMode,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let host_text = prefill_host.unwrap_or_default().to_string();
        let port_text = prefill_port.unwrap_or(5900).to_string();
        let user_text = prefill_user.unwrap_or_default().to_string();
        let initial_focus = if host_text.is_empty() {
            ActiveField::Host
        } else if user_text.is_empty() {
            ActiveField::Username
        } else {
            ActiveField::Password
        };

        Self {
            theme,
            focus_handle,
            host: TextField::with_text(host_text, false),
            port: TextField::with_text(port_text, false),
            username: TextField::with_text(user_text, false),
            password: TextField::new(true),
            active_field: initial_focus,
            quality: QualityProfile::Auto,
            display_mode: default_display_mode,
            observe_only: false,
            ask_for_permission: false,
            open_in_new_window: false,
            error: None,
        }
    }

    fn active_field_mut(&mut self) -> &mut TextField {
        match self.active_field {
            ActiveField::Host => &mut self.host,
            ActiveField::Port => &mut self.port,
            ActiveField::Username => &mut self.username,
            ActiveField::Password => &mut self.password,
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let host_text = self.host.text();
        let raw_host = host_text.trim();
        if raw_host.is_empty() {
            self.error = Some("Enter a Mac hostname, .local name, or VPN IP address.".to_string());
            self.active_field = ActiveField::Host;
            cx.notify();
            return;
        }

        // Allow `host:port` shorthand directly in the Host field as well.
        let (host, parsed_port) = if let Some((h, p)) = raw_host.rsplit_once(':')
            && !h.contains(':')
            && let Ok(port_num) = p.parse::<u16>()
        {
            (h.to_string(), Some(port_num))
        } else {
            (raw_host.to_string(), None)
        };

        let port = match parsed_port {
            Some(p) => p,
            None => match self.port.text().trim().parse::<u16>() {
                Ok(p) if p > 0 => p,
                _ => {
                    self.error = Some("Port must be a valid number between 1 and 65535.".to_string());
                    self.active_field = ActiveField::Port;
                    cx.notify();
                    return;
                }
            },
        };

        let username = {
            let user_text = self.username.text();
            let u = user_text.trim();
            if u.is_empty() {
                None
            } else {
                Some(u.to_string())
            }
        };
        let password = {
            let p = self.password.text();
            if p.is_empty() { None } else { Some(p) }
        };

        let mut config = ConnectionConfig::new(host, port, username.clone(), password);
        config.quality = self.quality;
        config.virtual_display = self.display_mode.is_virtual_hp();
        config.high_performance = self.display_mode.is_virtual_hp();
        config.observe_only = self.observe_only;
        config.ask_for_permission = self.ask_for_permission;
        if self.ask_for_permission {
            config.requester_name = username;
        }

        self.error = None;
        cx.emit(QuickConnectEvent::Connect {
            config,
            open_in_new_window: self.open_in_new_window,
        });
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        let mods = event.keystroke.modifiers;

        match key {
            "escape" => {
                cx.emit(QuickConnectEvent::Cancel);
                cx.stop_propagation();
            }
            "tab" => {
                self.active_field = if mods.shift {
                    self.active_field.prev()
                } else {
                    self.active_field.next()
                };
                cx.notify();
                cx.stop_propagation();
            }
            "enter" | "return" => {
                self.submit(cx);
                cx.stop_propagation();
            }
            _ => {
                if self.active_field_mut().handle_key_down(event, cx) {
                    self.error = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }
    }
}

impl Render for QuickConnectModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let active = self.active_field;

        div()
            .id("quick-connect-backdrop")
            .absolute()
            .inset_0()
            .bg(theme.overlay_backdrop)
            .flex()
            .items_center()
            .justify_center()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|_, _, _, cx| cx.emit(QuickConnectEvent::Cancel)),
            )
            .child(
                div()
                    .id("quick-connect-card")
                    .w(px(460.0))
                    .p(px(22.0))
                    .rounded(px(14.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(16.0))
                                            .text_color(theme.text_primary)
                                            .child("Connect to Mac"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_muted)
                                            .child("Apple Remote Desktop (RSA-SRP / SRP / DH / Ask Permission) & VNC"),
                                    ),
                            )
                            .child(
                                div()
                                    .id("qc-close-x")
                                    .px(px(8.0))
                                    .py(px(4.0))
                                    .rounded(px(6.0))
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .cursor_pointer()
                                    .hover(|s| s.bg(theme.tab_hover_bg).text_color(theme.text_primary))
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(QuickConnectEvent::Cancel);
                                    }))
                                    .child("Esc"),
                            ),
                    )
                    // Host + Port row
                    .child(
                        div()
                            .flex()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .id("qc-field-host")
                                    .flex_1()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.active_field = ActiveField::Host;
                                            cx.notify();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_secondary)
                                            .child("Host / IP / .local"),
                                    )
                                    .child(self.host.render(
                                        "mac-studio.local or 100.64.x.x",
                                        active == ActiveField::Host,
                                        theme,
                                    )),
                            )
                            .child(
                                div()
                                    .id("qc-field-port")
                                    .w(px(90.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.active_field = ActiveField::Port;
                                            cx.notify();
                                        }),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_secondary)
                                            .child("Port"),
                                    )
                                    .child(self.port.render(
                                        "5900",
                                        active == ActiveField::Port,
                                        theme,
                                    )),
                            ),
                    )
                    // Username + Password
                    .child(
                        div()
                            .id("qc-field-user")
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.active_field = ActiveField::Username;
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_secondary)
                                    .child(if self.ask_for_permission {
                                        "Your Display Name (optional, shown on remote Mac)"
                                    } else {
                                        "macOS Username (leave blank for legacy VNC password)"
                                    }),
                            )
                            .child(self.username.render(
                                if self.ask_for_permission {
                                    "e.g. Alexander (optional)"
                                } else {
                                    "e.g. alex"
                                },
                                active == ActiveField::Username,
                                theme,
                            )),
                    )
                    .when(!self.ask_for_permission, |el| {
                        el.child(
                            div()
                                .id("qc-field-pass")
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.active_field = ActiveField::Password;
                                        cx.notify();
                                    }),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.text_secondary)
                                        .child("Password"),
                                )
                                .child(self.password.render(
                                    "macOS account or VNC password",
                                    active == ActiveField::Password,
                                    theme,
                                )),
                        )
                    })
                    // Options row
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .flex_wrap()
                            .child(option_chip(
                                "qc-opt-quality",
                                format!("Quality: {}", self.quality.label()),
                                false,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.quality = this.quality.next();
                                    cx.notify();
                                }),
                            ))
                            .child(option_chip(
                                "qc-opt-hp",
                                format!("Display: {}", self.display_mode.label()),
                                self.display_mode.is_virtual_hp(),
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.display_mode = match this.display_mode {
                                        DisplayMode::Physical => {
                                            DisplayMode::VirtualHighPerformance
                                        }
                                        DisplayMode::VirtualHighPerformance => {
                                            DisplayMode::Physical
                                        }
                                    };
                                    cx.notify();
                                }),
                            ))
                            .child(option_chip(
                                "qc-opt-observe",
                                if self.observe_only {
                                    "Mode: Observe Only".to_string()
                                } else {
                                    "Mode: Full Control".to_string()
                                },
                                self.observe_only,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.observe_only = !this.observe_only;
                                    cx.notify();
                                }),
                            ))
                            .child(option_chip(
                                "qc-opt-ask",
                                if self.ask_for_permission {
                                    "Auth: Ask Permission".to_string()
                                } else {
                                    "Auth: Password".to_string()
                                },
                                self.ask_for_permission,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.ask_for_permission = !this.ask_for_permission;
                                    if this.ask_for_permission
                                        && this.active_field == ActiveField::Password
                                    {
                                        this.active_field = ActiveField::Username;
                                    }
                                    cx.notify();
                                }),
                            ))
                            .child(option_chip(
                                "qc-opt-window",
                                if self.open_in_new_window {
                                    "Open in: New Window".to_string()
                                } else {
                                    "Open in: Tab".to_string()
                                },
                                self.open_in_new_window,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.open_in_new_window = !this.open_in_new_window;
                                    cx.notify();
                                }),
                            )),
                    )
                    .when_some(self.error.clone(), |el, err| {
                        el.child(
                            div()
                                .w_full()
                                .min_w_0()
                                .p(px(10.0))
                                .rounded(px(8.0))
                                .bg(theme.danger_soft)
                                .border_1()
                                .border_color(theme.status_error)
                                .text_size(px(12.0))
                                .line_height(px(17.0))
                                .text_color(theme.status_error)
                                .child(SharedString::from(err)),
                        )
                    })
                    // Footer buttons
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_end()
                            .gap(px(8.0))
                            .pt(px(4.0))
                            .child(
                                div()
                                    .id("qc-cancel")
                                    .px(px(14.0))
                                    .py(px(7.0))
                                    .rounded(px(7.0))
                                    .bg(theme.tab_hover_bg)
                                    .text_size(px(13.0))
                                    .text_color(theme.text_secondary)
                                    .cursor_pointer()
                                    .hover(|s| s.text_color(theme.text_primary))
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(QuickConnectEvent::Cancel);
                                    }))
                                    .child("Cancel"),
                            )
                            .child(
                                div()
                                    .id("qc-submit")
                                    .px(px(16.0))
                                    .py(px(7.0))
                                    .rounded(px(7.0))
                                    .bg(theme.accent)
                                    .text_size(px(13.0))
                                    .text_color(theme.accent_fg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.submit(cx);
                                    }))
                                    .child("Connect"),
                            ),
                    ),
            )
    }
}

fn option_chip<F>(
    id: &'static str,
    label: String,
    active: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .px(px(9.0))
        .py(px(4.0))
        .rounded(px(6.0))
        .bg(if active {
            theme.accent_soft
        } else {
            theme.input_bg
        })
        .border_1()
        .border_color(if active {
            theme.accent
        } else {
            theme.border_subtle
        })
        .text_size(px(11.0))
        .text_color(if active {
            theme.accent
        } else {
            theme.text_secondary
        })
        .cursor_pointer()
        .hover(|s| s.border_color(theme.border).text_color(theme.text_primary))
        .on_click(on_click)
        .child(SharedString::from(label))
}
