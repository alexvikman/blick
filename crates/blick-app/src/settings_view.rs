//! Native Settings view: Appearance (System Default / Light / Dark), Display & Streaming,
//! Input & Clipboard, Vault & Cross-Device Sync, Updates, and Diagnostics & Logging.

use std::path::PathBuf;

use blick_vault::{
    DisplayMode, LocalAppConfig, QualityPreset, ScalingMode, VideoCodecPreference,
    WindowsModifierMap,
};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, PathPromptOptions,
    SharedString, Task, Window, div, prelude::*, px,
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
    _browse_task: Option<Task<()>>,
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
            _browse_task: None,
        }
    }

    fn browse_vault_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose folder for Blick encrypted vault".into()),
        });
        let task = cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(dir) = paths.into_iter().next()
            {
                cx.update(|cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.vault_dir_field =
                                TextField::with_text(dir.display().to_string(), false);
                            this.apply_vault_dir(cx);
                        });
                    }
                });
            }
        });
        self._browse_task = Some(task);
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
        if !self.editing_vault_dir && self.config.vault_dir != config.vault_dir {
            self.vault_dir_field =
                TextField::with_text(config.vault_dir.display().to_string(), false);
        }
        if vault_unlocked {
            self.status_note = None;
        }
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

    fn apply_vault_dir(&mut self, cx: &mut Context<Self>) {
        let dir_text = self.vault_dir_field.text();
        let trimmed = dir_text.trim();
        if trimmed.is_empty() {
            return;
        }
        let path = PathBuf::from(trimmed);
        self.editing_vault_dir = false;
        self.config.vault_dir = path.clone();
        let _ = self.config.save();
        self.status_note = None;
        cx.emit(SettingsEvent::VaultPathChanged(path));
        cx.notify();
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if !self.editing_vault_dir {
            return;
        }
        match event.keystroke.key.as_str() {
            "enter" | "return" => {
                self.apply_vault_dir(cx);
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
                        .flex()
                        .flex_col()
                        .gap(px(2.0))
                        .child(
                            div()
                                .text_size(px(12.5))
                                .text_color(theme.text_primary)
                                .child(SharedString::from(format!("Version {version_label}"))),
                        )
                        .child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.text_muted)
                                .child(install_mode_label(selected_channel)),
                        ),
                )
                .child(action_btn(
                    "updates-check-btn",
                    "Check for Updates",
                    false,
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
                    "Checking {} channel…",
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
                        .text_size(px(12.0))
                        .text_color(theme.text_secondary)
                        .child(SharedString::from(format!(
                            "Up to date on {} ({version_label})",
                            checked_channel.label()
                        ))),
                )
                .child(action_btn(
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
                                    .child(SharedString::from(format!("Tag {rel_tag}"))),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(action_btn(
                                "updates-release-notes",
                                "Release Notes",
                                false,
                                theme,
                                cx.listener(move |_, _, _, cx| {
                                    open_release_url(&rel_url, cx);
                                }),
                            ))
                            .child(action_btn(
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
                                        "Downloading {}…",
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
                .child(action_btn(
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
                .child(action_btn(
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
                .rounded(px(10.0))
                .bg(if active {
                    theme.accent_soft
                } else {
                    theme.surface_bg
                })
                .border_1()
                .border_color(if active {
                    theme.accent
                } else {
                    theme.border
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
                .gap(px(3.0))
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
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted)
                        .child(desc),
                )
        };

        section_card(theme, "Updates")
            .child(status_row)
            .child(
                div()
                    .flex()
                    .gap(px(10.0))
                    .child(channel_card(
                        "chan-stable",
                        UpdateChannel::Stable,
                        "Stable",
                        "Tagged releases built for day-to-day stability.",
                    ))
                    .child(channel_card(
                        "chan-nightly",
                        UpdateChannel::Nightly,
                        "Nightly",
                        "Latest main builds with newest features and fixes.",
                    )),
            )
    }
}

impl Render for SettingsView {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let is_system = !matches!(
            self.config.theme_id.as_str(),
            "slate" | "dark" | "daylight" | "light"
        );
        let is_light = matches!(self.config.theme_id.as_str(), "daylight" | "light");
        let is_dark = matches!(self.config.theme_id.as_str(), "slate" | "dark");
        let log_dir_str = LocalAppConfig::config_dir().display().to_string();

        div()
            .id("settings-root")
            .size_full()
            .overflow_y_scroll()
            .bg(theme.surface_bg)
            .p(px(26.0))
            .flex()
            .flex_col()
            .items_center()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .child(
                div()
                    .w_full()
                    .max_w(px(740.0))
                    .flex()
                    .flex_col()
                    .gap(px(16.0))
                    // 1. Appearance (3-way: System Default | Light | Dark)
                    .child(
                        section_card(theme, "Appearance").child(settings_row(
                            "Theme",
                            "Follow your OS appearance or pick a fixed theme",
                            seg_group(theme)
                                .child(seg_btn(
                                    "theme-system",
                                    "System Default",
                                    is_system,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.theme_id = "system".to_string();
                                        this.emit_save(cx);
                                    }),
                                ))
                                .child(seg_btn(
                                    "theme-light",
                                    "Light",
                                    is_light,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.theme_id = "daylight".to_string();
                                        this.emit_save(cx);
                                    }),
                                ))
                                .child(seg_btn(
                                    "theme-dark",
                                    "Dark",
                                    is_dark,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.theme_id = "slate".to_string();
                                        this.emit_save(cx);
                                    }),
                                )),
                            true,
                            theme,
                        )),
                    )
                    // 2. Display & Streaming
                    .child(
                        section_card(theme, "Display & Streaming")
                            .child(settings_row(
                                "Default Display Mode",
                                "Match Window creates a Retina virtual display; Mac's Screen connects fastest",
                                seg_group(theme)
                                    .child(seg_btn(
                                        "disp-virtual-hp",
                                        "Match Window",
                                        self.config.default_display_mode
                                            == DisplayMode::VirtualHighPerformance,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_display_mode =
                                                DisplayMode::VirtualHighPerformance;
                                            this.emit_save(cx);
                                        }),
                                    ))
                                    .child(seg_btn(
                                        "disp-physical",
                                        "Mac's Screen",
                                        self.config.default_display_mode == DisplayMode::Physical,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_display_mode =
                                                DisplayMode::Physical;
                                            this.emit_save(cx);
                                        }),
                                    )),
                                true,
                                theme,
                            ))
                            .child(settings_row(
                                "Default Scaling",
                                "Fit remote screen to window or keep 1:1 native pixels",
                                seg_group(theme)
                                    .child(seg_btn(
                                        "scale-fit",
                                        "Fit to Window",
                                        self.config.default_scaling == ScalingMode::Fit,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_scaling = ScalingMode::Fit;
                                            this.emit_save(cx);
                                        }),
                                    ))
                                    .child(seg_btn(
                                        "scale-native",
                                        "1:1 Native",
                                        self.config.default_scaling == ScalingMode::Native,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_scaling = ScalingMode::Native;
                                            this.emit_save(cx);
                                        }),
                                    )),
                                false,
                                theme,
                            ))
                            .child(settings_row(
                                "Picture Quality",
                                "Used for standard screen sharing connections",
                                seg_group(theme)
                                    .child(seg_btn(
                                        "qual-auto",
                                        "Auto",
                                        self.config.default_quality == QualityPreset::Auto,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_quality = QualityPreset::Auto;
                                            this.emit_save(cx);
                                        }),
                                    ))
                                    .child(seg_btn(
                                        "qual-lan",
                                        "LAN Crisp",
                                        self.config.default_quality == QualityPreset::LanCrisp,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_quality = QualityPreset::LanCrisp;
                                            this.emit_save(cx);
                                        }),
                                    ))
                                    .child(seg_btn(
                                        "qual-vpn",
                                        "VPN",
                                        self.config.default_quality == QualityPreset::VpnBalanced,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_quality =
                                                QualityPreset::VpnBalanced;
                                            this.emit_save(cx);
                                        }),
                                    ))
                                    .child(seg_btn(
                                        "qual-low",
                                        "Low",
                                        self.config.default_quality == QualityPreset::LowBandwidth,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_quality =
                                                QualityPreset::LowBandwidth;
                                            this.emit_save(cx);
                                        }),
                                    )),
                                false,
                                theme,
                            ))
                            .child(settings_row(
                                "Video Codec",
                                if crate::media_worker::host_supports_hevc_decode() {
                                    "Auto uses hardware HEVC on this machine"
                                } else {
                                    "Auto falls back to H.264 on this machine"
                                },
                                seg_group(theme)
                                    .child(seg_btn(
                                        "codec-auto",
                                        "Auto",
                                        self.config.video_codec == VideoCodecPreference::Auto,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.video_codec = VideoCodecPreference::Auto;
                                            this.emit_save(cx);
                                        }),
                                    ))
                                    .child(seg_btn(
                                        "codec-hevc",
                                        "HEVC",
                                        self.config.video_codec == VideoCodecPreference::Hevc,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.video_codec = VideoCodecPreference::Hevc;
                                            this.emit_save(cx);
                                        }),
                                    ))
                                    .child(seg_btn(
                                        "codec-h264",
                                        "H.264",
                                        self.config.video_codec == VideoCodecPreference::H264,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.video_codec = VideoCodecPreference::H264;
                                            this.emit_save(cx);
                                        }),
                                    )),
                                false,
                                theme,
                            ))
                            .when(cfg!(target_os = "macos"), |card| {
                                card.child(settings_row(
                                    "HDR Brightness",
                                    "Use native 10-bit extended dynamic range on supported Apple displays",
                                    action_btn(
                                        "hdr-default-toggle",
                                        if self.config.default_hdr { "On" } else { "Off" },
                                        self.config.default_hdr,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.default_hdr = !this.config.default_hdr;
                                            this.emit_save(cx);
                                        }),
                                    ),
                                    false,
                                    theme,
                                ))
                            }),
                    )
                    // 3. Input & Clipboard
                    .child(
                        section_card(theme, "Input & Clipboard")
                            .child(settings_row(
                                "Two-Way Clipboard Sync",
                                "Share copied text and images seamlessly with the remote Mac",
                                action_btn(
                                    "clip-toggle",
                                    if self.config.sync_clipboard {
                                        "Enabled"
                                    } else {
                                        "Off"
                                    },
                                    self.config.sync_clipboard,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.sync_clipboard = !this.config.sync_clipboard;
                                        this.emit_save(cx);
                                    }),
                                ),
                                true,
                                theme,
                            ))
                            .child(settings_row(
                                "Windows Modifier Mapping",
                                "How Windows keys map to macOS Command when connecting from a PC",
                                seg_group(theme)
                                    .child(seg_btn(
                                        "winmap-super",
                                        "Win -> Command",
                                        self.config.windows_modifier_map
                                            == WindowsModifierMap::SuperToCommand,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.windows_modifier_map =
                                                WindowsModifierMap::SuperToCommand;
                                            this.emit_save(cx);
                                        }),
                                    ))
                                    .child(seg_btn(
                                        "winmap-ctrl",
                                        "Ctrl -> Command",
                                        self.config.windows_modifier_map
                                            == WindowsModifierMap::CtrlToCommand,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.config.windows_modifier_map =
                                                WindowsModifierMap::CtrlToCommand;
                                            this.emit_save(cx);
                                        }),
                                    )),
                                false,
                                theme,
                            )),
                    )
                    // 4. Vault & Cross-Device Sync
                    .child(
                        section_card(theme, "Vault & Cross-Device Sync")
                            .child(settings_row(
                                "Encrypted Vault",
                                if self.vault_unlocked {
                                    "Unlocked — synced across macOS and Windows"
                                } else if self.vault_exists {
                                    "Locked — enter your master passphrase to load saved Macs"
                                } else {
                                    "No vault found in this folder yet"
                                },
                                if self.vault_unlocked {
                                    action_btn(
                                        "settings-lock-vault",
                                        "Lock Vault",
                                        false,
                                        theme,
                                        cx.listener(|_, _, _, cx| {
                                            cx.emit(SettingsEvent::RequestVaultLock);
                                        }),
                                    )
                                    .into_any_element()
                                } else if self.vault_exists {
                                    action_btn(
                                        "settings-unlock-vault",
                                        "Unlock Vault",
                                        true,
                                        theme,
                                        cx.listener(|_, _, _, cx| {
                                            cx.emit(SettingsEvent::RequestVaultUnlockOrSetup);
                                        }),
                                    )
                                    .into_any_element()
                                } else {
                                    div()
                                        .flex()
                                        .items_center()
                                        .gap(px(8.0))
                                        .child(action_btn(
                                            "settings-open-existing-vault",
                                            "Open Existing…",
                                            true,
                                            theme,
                                            cx.listener(|this, _, _, cx| {
                                                this.browse_vault_dir(cx);
                                            }),
                                        ))
                                        .child(action_btn(
                                            "settings-unlock-vault",
                                            "Create Vault",
                                            false,
                                            theme,
                                            cx.listener(|_, _, _, cx| {
                                                cx.emit(SettingsEvent::RequestVaultUnlockOrSetup);
                                            }),
                                        ))
                                        .into_any_element()
                                },
                                true,
                                theme,
                            ))
                            .child(settings_row(
                                "Keychain Auto-Unlock",
                                "Remember vault unlock key in the OS credential store",
                                action_btn(
                                    "settings-keychain-toggle",
                                    if self.config.use_keychain_unlock {
                                        "On"
                                    } else {
                                        "Off"
                                    },
                                    self.config.use_keychain_unlock,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.config.use_keychain_unlock =
                                            !this.config.use_keychain_unlock;
                                        this.emit_save(cx);
                                    }),
                                ),
                                false,
                                theme,
                            ))
                            .child(
                                div()
                                    .pt(px(10.0))
                                    .border_t_1()
                                    .border_color(theme.border_subtle)
                                    .flex()
                                    .flex_col()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .text_size(px(12.5))
                                            .text_color(theme.text_primary)
                                            .child("Sync Folder Path"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child("Point to iCloud Drive, OneDrive, Dropbox, Syncthing, or a Git folder"),
                                    )
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .id("settings-vault-dir")
                                                    .flex_1()
                                                    .min_w_0()
                                                    .on_mouse_down(
                                                        gpui::MouseButton::Left,
                                                        cx.listener(|this, _, window, cx| {
                                                            this.focus_handle.focus(window, cx);
                                                            this.editing_vault_dir = true;
                                                            cx.notify();
                                                        }),
                                                    )
                                                    .child(self.vault_dir_field.render(
                                                        "Path to synced vault directory",
                                                        self.editing_vault_dir,
                                                        theme,
                                                    )),
                                            )
                                            .child(action_btn(
                                                "settings-vault-browse",
                                                "Browse…",
                                                false,
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.browse_vault_dir(cx);
                                                }),
                                            ))
                                            .child(action_btn(
                                                "settings-vault-apply",
                                                "Apply",
                                                false,
                                                theme,
                                                cx.listener(|this, _, _, cx| {
                                                    this.apply_vault_dir(cx);
                                                }),
                                            )),
                                    ),
                            )
                            .when_some(self.status_note.clone(), |el, note| {
                                el.child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.text_secondary)
                                        .child(SharedString::from(note)),
                                )
                            }),
                    )
                    // 5. Updates
                    .child(self.render_updates_card(cx))
                    // 6. Diagnostics & Logging
                    .child(
                        section_card(theme, "Diagnostics & Logging").child(settings_row(
                            "Log & Profile Folder",
                            &log_dir_str,
                            action_btn(
                                "settings-open-logs",
                                "Open Folder",
                                false,
                                theme,
                                cx.listener(|_, _, _, _| {
                                    crate::screen_view::open_logs_folder();
                                }),
                            ),
                            true,
                            theme,
                        )),
                    ),
            )
    }
}

