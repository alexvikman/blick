//! Modal editor for adding and editing saved Mac host profiles in the encrypted vault.

use blick_vault::{DisplayMode, HostIcon, MacHost};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, MouseButton, MouseDownEvent,
    SharedString, Window, div, prelude::*, px,
};
use uuid::Uuid;

use crate::icons::{host_icon_path, render_icon};
use crate::text_input::TextField;
use crate::theme::Theme;

/// Events emitted by [`HostEditorModal`].
#[derive(Debug, Clone)]
pub enum HostEditorEvent {
    Save(Box<MacHost>),
    Delete(Uuid),
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Field {
    Name,
    Hostname,
    Port,
    VpnHostname,
    Username,
    Password,
    MacAddress,
    SshHost,
    SshUser,
}

const BASIC_FIELDS: &[Field] = &[
    Field::Name,
    Field::Hostname,
    Field::Port,
    Field::Username,
    Field::Password,
];

const ALL_FIELDS: &[Field] = &[
    Field::Name,
    Field::Hostname,
    Field::Port,
    Field::Username,
    Field::Password,
    Field::VpnHostname,
    Field::MacAddress,
    Field::SshHost,
    Field::SshUser,
];

pub struct HostEditorModal {
    theme: Theme,
    focus_handle: FocusHandle,
    existing_id: Option<Uuid>,
    name: TextField,
    icon: HostIcon,
    hostname: TextField,
    vpn_hostname: TextField,
    port: TextField,
    username: TextField,
    password: TextField,
    mac_address: TextField,
    use_ssh_tunnel: bool,
    ssh_host: TextField,
    ssh_user: TextField,
    pinned_observe: bool,
    ask_for_permission: bool,
    rsa_host_fingerprint: Option<String>,
    display_mode: Option<DisplayMode>,
    advanced_open: bool,
    active: Field,
    error: Option<String>,
}

impl EventEmitter<HostEditorEvent> for HostEditorModal {}

impl Focusable for HostEditorModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl HostEditorModal {
    pub fn new(
        existing: Option<MacHost>,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let is_edit = existing.is_some();
        let host = existing.unwrap_or_else(|| MacHost::new("", "", 5900, None));
        let has_advanced = host.vpn_hostname.as_deref().is_some_and(|s| !s.is_empty())
            || host.mac_address.as_deref().is_some_and(|s| !s.is_empty())
            || host.use_ssh_tunnel
            || host.pinned_observe
            || host.ask_for_permission;
        let icon = host.resolved_icon();

        Self {
            theme,
            focus_handle,
            existing_id: if is_edit { Some(host.id) } else { None },
            name: TextField::with_text(host.name.clone(), false),
            icon,
            hostname: TextField::with_text(host.hostname.clone(), false),
            vpn_hostname: TextField::with_text(
                host.vpn_hostname.clone().unwrap_or_default(),
                false,
            ),
            port: TextField::with_text(host.port.to_string(), false),
            username: TextField::with_text(host.username.clone().unwrap_or_default(), false),
            password: TextField::with_text(host.password.clone().unwrap_or_default(), true),
            mac_address: TextField::with_text(host.mac_address.clone().unwrap_or_default(), false),
            use_ssh_tunnel: host.use_ssh_tunnel,
            ssh_host: TextField::with_text(host.ssh_host.clone().unwrap_or_default(), false),
            ssh_user: TextField::with_text(host.ssh_username.clone().unwrap_or_default(), false),
            pinned_observe: host.pinned_observe,
            ask_for_permission: host.ask_for_permission,
            rsa_host_fingerprint: host.rsa_host_fingerprint.clone(),
            display_mode: host.display_mode.or_else(|| {
                host.high_performance
                    .then_some(DisplayMode::VirtualHighPerformance)
            }),
            advanced_open: is_edit && has_advanced,
            active: if host.name.is_empty() {
                Field::Name
            } else {
                Field::Username
            },
            error: None,
        }
    }

