//! Native Settings tab view: Vault & Sync folder, Appearance, Scaling/Quality, and Keyboard mapping.

use std::path::PathBuf;

use blick_vault::{LocalAppConfig, QualityPreset, ScalingMode, WindowsModifierMap};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, SharedString, Window, div,
    prelude::*, px,
};

use crate::text_input::TextField;
use crate::theme::Theme;

/// Events emitted from [`SettingsView`] to the owning [`Workspace`].
#[derive(Debug, Clone)]
pub enum SettingsEvent {
    ConfigUpdated(LocalAppConfig),
    VaultPathChanged(PathBuf),
    RequestVaultUnlockOrSetup,
    RequestVaultLock,
}

pub struct SettingsView {
    config: LocalAppConfig,
    theme: Theme,
    focus_handle: FocusHandle,
    vault_unlocked: bool,
    vault_exists: bool,
    vault_dir_field: TextField,
    editing_vault_dir: bool,
    status_note: Option<String>,
}

impl EventEmitter<SettingsEvent> for SettingsView {}

impl Focusable for SettingsView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl SettingsView {
    pub fn new(
        config: LocalAppConfig,
        vault_exists: bool,
        vault_unlocked: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) -> Self {
        let vault_str = config.vault_dir.display().to_string();
        Self {
            config,
            theme,
            focus_handle: cx.focus_handle(),
            vault_unlocked,
            vault_exists,
            vault_dir_field: TextField::with_text(vault_str, false),
            editing_vault_dir: false,
            status_note: None,
        }
    }

    pub fn sync_state(
        &mut self,
        config: LocalAppConfig,
        vault_exists: bool,
        vault_unlocked: bool,
        theme: Theme,
        cx: &mut Context<Self>,
    ) {
        self.config = config;
        self.vault_exists = vault_exists;
        self.vault_unlocked = vault_unlocked;
        self.theme = theme;
        cx.notify();
    }

