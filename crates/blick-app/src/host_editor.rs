//! Modal editor for creating and updating saved Mac host profiles in the encrypted vault.

use blick_vault::{DisplayMode, MacHost};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, SharedString, Window, div,
    prelude::*, px,
};
use uuid::Uuid;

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
    VpnHostname,
    Port,
    Username,
    Password,
    MacAddress,
    SshHost,
    SshUser,
}

const ALL_FIELDS: &[Field] = &[
    Field::Name,
    Field::Hostname,
    Field::VpnHostname,
    Field::Port,
    Field::Username,
    Field::Password,
    Field::MacAddress,
    Field::SshHost,
    Field::SshUser,
];

pub struct HostEditorModal {
    theme: Theme,
    focus_handle: FocusHandle,
    existing_id: Option<Uuid>,
    name: TextField,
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

        Self {
            theme,
            focus_handle,
            existing_id: if is_edit { Some(host.id) } else { None },
            name: TextField::with_text(host.name.clone(), false),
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
        let hostname = self.hostname.text().trim();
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
        let name = {
            let n = self.name.text().trim();
            if n.is_empty() { hostname } else { n }
        };
        let mac_trimmed = self.mac_address.text().trim();
        if !mac_trimmed.is_empty() && blick_net::parse_mac_address(mac_trimmed).is_err() {
            self.error = Some("MAC address must be 6 hex pairs (e.g. aa:bb:cc:dd:ee:ff).".to_string());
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

        let mut host = MacHost::new(name, hostname, port, opt(self.username.text()));
        if let Some(id) = self.existing_id {
            host.id = id;
        }
        host.vpn_hostname = opt(self.vpn_hostname.text());
        host.password = if self.password.text().is_empty() {
            None
        } else {
            Some(self.password.text().to_string())
        };
        host.mac_address = opt(mac_trimmed);
        host.use_ssh_tunnel = self.use_ssh_tunnel;
        host.ssh_host = opt(self.ssh_host.text());
        host.ssh_username = opt(self.ssh_user.text());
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
                let cur = ALL_FIELDS
                    .iter()
                    .position(|&f| f == self.active)
                    .unwrap_or(0);
                let next = if event.keystroke.modifiers.shift {
                    (cur + ALL_FIELDS.len() - 1) % ALL_FIELDS.len()
                } else {
                    (cur + 1) % ALL_FIELDS.len()
                };
                self.active = ALL_FIELDS[next];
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
            .on_click(cx.listener(|_, _, _, cx| cx.emit(HostEditorEvent::Cancel)))
            .child(
                div()
                    .id("host-editor-card")
                    .w(px(540.0))
                    .p(px(22.0))
                    .rounded(px(14.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .on_click(|_, _, cx| cx.stop_propagation())
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(16.0))
                                    .text_color(theme.text_primary)
                                    .child(if is_edit { "Edit Saved Mac" } else { "Save Mac to Vault" }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .child("Encrypted with XChaCha20-Poly1305"),
                            ),
                    )
                    // Name + Port
                    .child(
                        div()
                            .flex()
                            .gap(px(10.0))
                            .child(labeled_field(
                                "he-name",
                                "Display Name",
                                self.name.render("Mac Studio", self.active == Field::Name, theme),
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.active = Field::Name;
                                    cx.notify();
                                }),
                            ))
                            .child(
                                div().w(px(90.0)).child(labeled_field(
                                    "he-port",
                                    "Port",
                                    self.port.render("5900", self.active == Field::Port, theme),
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.active = Field::Port;
                                        cx.notify();
                                    }),
                                )),
                            ),
                    )
                    // LAN Host + VPN Host
                    .child(
                        div()
                            .flex()
                            .gap(px(10.0))
                            .child(labeled_field(
                                "he-host",
                                "LAN Hostname / IP",
                                self.hostname.render(
                                    "mac-studio.local or 192.168.x.x",
                                    self.active == Field::Hostname,
                                    theme,
                                ),
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.active = Field::Hostname;
                                    cx.notify();
                                }),
                            ))
                            .child(labeled_field(
                                "he-vpn",
                                "VPN Host / IP (optional)",
                                self.vpn_hostname.render(
                                    "100.64.x.x or vpn.domain",
                                    self.active == Field::VpnHostname,
                                    theme,
                                ),
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.active = Field::VpnHostname;
                                    cx.notify();
                                }),
                            )),
                    )
                    // Username + Password
                    .child(
                        div()
                            .flex()
                            .gap(px(10.0))
                            .child(labeled_field(
                                "he-user",
                                "macOS Username",
                                self.username.render("alex", self.active == Field::Username, theme),
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.active = Field::Username;
                                    cx.notify();
                                }),
                            ))
                            .child(labeled_field(
                                "he-pass",
                                "Password (encrypted)",
                                self.password.render(
                                    "macOS / VNC password",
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
                    // MAC Address (Wake-on-LAN)
                    .child(labeled_field(
                        "he-mac",
                        "MAC Address for Wake-on-LAN (optional)",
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
                    // Toggles row
                    .child(
                        div()
                            .flex()
                            .gap(px(8.0))
                            .flex_wrap()
                            .child(toggle_pill(
                                "he-observe-pin",
                                if self.pinned_observe {
                                    "[x] Pin to Live Observe Grid"
                                } else {
                                    "[ ] Pin to Live Observe Grid"
                                },
                                self.pinned_observe,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.pinned_observe = !this.pinned_observe;
                                    cx.notify();
                                }),
                            ))
                            .child(toggle_pill(
                                "he-hp-toggle",
                                match self.display_mode {
                                    None => "Display: Default (from Settings)",
                                    Some(DisplayMode::Physical) => "Display: Physical (Fastest)",
                                    Some(DisplayMode::VirtualHighPerformance) => {
                                        "Display: Virtual Retina + 60 fps"
                                    }
                                },
                                self.display_mode.is_some(),
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.display_mode = match this.display_mode {
                                        None => Some(DisplayMode::Physical),
                                        Some(DisplayMode::Physical) => {
                                            Some(DisplayMode::VirtualHighPerformance)
                                        }
                                        Some(DisplayMode::VirtualHighPerformance) => None,
                                    };
                                    cx.notify();
                                }),
                            ))
                            .child(toggle_pill(
                                "he-ask-perm",
                                if self.ask_for_permission {
                                    "[x] Ask for Permission (No Password)"
                                } else {
                                    "[ ] Ask for Permission (No Password)"
                                },
                                self.ask_for_permission,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.ask_for_permission = !this.ask_for_permission;
                                    cx.notify();
                                }),
                            ))
                            .child(toggle_pill(
                                "he-ssh-toggle",
                                if self.use_ssh_tunnel {
                                    "[x] Tunnel RFB over SSH"
                                } else {
                                    "[ ] Tunnel RFB over SSH"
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
                                    "SSH Tunnel Host (blank = same host)",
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
                                    "SSH User (blank = macOS user)",
                                    self.ssh_user.render(
                                        "alex",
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
                                .py(px(7.0))
                                .rounded(px(7.0))
                                .bg(theme.input_bg)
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
                                                .child("Pinned RSA Host Key (TOFU)"),
                                        )
                                        .child(
                                            div()
                                                .text_size(px(11.5))
                                                .text_color(theme.status_connected)
                                                .child(SharedString::from(short_fp)),
                                        ),
                                )
                                .child(
                                    div()
                                        .id("he-reset-rsa-pin")
                                        .px(px(8.0))
                                        .py(px(4.0))
                                        .rounded(px(5.0))
                                        .bg(theme.tab_hover_bg)
                                        .border_1()
                                        .border_color(theme.border_subtle)
                                        .text_size(px(11.0))
                                        .text_color(theme.text_secondary)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.rsa_host_fingerprint = None;
                                            cx.notify();
                                        }))
                                        .child("Reset Pin"),
                                ),
                        )
                    })
                    .when_some(self.error.clone(), |el, err| {
                        el.child(
                            div()
                                .p(px(8.0))
                                .rounded(px(6.0))
                                .bg(theme.input_bg)
                                .border_1()
                                .border_color(theme.status_error)
                                .text_size(px(12.0))
                                .text_color(theme.status_error)
                                .child(SharedString::from(err)),
                        )
                    })
                    // Footer
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pt(px(4.0))
                            .child(div().when_some(self.existing_id, |el, id| {
                                el.child(
                                    div()
                                        .id("he-delete")
                                        .px(px(12.0))
                                        .py(px(7.0))
                                        .rounded(px(7.0))
                                        .bg(theme.input_bg)
                                        .border_1()
                                        .border_color(theme.status_error)
                                        .text_size(px(12.0))
                                        .text_color(theme.status_error)
                                        .cursor_pointer()
                                        .on_click(cx.listener(move |_, _, _, cx| {
                                            cx.emit(HostEditorEvent::Delete(id));
                                        }))
                                        .child("Delete"),
                                )
                            }))
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("he-cancel")
                                            .px(px(14.0))
                                            .py(px(7.0))
                                            .rounded(px(7.0))
                                            .bg(theme.tab_hover_bg)
                                            .text_size(px(13.0))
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
                                            .child("Save Mac"),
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
    on_click: F,
) -> impl IntoElement
where
    E: IntoElement,
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .flex_1()
        .flex()
        .flex_col()
        .gap(px(4.0))
        .on_click(on_click)
        .child(
            div()
                .text_size(px(11.0))
                .text_color(theme.text_secondary)
                .child(label),
        )
        .child(input)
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
        .on_click(on_click)
        .child(label)
}