    fn active_mut(&mut self) -> &mut TextField {
        match self.active {
            Field::Name => &mut self.name,
            Field::Hostname => &mut self.hostname,
            Field::VpnHostname => &mut self.vpn_hostname,
            Field::Port => &mut self.port,
            Field::Username => &mut self.username,
            Field::Password => &mut self.password,
            Field::MacAddress => &mut self.mac_address,
            Field::SshHost => &mut self.ssh_host,
            Field::SshUser => &mut self.ssh_user,
        }
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        let hostname_raw = self.hostname.text();
        let hostname = hostname_raw.trim();
        if hostname.is_empty() {
            self.error = Some("Enter a primary LAN hostname or IP address.".to_string());
            self.active = Field::Hostname;
            cx.notify();
            return;
        }
        let port = match self.port.text().trim().parse::<u16>() {
            Ok(p) if p > 0 => p,
            _ => {
                self.error = Some("Port must be between 1 and 65535.".to_string());
                self.active = Field::Port;
                cx.notify();
                return;
            }
        };
        let name_raw = self.name.text();
        let name = {
            let n = name_raw.trim();
            if n.is_empty() { hostname } else { n }
        };
        let mac_raw = self.mac_address.text();
        let mac_trimmed = mac_raw.trim();
        if !mac_trimmed.is_empty() && blick_net::parse_mac_address(mac_trimmed).is_err() {
            self.error =
                Some("MAC address must be 6 hex pairs (e.g. aa:bb:cc:dd:ee:ff).".to_string());
            self.advanced_open = true;
            self.active = Field::MacAddress;
            cx.notify();
            return;
        }

        let opt = |s: &str| {
            let t = s.trim();
            if t.is_empty() {
                None
            } else {
                Some(t.to_string())
            }
        };

        let mut host = MacHost::new(name, hostname, port, opt(&self.username.text()));
        if let Some(id) = self.existing_id {
            host.id = id;
        }
        host.icon = Some(self.icon);
        host.vpn_hostname = opt(&self.vpn_hostname.text());
        let password_val = self.password.text();
        host.password = if password_val.is_empty() {
            None
        } else {
            Some(password_val)
        };
        host.mac_address = opt(mac_trimmed);
        host.use_ssh_tunnel = self.use_ssh_tunnel;
        host.ssh_host = opt(&self.ssh_host.text());
        host.ssh_username = opt(&self.ssh_user.text());
        host.pinned_observe = self.pinned_observe;
        host.ask_for_permission = self.ask_for_permission;
        host.rsa_host_fingerprint = self.rsa_host_fingerprint.clone();
        host.display_mode = self.display_mode;
        host.high_performance = self
            .display_mode
            .is_some_and(DisplayMode::is_virtual_hp);

        cx.emit(HostEditorEvent::Save(Box::new(host)));
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => {
                cx.emit(HostEditorEvent::Cancel);
                cx.stop_propagation();
            }
            "tab" => {
                let fields = if self.advanced_open {
                    ALL_FIELDS
                } else {
                    BASIC_FIELDS
                };
                let cur = fields.iter().position(|&f| f == self.active).unwrap_or(0);
                let next = if event.keystroke.modifiers.shift {
                    (cur + fields.len() - 1) % fields.len()
                } else {
                    (cur + 1) % fields.len()
                };
                self.active = fields[next];
                cx.notify();
                cx.stop_propagation();
            }
            "enter" | "return" => {
                self.submit(cx);
                cx.stop_propagation();
            }
            _ => {
                if self.active_mut().handle_key_down(event, cx) {
                    self.error = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }
    }
}

impl Render for HostEditorModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let is_edit = self.existing_id.is_some();
        let title = if is_edit {
            let name_raw = self.name.text();
            let n = name_raw.trim();
            if n.is_empty() {
                "Edit Mac".to_string()
            } else {
                format!("Edit {n}")
            }
        } else {
            "Add Mac".to_string()
        };