    fn emit_save(&mut self, cx: &mut Context<Self>) {
        let _ = self.config.save();
        cx.emit(SettingsEvent::ConfigUpdated(self.config.clone()));
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.editing_vault_dir {
            return;
        }
        match event.keystroke.key.as_str() {
            "enter" | "return" => {
                let path = PathBuf::from(self.vault_dir_field.text().trim());
                self.editing_vault_dir = false;
                self.config.vault_dir = path.clone();
                let _ = self.config.save();
                self.status_note = Some(format!("Vault folder updated to {}", path.display()));
                cx.emit(SettingsEvent::VaultPathChanged(path));
                cx.notify();
                cx.stop_propagation();
            }
            "escape" => {
                self.editing_vault_dir = false;
                cx.notify();
                cx.stop_propagation();
            }
            _ => {
                if self.vault_dir_field.handle_key_down(event, cx) {
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;

        div()
            .id("settings-root")
            .size_full()
            .bg(theme.surface_bg)
            .p(px(28.0))
            .flex()
            .flex_col()
            .items_center()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                div()
                    .w_full()
                    .max_w(px(760.0))
                    .flex()
                    .flex_col()
                    .gap(px(18.0))
                    .child(
                        div()
                            .text_size(px(20.0))
                            .text_color(theme.text_primary)
                            .child("Settings"),
                    )
                    // Vault & Sync card
                    .child(
                        section_card(theme, "Vault & Cross-Device Sync")
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child(if self.vault_unlocked {
                                                "Encrypted vault unlocked (file-per-Mac .blick sync active)"
                                            } else if self.vault_exists {
                                                "Encrypted vault is locked"
                                            } else {
                                                "No vault initialized yet"
                                            }),
                                    )
                                    .child(if self.vault_unlocked {
                                        choice_chip(
                                            "settings-lock-vault",
                                            "Lock Vault",
                                            false,
                                            theme,
                                            cx.listener(|_, _, _, cx| {
                                                cx.emit(SettingsEvent::RequestVaultLock);
                                            }),
                                        )
                                        .into_any_element()
                                    } else {
                                        choice_chip(
                                            "settings-unlock-vault",
                                            if self.vault_exists {
                                                "Unlock Vault…"
                                            } else {
                                                "Create Vault…"
                                            },
                                            true,
                                            theme,
                                            cx.listener(|_, _, _, cx| {
                                                cx.emit(SettingsEvent::RequestVaultUnlockOrSetup);
                                            }),
                                        )
                                        .into_any_element()
                                    }),
                            )
                            .child(
                                div()
                                    .id("settings-vault-dir")
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.editing_vault_dir = true;
                                        cx.notify();
                                    }))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child("Sync Folder Path (iCloud Drive, Dropbox, OneDrive, Syncthing, Git — press Enter to apply)"),
                                    )
                                    .child(self.vault_dir_field.render(
                                        "Path to synced vault directory",
                                        self.editing_vault_dir,
                                        theme,
                                    )),
                            )
                            .when_some(self.status_note.clone(), |el, note| {
                                el.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.status_connected)
                                        .child(SharedString::from(note)),
                                )
                            }),
                    )
                    // Appearance card
                    .child(
                        section_card(theme, "Appearance").child(
                            div()
                                .flex()
                                .gap(px(8.0))
                                .child(choice_chip(
                                    "theme-slate",
                                    "Slate Dark",
                                    self.config.theme_id == "slate",
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.theme_id = "slate".to_string();
                                        this.emit_save(cx);
                                    }),
                                ))
                                .child(choice_chip(
                                    "theme-daylight",
                                    "Daylight Light",
                                    self.config.theme_id == "daylight",
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.theme_id = "daylight".to_string();
                                        this.emit_save(cx);
                                    }),
                                )),
                        ),
                    )
                    // Remote Desktop Defaults card
                    .child(
                        section_card(theme, "Remote Desktop Defaults")
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child("Default Scaling"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(6.0))
                                            .child(choice_chip(
                                                "scale-fit",
                                                "Fit to Window",
                                                self.config.default_scaling == ScalingMode::Fit,
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.config.default_scaling = ScalingMode::Fit;
                                                    this.emit_save(cx);
                                                }),
                                            ))
                                            .child(choice_chip(
                                                "scale-native",
                                                "1:1 Native",
                                                self.config.default_scaling == ScalingMode::Native,
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.config.default_scaling = ScalingMode::Native;
                                                    this.emit_save(cx);
                                                }),
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child("Default Quality"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .gap(px(6.0))
                                            .child(choice_chip(
                                                "qual-auto",
                                                "Auto",
                                                self.config.default_quality == QualityPreset::Auto,
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.config.default_quality = QualityPreset::Auto;
                                                    this.emit_save(cx);
                                                }),
                                            ))
                                            .child(choice_chip(
                                                "qual-lan",
                                                "LAN Crisp",
                                                self.config.default_quality == QualityPreset::LanCrisp,
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.config.default_quality = QualityPreset::LanCrisp;
                                                    this.emit_save(cx);
                                                }),
                                            ))
                                            .child(choice_chip(
                                                "qual-vpn",
                                                "VPN Balanced",
                                                self.config.default_quality == QualityPreset::VpnBalanced,
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.config.default_quality = QualityPreset::VpnBalanced;
                                                    this.emit_save(cx);
                                                }),
                                            ))
                                            .child(choice_chip(
                                                "qual-low",
                                                "Low Bandwidth",
                                                self.config.default_quality == QualityPreset::LowBandwidth,
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.config.default_quality = QualityPreset::LowBandwidth;
                                                    this.emit_save(cx);
                                                }),
                                            )),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child("Two-Way Clipboard Sync"),
                                    )
                                    .child(choice_chip(
                                        "clip-toggle",
                                        if self.config.sync_clipboard {
                                            "Enabled"
                                        } else {
                                            "Disabled"
                                        },
                                        self.config.sync_clipboard,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.sync_clipboard = !this.config.sync_clipboard;
                                            this.emit_save(cx);
                                        }),
                                    )),
                            ),
                    )
                    // Keyboard (Windows -> Mac) card
                    .child(
                        section_card(theme, "Keyboard Mapping (Windows -> macOS)").child(
                            div()
                                .flex()
                                .gap(px(8.0))
                                .child(choice_chip(
                                    "winmap-ctrl",
                                    "Ctrl -> Command (Natural Copy/Paste)",
                                    self.config.windows_modifier_map
                                        == WindowsModifierMap::CtrlToCommand,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.windows_modifier_map =
                                            WindowsModifierMap::CtrlToCommand;
                                        this.emit_save(cx);
                                    }),
                                ))
                                .child(choice_chip(
                                    "winmap-super",
                                    "Win -> Command (1:1 Physical Keys)",
                                    self.config.windows_modifier_map
                                        == WindowsModifierMap::SuperToCommand,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.windows_modifier_map =
                                            WindowsModifierMap::SuperToCommand;
                                        this.emit_save(cx);
                                    }),
                                )),
                        ),
                    ),
            )
    }
}

fn section_card(theme: &Theme, title: &'static str) -> gpui::Div {
    div()
        .p(px(18.0))
        .rounded(px(12.0))
        .bg(theme.card_bg)
        .border_1()
        .border_color(theme.border_subtle)
        .flex()
        .flex_col()
        .gap(px(12.0))
        .child(
            div()
                .text_size(px(13.0))
                .text_color(theme.text_primary)
                .child(title),
        )
}

fn choice_chip<F>(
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
        .text_size(px(12.0))
        .text_color(if active {
            theme.accent
        } else {
            theme.text_secondary
        })
        .cursor_pointer()
        .on_click(on_click)
        .child(label)
}