fn section_card(theme: &Theme, title: &'static str) -> gpui::Div {
    div()
        .p(px(18.0))
        .rounded(px(13.0))
        .bg(theme.card_bg)
        .border_1()
        .border_color(theme.border)
        .flex()
        .flex_col()
        .gap(px(10.0))
        .child(
            div()
                .text_size(px(13.0))
                .text_color(theme.text_primary)
                .child(title),
        )
}

fn settings_row(
    title: &str,
    subtitle: &str,
    control: impl IntoElement,
    first: bool,
    theme: &Theme,
) -> impl IntoElement {
    div()
        .when(!first, |el| {
            el.pt(px(10.0))
                .border_t_1()
                .border_color(theme.border_subtle)
        })
        .flex()
        .items_center()
        .justify_between()
        .gap(px(14.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(2.0))
                .child(
                    div()
                        .text_size(px(12.5))
                        .text_color(theme.text_primary)
                        .child(SharedString::from(title.to_string())),
                )
                .child(
                    div()
                        .text_size(px(11.0))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(subtitle.to_string())),
                ),
        )
        .child(control)
}

fn seg_group(theme: &Theme) -> gpui::Div {
    div()
        .flex_shrink_0()
        .p(px(2.0))
        .rounded(px(8.0))
        .bg(theme.chrome_bg)
        .border_1()
        .border_color(theme.border_subtle)
        .flex()
        .items_center()
}

fn seg_btn<F>(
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
            theme.card_bg
        } else {
            gpui::transparent_black()
        })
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

fn action_btn<F>(
    id: &'static str,
    label: &'static str,
    accent: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .flex_shrink_0()
        .px(px(11.0))
        .py(px(5.0))
        .rounded(px(8.0))
        .bg(if accent {
            theme.accent_soft
        } else {
            theme.surface_bg
        })
        .border_1()
        .border_color(if accent { theme.accent } else { theme.border })
        .text_size(px(12.0))
        .text_color(if accent {
            theme.accent
        } else {
            theme.text_primary
        })
        .cursor_pointer()
        .hover(|s| s.bg(theme.card_hover_bg))
        .on_click(on_click)
        .child(label)
}