        div()
            .id("host-editor-backdrop")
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
                cx.listener(|_, _, _, cx| cx.emit(HostEditorEvent::Cancel)),
            )
            .child(
                div()
                    .id("host-editor-card")
                    .w(px(530.0))
                    .max_h(px(660.0))
                    .overflow_hidden()
                    .p(px(22.0))
                    .rounded(px(15.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap(px(14.0))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // Header
                    .child(
                        div()
                            .flex()
                            .items_start()
                            .justify_between()
                            .gap(px(12.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(2.0))
                                    .child(
                                        div()
                                            .text_size(px(16.0))
                                            .text_color(theme.text_primary)
                                            .child(SharedString::from(title)),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child(if is_edit {
                                                "Update connection details, credentials, or security pin."
                                            } else {
                                                "Save this Mac to your encrypted vault so you can connect anytime."
                                            }),
                                    ),
                            )
                            .child(
                                div()
                                    .id("he-close-x")
                                    .w(px(26.0))
                                    .h(px(26.0))
                                    .rounded(px(7.0))
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_secondary)
                                    .cursor_pointer()
                                    .hover(|s| {
                                        s.bg(theme.tab_hover_bg).text_color(theme.text_primary)
                                    })
                                    .on_click(cx.listener(|_, _, _, cx| {
                                        cx.emit(HostEditorEvent::Cancel);
                                    }))
                                    .child("✕"),
                            ),
                    )
                    // Scrollable form body so the Save/Cancel footer always stays visible
                    .child(
                        div()
                            .id("he-scroll-body")
                            .flex_1()
                            .min_h_0()
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(13.0))
                            // Name + Hardware Icon picker
                            .child(labeled_field(
                                "he-name",
                                "Name",
                                self.name.render(
                                    "e.g. Mac mini M4",
                                    self.active == Field::Name,
                                    theme,
                                ),
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.active = Field::Name;
                                    cx.notify();
                                }),
                            ))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_secondary)
                                            .child("Icon"),
                                    )
                                    .child(div().flex().gap(px(6.0)).children(
                                        HostIcon::ALL.into_iter().map(|icon| {
                                            let active = self.icon == icon;
                                            div()
                                                .id(("he-icon", icon as usize))
                                                .flex_1()
                                                .py(px(6.0))
                                                .px(px(8.0))
                                                .rounded(px(8.0))
                                                .bg(if active {
                                                    theme.accent_soft
                                                } else {
                                                    theme.input_bg
                                                })
                                                .border_1()
                                                .border_color(if active {
                                                    theme.accent
                                                } else {
                                                    theme.border
                                                })
                                                .flex()
                                                .items_center()
                                                .justify_center()
                                                .gap(px(6.0))
                                                .cursor_pointer()
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.icon = icon;
                                                    cx.notify();
                                                }))
                                                .child(render_icon(
                                                    host_icon_path(icon),
                                                    15.0,
                                                    if active {
                                                        theme.accent
                                                    } else {
                                                        theme.text_secondary
                                                    },
                                                ))
                                                .child(
                                                    div()
                                                        .text_size(px(11.5))
                                                        .text_color(if active {
                                                            theme.accent
                                                        } else {
                                                            theme.text_secondary
                                                        })
                                                        .child(icon.label()),
                                                )
                                        }),
                                    )),
                            )
                            // Hostname + Port
                            .child(
                                div()
                                    .flex()
                                    .gap(px(10.0))
                                    .child(labeled_field(
                                        "he-host",
                                        "Hostname or IP",
                                        self.hostname.render(
                                            "mac-mini.local or 172.16.12.154",
                                            self.active == Field::Hostname,
                                            theme,
                                        ),
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.active = Field::Hostname;
                                            cx.notify();
                                        }),
                                    ))
                                    .child(
                                        div().w(px(90.0)).child(labeled_field(
                                            "he-port",
                                            "Port",
                                            self.port.render(
                                                "5900",
                                                self.active == Field::Port,
                                                theme,
                                            ),
                                            theme,
                                            cx.listener(|this, _, _, cx| {
                                                this.active = Field::Port;
                                                cx.notify();
                                            }),
                                        )),
                                    ),
                            )
                            // Username + Password
                            .child(
                                div()
                                    .flex()
                                    .gap(px(10.0))
                                    .child(labeled_field(
                                        "he-user",
                                        "macOS Username",
                                        self.username.render(
                                            "alexander",
                                            self.active == Field::Username,
                                            theme,
                                        ),
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.active = Field::Username;
                                            cx.notify();
                                        }),
                                    ))
                                    .child(labeled_field(
                                        "he-pass",
                                        "Password",
                                        self.password.render(
                                            "Stored encrypted in vault",
                                            self.active == Field::Password,
                                            theme,
                                        ),
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.active = Field::Password;
                                            cx.notify();
                                        }),
                                    )),
                            )
                            // Display Mode segmented picker
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_secondary)
                                            .child("Display Mode"),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .p(px(2.0))
                                            .rounded(px(8.0))
                                            .bg(theme.chrome_bg)
                                            .border_1()
                                            .border_color(theme.border_subtle)
                                            .flex()
                                            .child(mode_seg_btn(
                                                "he-mode-default",
                                                "Use Default",
                                                self.display_mode.is_none(),
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.display_mode = None;
                                                    cx.notify();
                                                }),
                                            ))
                                            .child(mode_seg_btn(
                                                "he-mode-virtual",
                                                "Match Window",
                                                self.display_mode
                                                    == Some(DisplayMode::VirtualHighPerformance),
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.display_mode =
                                                        Some(DisplayMode::VirtualHighPerformance);
                                                    cx.notify();
                                                }),
                                            ))
                                            .child(mode_seg_btn(
                                                "he-mode-physical",
                                                "Mac's Screen",
                                                self.display_mode == Some(DisplayMode::Physical),
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.display_mode =
                                                        Some(DisplayMode::Physical);
                                                    cx.notify();
                                                }),
                                            )),
                                    ),
                            )
                            // Collapsible Advanced section
                            .child(
                                div()
                                    .pt(px(8.0))
                                    .border_t_1()
                                    .border_color(theme.border_subtle)
                                    .flex()
                                    .flex_col()
                                    .gap(px(10.0))
                                    .child(
                                        div()
                                            .id("he-advanced-toggle")
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.advanced_open = !this.advanced_open;
                                                cx.notify();
                                            }))
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .text_color(theme.text_secondary)
                                                    .child("Advanced (VPN, Wake-on-LAN, SSH Tunnel, Security)"),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(theme.text_muted)
                                                    .child(if self.advanced_open {
                                                        "▴"
                                                    } else {
                                                        "▾"
                                                    }),
                                            ),
                                    )
                                    .when(self.advanced_open, |adv| {
                                        adv.child(
                                            div()
                                                .flex()
                                                .flex_col()
                                                .gap(px(4.0))
                                                .child(labeled_field(
                                                    "he-vpn",
                                                    "Alternate / VPN Address (optional)",
                                                    self.vpn_hostname.render(
                                                        "e.g. Tailscale or office VPN IP",
                                                        self.active == Field::VpnHostname,
                                                        theme,
                                                    ),
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.active = Field::VpnHostname;
                                                        cx.notify();
                                                    }),
                                                ))
                                                .child(
                                                    div()
                                                        .text_size(px(10.5))
                                                        .text_color(theme.text_muted)
                                                        .child("Fallback address used by “Connect via VPN” when away from your local network."),
                                                ),
                                        )
                                        .child(labeled_field(
                                            "he-mac",
                                            "MAC Address (Wake-on-LAN)",
                                            self.mac_address.render(
                                                "aa:bb:cc:dd:ee:ff",
                                                self.active == Field::MacAddress,
                                                theme,
                                            ),
                                            theme,
                                            cx.listener(|this, _, _, cx| {
                                                this.active = Field::MacAddress;
                                                cx.notify();
                                            }),
                                        ))
                                        .child(
                                            div()
                                                .flex()
                                                .flex_wrap()
                                                .gap(px(7.0))
                                                .child(toggle_pill(
                                                    "he-observe-pin",
                                                    if self.pinned_observe {
                                                        "Pin to Observe: On"
                                                    } else {
                                                        "Pin to Observe: Off"
                                                    },
                                                    self.pinned_observe,
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.pinned_observe = !this.pinned_observe;
                                                        cx.notify();
                                                    }),
                                                ))
                                                .child(toggle_pill(
                                                    "he-ask-perm",
                                                    if self.ask_for_permission {
                                                        "Ask for Permission: On"
                                                    } else {
                                                        "Ask for Permission: Off"
                                                    },
                                                    self.ask_for_permission,
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.ask_for_permission =
                                                            !this.ask_for_permission;
                                                        cx.notify();
                                                    }),
                                                ))
                                                .child(toggle_pill(
                                                    "he-ssh-toggle",
                                                    if self.use_ssh_tunnel {
                                                        "SSH Tunnel: On"
                                                    } else {
                                                        "SSH Tunnel: Off"
                                                    },
                                                    self.use_ssh_tunnel,
                                                    theme,
                                                    cx.listener(|this, _, _, cx| {
                                                        this.use_ssh_tunnel = !this.use_ssh_tunnel;
                                                        cx.notify();
                                                    }),
                                                )),
                                        )
                                        .when(self.use_ssh_tunnel, |el| {
                                            el.child(
                                                div()
                                                    .flex()
                                                    .gap(px(10.0))
                                                    .child(labeled_field(
                                                        "he-ssh-host",
                                                        "SSH Tunnel Host",
                                                        self.ssh_host.render(
                                                            "bastion.example.com",
                                                            self.active == Field::SshHost,
                                                            theme,
                                                        ),
                                                        theme,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.active = Field::SshHost;
                                                            cx.notify();
                                                        }),
                                                    ))
                                                    .child(labeled_field(
                                                        "he-ssh-user",
                                                        "SSH User",
                                                        self.ssh_user.render(
                                                            "alexander",
                                                            self.active == Field::SshUser,
                                                            theme,
                                                        ),
                                                        theme,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.active = Field::SshUser;
                                                            cx.notify();
                                                        }),
                                                    )),
                                            )
                                        })
                                        .when_some(self.rsa_host_fingerprint.clone(), |el, fp| {
                                            let short_fp = blick_rfb::short_rsa_fingerprint(&fp);
                                            el.child(
                                                div()
                                                    .px(px(10.0))
                                                    .py(px(8.0))
                                                    .rounded(px(9.0))
                                                    .bg(theme.surface_bg)
                                                    .border_1()
                                                    .border_color(theme.border_subtle)
                                                    .flex()
                                                    .items_center()
                                                    .justify_between()
                                                    .gap(px(8.0))
                                                    .child(
                                                        div()
                                                            .flex()
                                                            .flex_col()
                                                            .gap(px(2.0))
                                                            .child(
                                                                div()
                                                                    .text_size(px(10.5))
                                                                    .text_color(theme.text_muted)
                                                                    .child("Pinned RSA Host Key"),
                                                            )
                                                            .child(
                                                                div()
                                                                    .text_size(px(11.5))
                                                                    .text_color(theme.text_primary)
                                                                    .child(SharedString::from(
                                                                        short_fp,
                                                                    )),
                                                            ),
                                                    )
                                                    .child(
                                                        div()
                                                            .id("he-reset-rsa-pin")
                                                            .px(px(9.0))
                                                            .py(px(4.0))
                                                            .rounded(px(7.0))
                                                            .bg(theme.card_bg)
                                                            .border_1()
                                                            .border_color(theme.border)
                                                            .text_size(px(11.0))
                                                            .text_color(theme.text_secondary)
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                |this, _, _, cx| {
                                                                    this.rsa_host_fingerprint =
                                                                        None;
                                                                    cx.notify();
                                                                },
                                                            ))
                                                            .child("Reset Pin"),
                                                    ),
                                            )
                                        })
                                    }),
                            ),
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
                    // Fixed Footer
                    .child(
                        div()
                            .flex_shrink_0()
                            .pt(px(10.0))
                            .border_t_1()
                            .border_color(theme.border_subtle)
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(div().when_some(self.existing_id, |el, id| {
                                el.child(
                                    div()
                                        .id("he-delete")
                                        .px(px(12.0))
                                        .py(px(6.0))
                                        .rounded(px(8.0))
                                        .bg(theme.danger_soft)
                                        .border_1()
                                        .border_color(theme.status_error)
                                        .text_size(px(12.0))
                                        .text_color(theme.status_error)
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(HostEditorEvent::Delete(id));
                                        }))
                                        .child("Delete Mac"),
                                )
                            }))
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("he-cancel")
                                            .px(px(13.0))
                                            .py(px(6.0))
                                            .rounded(px(8.0))
                                            .bg(theme.tab_hover_bg)
                                            .text_size(px(12.5))
                                            .text_color(theme.text_secondary)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(HostEditorEvent::Cancel);
                                            }))
                                            .child("Cancel"),
                                    )
                                    .child(
                                        div()
                                            .id("he-save")
                                            .px(px(15.0))
                                            .py(px(6.0))
                                            .rounded(px(8.0))
                                            .bg(theme.accent)
                                            .text_size(px(12.5))
                                            .text_color(theme.accent_fg)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.submit(cx);
                                            }))
                                            .child(if is_edit {
                                                "Save Changes"
                                            } else {
                                                "Save Mac"
                                            }),
                                    ),
                            ),
                    ),
            )
    }
}

fn labeled_field<E, F>(
    id: &'static str,
    label: &'static str,
    input: E,
    theme: &Theme,
    on_mouse_down: F,
) -> impl IntoElement
where
    E: IntoElement,
    F: Fn(&MouseDownEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .on_mouse_down(MouseButton::Left, on_mouse_down)
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.text_secondary)
                .child(label),
        )
        .child(input)
}

fn mode_seg_btn<F>(
    id: &'static str,
    label: &'static str,
    active: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .flex_1()
        .py(px(5.0))
        .rounded(px(6.0))
        .bg(if active {
            theme.card_bg
        } else {
            gpui::transparent_black()
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(11.5))
        .text_color(if active {
            theme.text_primary
        } else {
            theme.text_secondary
        })
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
}

fn toggle_pill<F>(
    id: &'static str,
    label: &'static str,
    active: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .px(px(10.0))
        .py(px(5.0))
        .rounded(px(7.0))
        .bg(if active {
            theme.accent_soft
        } else {
            theme.input_bg
        })
        .border_1()
        .border_color(if active { theme.accent } else { theme.border })
        .text_size(px(11.5))
        .text_color(if active {
            theme.accent
        } else {
            theme.text_secondary
        })
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
}
