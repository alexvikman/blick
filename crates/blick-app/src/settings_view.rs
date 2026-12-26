//! Native Settings tab view: Vault & Sync folder, Appearance, Scaling/Quality, and Keyboard mapping.

use std::path::PathBuf;

use blick_vault::{
    DisplayMode, LocalAppConfig, QualityPreset, ScalingMode, VideoCodecPreference,
    WindowsModifierMap,
};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, SharedString, Window, div,
    prelude::*, px,
};

use crate::text_input::TextField;
use crate::theme::Theme;
use crate::updater::{
    UpdateChannel, UpdateState, can_self_install_release, current_version_label,
    install_mode_label, open_release_url,
};

/// Events emitted from [`SettingsView`] to the owning [`Workspace`].
#[derive(Debug, Clone)]
pub enum SettingsEvent {
    ConfigUpdated(LocalAppConfig),
    VaultPathChanged(PathBuf),
    RequestVaultUnlockOrSetup,
    RequestVaultLock,
    CheckUpdates(UpdateChannel),
    InstallUpdate(UpdateChannel),
    RestartToApplyUpdate,
}

pub struct SettingsView {
    config: LocalAppConfig,
    theme: Theme,
    focus_handle: FocusHandle,
    vault_unlocked: bool,
    vault_exists: bool,
    vault_dir_field: TextField,
    editing_vault_dir: bool,
    update_state: UpdateState,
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
        update_state: UpdateState,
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
            update_state,
            status_note: None,
        }
    }

    pub fn sync_state(
        &mut self,
        config: LocalAppConfig,
        vault_exists: bool,
        vault_unlocked: bool,
        update_state: UpdateState,
        theme: Theme,
        cx: &mut Context<Self>,
    ) {
        self.config = config;
        self.vault_exists = vault_exists;
        self.vault_unlocked = vault_unlocked;
        self.update_state = update_state;
        self.theme = theme;
        cx.notify();
    }

    pub fn set_update_state(&mut self, state: UpdateState, cx: &mut Context<Self>) {
        self.update_state = state;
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
    fn render_updates_card(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let selected_channel = UpdateChannel::from_name(&self.config.update_channel);
        let version_label = current_version_label();

        let status_row = match &self.update_state {
            UpdateState::Idle => div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_secondary)
                        .child("Check GitHub Releases for a newer Stable or Nightly build."),
                )
                .child(choice_chip(
                    "updates-check-btn",
                    "Check for Updates",
                    true,
                    theme,
                    cx.listener(move |_, _, _, cx| {
                        cx.emit(SettingsEvent::CheckUpdates(selected_channel));
                    }),
                ))
                .into_any_element(),
            UpdateState::Checking => div()
                .text_size(px(12.0))
                .text_color(theme.text_secondary)
                .child(SharedString::from(format!(
                    "Checking GitHub Releases ({} channel)…",
                    selected_channel.label()
                )))
                .into_any_element(),
            UpdateState::UpToDate { checked_channel } => div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w(px(7.0))
                                .h(px(7.0))
                                .rounded_full()
                                .bg(theme.status_connected),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_primary)
                                .child(SharedString::from(format!(
                                    "You are up to date on the {} channel.",
                                    checked_channel.label()
                                ))),
                        ),
                )
                .child(choice_chip(
                    "updates-recheck-btn",
                    "Check Again",
                    false,
                    theme,
                    cx.listener(move |_, _, _, cx| {
                        cx.emit(SettingsEvent::CheckUpdates(selected_channel));
                    }),
                ))
                .into_any_element(),
            UpdateState::Available { release, .. } => {
                let rel_ver = release.display_version();
                let rel_tag = release.tag_name.clone();
                let rel_url = release.html_url.clone();
                let self_install = can_self_install_release(release);
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .gap(px(12.0))
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(2.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme.accent)
                                    .child(SharedString::from(format!(
                                        "Update available: {rel_ver}"
                                    ))),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(format!(
                                        "Tag {rel_tag} · Ed25519 + SHA-256 verified"
                                    ))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(choice_chip(
                                "updates-release-notes",
                                "Release Notes",
                                false,
                                theme,
                                cx.listener(move |_, _, _, cx| {
                                    open_release_url(&rel_url, cx);
                                }),
                            ))
                            .child(choice_chip(
                                "updates-install-btn",
                                if self_install {
                                    "Update & Restart"
                                } else {
                                    "Download Release"
                                },
                                true,
                                theme,
                                cx.listener(move |_, _, _, cx| {
                                    cx.emit(SettingsEvent::InstallUpdate(selected_channel));
                                }),
                            )),
                    )
                    .into_any_element()
            }
            UpdateState::Downloading { release, progress } => {
                let pct = (*progress * 100.0).clamp(0.0, 100.0);
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .text_size(px(12.0))
                            .child(
                                div()
                                    .text_color(theme.text_primary)
                                    .child(SharedString::from(format!(
                                        "Downloading {} & verifying SHA-256…",
                                        release.display_version()
                                    ))),
                            )
                            .child(
                                div()
                                    .text_color(theme.accent)
                                    .child(SharedString::from(format!("{pct:.0}%"))),
                            ),
                    )
                    .child(
                        div()
                            .w_full()
                            .h(px(6.0))
                            .rounded(px(3.0))
                            .bg(theme.input_bg)
                            .overflow_hidden()
                            .child(
                                div()
                                    .h_full()
                                    .w(gpui::relative((pct / 100.0).clamp(0.02, 1.0)))
                                    .bg(theme.accent),
                            ),
                    )
                    .into_any_element()
            }
            UpdateState::Installed { release, .. } => div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.status_connected)
                        .child(SharedString::from(format!(
                            "Installed {} — restart Blick to apply.",
                            release.display_version()
                        ))),
                )
                .child(choice_chip(
                    "updates-restart-btn",
                    "Restart Now",
                    true,
                    theme,
                    cx.listener(|_, _, _, cx| {
                        cx.emit(SettingsEvent::RestartToApplyUpdate);
                    }),
                ))
                .into_any_element(),
            UpdateState::Error(msg) => div()
                .flex()
                .items_center()
                .justify_between()
                .gap(px(12.0))
                .child(
                    div()
                        .flex_1()
                        .text_size(px(12.0))
                        .text_color(theme.status_error)
                        .child(SharedString::from(msg.clone())),
                )
                .child(choice_chip(
                    "updates-retry-btn",
                    "Retry",
                    false,
                    theme,
                    cx.listener(move |_, _, _, cx| {
                        cx.emit(SettingsEvent::CheckUpdates(selected_channel));
                    }),
                ))
                .into_any_element(),
        };

        let channel_card = |id: &'static str,
                            channel: UpdateChannel,
                            title: &'static str,
                            desc: &'static str| {
            let active = selected_channel == channel;
            div()
                .id(id)
                .flex_1()
                .min_w_0()
                .p(px(12.0))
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
                    theme.border_subtle
                })
                .cursor_pointer()
                .hover(|s| s.border_color(theme.accent))
                .on_click(cx.listener(move |this, _, _, cx| {
                    this.config.update_channel = channel.as_str().to_string();
                    this.emit_save(cx);
                    cx.emit(SettingsEvent::CheckUpdates(channel));
                }))
                .flex()
                .flex_col()
                .gap(px(4.0))
                .child(
                    div()
                        .flex()
                        .items_center()
                        .justify_between()
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(if active {
                                    theme.accent
                                } else {
                                    theme.text_primary
                                })
                                .child(title),
                        )
                        .when(active, |row| {
                            row.child(
                                div()
                                    .w(px(7.0))
                                    .h(px(7.0))
                                    .rounded_full()
                                    .bg(theme.accent),
                            )
                        }),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted)
                        .child(desc),
                )
        };

        section_card(theme, "Updates")
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .child(
                        div()
                            .text_size(px(12.0))
                            .text_color(theme.text_primary)
                            .child(SharedString::from(format!(
                                "Current version: {version_label}"
                            ))),
                    )
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child(install_mode_label(selected_channel)),
                    ),
            )
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .child(channel_card(
                        "chan-stable",
                        UpdateChannel::Stable,
                        "Stable",
                        "Tagged releases (vX.Y.Z) built for day-to-day stability.",
                    ))
                    .child(channel_card(
                        "chan-nightly",
                        UpdateChannel::Nightly,
                        "Nightly",
                        "Latest main builds with newest features and performance fixes.",
                    )),
            )
            .child(status_row)
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;

        div()
            .id("settings-root")
            .size_full()
            .overflow_y_scroll()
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
                    // Updates card
                    .child(self.render_updates_card(cx))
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
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .text_color(theme.text_secondary)
                                                    .child("Default Display Mode"),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .gap(px(6.0))
                                                    .child(choice_chip(
                                                        "disp-physical",
                                                        "Physical (Fastest)",
                                                        self.config.default_display_mode
                                                            == DisplayMode::Physical,
                                                        theme,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.config.default_display_mode =
                                                                DisplayMode::Physical;
                                                            this.emit_save(cx);
                                                        }),
                                                    ))
                                                    .child(choice_chip(
                                                        "disp-virtual-hp",
                                                        "Virtual Retina + 60 fps",
                                                        self.config.default_display_mode
                                                            == DisplayMode::VirtualHighPerformance,
                                                        theme,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.config.default_display_mode =
                                                                DisplayMode::VirtualHighPerformance;
                                                            this.emit_save(cx);
                                                        }),
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child(
                                                "Physical connects fastest and never locks the Mac on disconnect. Virtual Retina + 60 fps matches your window size with hardware video & audio.",
                                            ),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(5.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .child(
                                                div()
                                                    .text_size(px(12.0))
                                                    .text_color(theme.text_secondary)
                                                    .child("High Performance Video Codec"),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .gap(px(6.0))
                                                    .child(choice_chip(
                                                        "codec-auto",
                                                        "Auto",
                                                        self.config.video_codec
                                                            == VideoCodecPreference::Auto,
                                                        theme,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.config.video_codec =
                                                                VideoCodecPreference::Auto;
                                                            this.emit_save(cx);
                                                        }),
                                                    ))
                                                    .child(choice_chip(
                                                        "codec-hevc",
                                                        "HEVC (H.265)",
                                                        self.config.video_codec
                                                            == VideoCodecPreference::Hevc,
                                                        theme,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.config.video_codec =
                                                                VideoCodecPreference::Hevc;
                                                            this.emit_save(cx);
                                                        }),
                                                    ))
                                                    .child(choice_chip(
                                                        "codec-h264",
                                                        "H.264",
                                                        self.config.video_codec
                                                            == VideoCodecPreference::H264,
                                                        theme,
                                                        cx.listener(|this, _, _, cx| {
                                                            this.config.video_codec =
                                                                VideoCodecPreference::H264;
                                                            this.emit_save(cx);
                                                        }),
                                                    )),
                                            ),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child(if crate::media_worker::host_supports_hevc_decode() {
                                                "HEVC hardware decoder detected on this machine (auto uses HEVC)."
                                            } else {
                                                "No HEVC decoder detected on this machine (automatically falls back to H.264)."
                                            }),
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
                                    "winmap-super",
                                    "Win -> Command (1:1 Mac Keys, Recommended)",
                                    self.config.windows_modifier_map
                                        == WindowsModifierMap::SuperToCommand,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.windows_modifier_map =
                                            WindowsModifierMap::SuperToCommand;
                                        this.emit_save(cx);
                                    }),
                                ))
                                .child(choice_chip(
                                    "winmap-ctrl",
                                    "Ctrl -> Command (Swap Ctrl & Win)",
                                    self.config.windows_modifier_map
                                        == WindowsModifierMap::CtrlToCommand,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.windows_modifier_map =
                                            WindowsModifierMap::CtrlToCommand;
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
