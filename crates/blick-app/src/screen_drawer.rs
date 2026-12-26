//! Right-side Overlay Controls & Diagnostics Drawer for [`ScreenView`].
//!
//! Floats cleanly over the right edge of the remote Mac canvas so opening Controls or
//! Diagnostics never triggers a virtual display resize on the remote Mac.

use blick_rfb::x11;
use blick_vault::{LocalAppConfig, ScalingMode};
use gpui::{App, ClipboardItem, Context, MouseButton, SharedString, Window, div, prelude::*, px};

use super::{DrawerTab, ScreenView, ScreenViewEvent, short_keyboard_source_label};
use crate::theme::Theme;

/// Open Blick's local config/logs folder in Finder (macOS) or Explorer (Windows).
pub fn open_logs_folder() {
    let dir = LocalAppConfig::config_dir();
    if let Ok(meta) = std::fs::symlink_metadata(&dir) {
        if meta.file_type().is_symlink() || !meta.is_dir() {
            return;
        }
    } else if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("/usr/bin/open")
            .arg(&dir)
            .spawn();
    }
    #[cfg(target_os = "windows")]
    {
        let explorer = std::env::var_os("SystemRoot")
            .map(std::path::PathBuf::from)
            .filter(|p| p.is_absolute())
            .unwrap_or_else(|| std::path::PathBuf::from(r"C:\Windows"))
            .join("explorer.exe");
        let _ = std::process::Command::new(explorer).arg(&dir).spawn();
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(&dir).spawn();
    }
}

impl ScreenView {
    pub(super) fn push_diag_event(&mut self, msg: impl Into<String>) {
        let now = blick_vault::now_millis() / 1000;
        let secs = now % 60;
        let mins = (now / 60) % 60;
        let hrs = (now / 3600) % 24;
        self.recent_events
            .push_front(format!("{hrs:02}:{mins:02}:{secs:02}  {}", msg.into()));
        while self.recent_events.len() > 16 {
            self.recent_events.pop_back();
        }
    }

    fn build_diagnostic_snapshot(&self) -> String {
        let proto = if self.apple_889 {
            "RFB 003.889 (Apple)"
        } else {
            "RFB 003.008"
        };
        let security = if let Some(ref fp) = self.host_rsa_fingerprint {
            format!(
                "RSA-SRP Type 33 (AES-128-CBC+SHA1, pin={})",
                blick_rfb::short_rsa_fingerprint(fp)
            )
        } else if self.encrypted {
            "Encrypted (AES-128-CBC+SHA1)".to_string()
        } else if self.ssh_tunnel_cfg.is_some() {
            "SSH Tunnel".to_string()
        } else {
            "VNC".to_string()
        };
        let codec = if self.hp_active {
            self.hp_codec.map(|c| c.label()).unwrap_or("SRTP Video")
        } else {
            self.stats.encoding
        };
        let presenter = self.presenter_label();
        let kb = self
            .remote_keyboard_source
            .as_deref()
            .unwrap_or("unknown");
        let telem = self
            .session
            .as_ref()
            .map(|s| s.profiler().live_telemetry())
            .unwrap_or_default();
        let pipeline_str = if telem.decode_us > 0 || telem.present_us > 0 {
            format!(
                "decode={:.2}ms (diff={:.2}ms, write={:.2}ms) | present={:.2}ms | tiles={} | lag={}ms",
                telem.decode_us as f64 / 1000.0,
                telem.nv12_diff_us as f64 / 1000.0,
                telem.tile_write_us as f64 / 1000.0,
                telem.present_us as f64 / 1000.0,
                telem.dirty_tiles,
                telem.lag_ms,
            )
        } else {
            "idle".to_string()
        };

        format!(
            "Blick Diagnostic Snapshot ({os}/{arch})\n\
             Host: {host} | Protocol: {proto} | Security: {security}\n\
             Display: {w}x{h} (@{d:.1}x) | Virtual={vd} (streams={streams}) | HDR={hdr}\n\
             Stream: {codec} | {fps} fps | Presenter: {presenter}\n\
             Pipeline: {pipeline_str}\n\
             Audio: muted={muted} | Keyboard: {kb} | Capture={cap} | FileCopy={fc}",
            os = std::env::consts::OS,
            arch = std::env::consts::ARCH,
            host = self.host_label(),
            w = self.fb_width,
            h = self.fb_height,
            d = self.display_density,
            vd = self.on_virtual_display,
            streams = self.hp_video_streams,
            hdr = self.hp_hdr_active,
            fps = self.stats.fps,
            muted = self.audio_muted,
            cap = self.keyboard_capture,
            fc = self.supports_file_copy,
        )
    }

    fn presenter_label(&self) -> &'static str {
        #[cfg(target_os = "macos")]
        {
            if self.edr_active {
                "AVSampleBufferDisplayLayer (10-bit P010 EDR)"
            } else if self.hp_active {
                "VideoToolbox HW + Metal IOSurface"
            } else {
                "NEON NV12 + Metal IOSurface"
            }
        }
        #[cfg(target_os = "windows")]
        {
            if self.hp_active {
                "MF + AVX2 NV12 (D3D11)"
            } else {
                "Dirty-Tile D3D11"
            }
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            "Dirty-Tile GPU"
        }
    }

    pub(super) fn render_controls_drawer(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let is_controls = self.drawer_tab == DrawerTab::Controls;

        div()
            .id("session-drawer-backdrop")
            .absolute()
            .inset_0()
            .occlude()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.special_keys_open = false;
                    this.curtain_message_focused = false;
                    cx.emit(ScreenViewEvent::ToolbarStateChanged);
                    cx.notify();
                    cx.stop_propagation();
                }),
            )
            .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
            .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
            .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
            .on_mouse_move(|_, _, cx| cx.stop_propagation())
            .on_scroll(|_, _, cx| cx.stop_propagation())
            .child(
                div()
                    .id("session-overlay-drawer")
                    .absolute()
                    .top_0()
                    .right_0()
                    .bottom_0()
                    .w(px(336.0))
                    .overflow_hidden()
                    .bg(theme.surface_bg)
                    .border_l_1()
                    .border_color(theme.border)
                    .shadow_lg()
                    .flex()
                    .flex_col()
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    // Drawer header + Controls / Diagnostics tab bar
                    .child(
                        div()
                            .w_full()
                            .min_w_0()
                            .flex_shrink_0()
                            .px(px(14.0))
                            .pt(px(12.0))
                            .pb(px(10.0))
                            .border_b_1()
                            .border_color(theme.border_subtle)
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .max_w(px(260.0))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(13.0))
                                            .text_color(theme.text_primary)
                                            .child(SharedString::from(self.display_name())),
                                    )
                                    .child(
                                        div()
                                            .id("drawer-close-btn")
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
                                                s.bg(theme.tab_hover_bg)
                                                    .text_color(theme.text_primary)
                                            })
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.special_keys_open = false;
                                                this.curtain_message_focused = false;
                                                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                                                cx.notify();
                                            }))
                                            .child("✕"),
                                    ),
                            )
                            // Segmented Controls / Diagnostics tabs
                            .child(
                                div()
                                    .w_full()
                                    .p(px(2.0))
                                    .rounded(px(8.0))
                                    .bg(theme.chrome_bg)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .flex()
                                    .child(seg_tab_btn(
                                        "drawer-tab-controls",
                                        "Controls",
                                        is_controls,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.drawer_tab = DrawerTab::Controls;
                                            cx.notify();
                                        }),
                                    ))
                                    .child(seg_tab_btn(
                                        "drawer-tab-diagnostics",
                                        "Diagnostics",
                                        !is_controls,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.drawer_tab = DrawerTab::Diagnostics;
                                            cx.notify();
                                        }),
                                    )),
                            ),
                    )
                    // Scrollable body (padding lives on an inner container so w_full children
                    // never expand past the drawer's right edge under overflow_y_scroll)
                    .child(
                        div()
                            .id("drawer-scroll-body")
                            .flex_1()
                            .w_full()
                            .min_w_0()
                            .min_h_0()
                            .overflow_y_scroll()
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .p(px(14.0))
                                    .flex()
                                    .flex_col()
                                    .gap(px(14.0))
                                    .child(if is_controls {
                                        self.render_controls_tab(cx).into_any_element()
                                    } else {
                                        self.render_diagnostics_tab(cx).into_any_element()
                                    }),
                            ),
                    ),
            )
    }

    fn render_controls_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let show_display_mode = self.apple_889 && self.supports_virtual_display;
        let show_multi_display = !self.on_virtual_display && self.screens.len() > 1;
        let disp_label: &'static str = match self.selected_display {
            None => "All Displays",
            Some(0) => "Display 1",
            Some(1) => "Display 2",
            Some(2) => "Display 3",
            Some(_) => "Display N",
        };

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(14.0))
            // Display group
            .child(
                div()
                    .w_full()
                    .min_w_0()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(section_heading("DISPLAY", theme))
                    .when(show_display_mode, |el| {
                        el.child(
                            div()
                                .w_full()
                                .p(px(2.0))
                                .rounded(px(8.0))
                                .bg(theme.chrome_bg)
                                .border_1()
                                .border_color(theme.border_subtle)
                                .flex()
                                .child(seg_tab_btn(
                                    "ctrl-mode-virtual",
                                    "Match Window",
                                    self.config.virtual_display,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        if !this.config.virtual_display {
                                            this.toggle_virtual_display(cx);
                                        }
                                    }),
                                ))
                                .child(seg_tab_btn(
                                    "ctrl-mode-physical",
                                    "Mac's Screen",
                                    !self.config.virtual_display,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        if this.config.virtual_display {
                                            this.toggle_virtual_display(cx);
                                        }
                                    }),
                                )),
                        )
                    })
                    .when(show_display_mode && self.config.virtual_display, |el| {
                        el.child(ctrl_row(
                            "Second Display",
                            "Add an extra virtual monitor",
                            toggle_btn(
                                "ctrl-dual-display",
                                if self.config.virtual_display_count >= 2 {
                                    "On"
                                } else {
                                    "Off"
                                },
                                self.config.virtual_display_count >= 2,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    let next = if this.config.virtual_display_count >= 2 {
                                        1
                                    } else {
                                        2
                                    };
                                    this.set_virtual_display_count(next, cx);
                                }),
                            ),
                            theme,
                        ))
                        .when(
                            self.config.virtual_display_count >= 2 || self.hp_video_streams > 1,
                            |row| {
                                row.child(ctrl_row(
                                    "Active Virtual Display",
                                    "Switch view or open second window",
                                    div()
                                        .flex()
                                        .gap(px(4.0))
                                        .child(toggle_btn(
                                            "ctrl-vd-1",
                                            "1",
                                            self.active_virtual_display == 0,
                                            theme,
                                            cx.listener(|this, _, _, cx| {
                                                this.select_virtual_display(0, cx);
                                            }),
                                        ))
                                        .child(toggle_btn(
                                            "ctrl-vd-2",
                                            "2",
                                            self.active_virtual_display == 1,
                                            theme,
                                            cx.listener(|this, _, _, cx| {
                                                this.select_virtual_display(1, cx);
                                            }),
                                        ))
                                        .child(toggle_btn(
                                            "ctrl-vd-win2",
                                            if self.secondary_window.is_some() {
                                                "Focus 2"
                                            } else {
                                                "Window 2"
                                            },
                                            self.secondary_window.is_some(),
                                            theme,
                                            cx.listener(|this, _, _, cx| {
                                                this.open_or_focus_secondary_window(cx);
                                            }),
                                        )),
                                    theme,
                                ))
                            },
                        )
                        .when(cfg!(target_os = "macos"), |row| {
                            row.child(ctrl_row(
                                "HDR Brightness",
                                "Extended dynamic range on Apple XDR",
                                toggle_btn(
                                    "ctrl-hdr-toggle",
                                    if self.hp_hdr_active || self.config.hdr {
                                        "On"
                                    } else {
                                        "Off"
                                    },
                                    self.hp_hdr_active || self.config.hdr,
                                    theme,
                                    cx.listener(|this, _, _, cx| this.toggle_hdr(cx)),
                                ),
                                theme,
                            ))
                        })
                    })
                    .when(show_multi_display, |el| {
                        el.child(ctrl_row(
                            "Active Monitor",
                            "Cycle physical displays",
                            toggle_btn(
                                "ctrl-disp-cycle",
                                disp_label,
                                self.selected_display.is_some(),
                                theme,
                                cx.listener(|this, _, _, cx| this.cycle_display(cx)),
                            ),
                            theme,
                        ))
                    })
                    .child(ctrl_row(
                        "Scaling",
                        "Fit window or keep native pixels",
                        div()
                            .flex()
                            .gap(px(4.0))
                            .child(toggle_btn(
                                "ctrl-scale-fit",
                                "Fit",
                                self.scaling == ScalingMode::Fit,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    if this.scaling != ScalingMode::Fit {
                                        this.toggle_scaling(cx);
                                    }
                                }),
                            ))
                            .child(toggle_btn(
                                "ctrl-scale-1to1",
                                "1:1",
                                self.scaling == ScalingMode::Native,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    if this.scaling != ScalingMode::Native {
                                        this.toggle_scaling(cx);
                                    }
                                }),
                            )),
                        theme,
                    ))
                    .when(!self.hp_active, |el| {
                        el.child(ctrl_row(
                            "Picture Quality",
                            "Adjust bandwidth vs sharpness",
                            toggle_btn(
                                "ctrl-quality",
                                self.quality.label(),
                                false,
                                theme,
                                cx.listener(|this, _, _, cx| this.cycle_quality(cx)),
                            ),
                            theme,
                        ))
                    }),
            )
            // Input & Privacy group
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(section_heading("INPUT & PRIVACY", theme))
                    .child(ctrl_row(
                        "Capture Shortcuts",
                        "Send system shortcuts to Mac",
                        toggle_btn(
                            "ctrl-capture",
                            if self.keyboard_capture { "On" } else { "Off" },
                            self.keyboard_capture,
                            theme,
                            cx.listener(|this, _, _, cx| this.toggle_keyboard_capture(cx)),
                        ),
                        theme,
                    ))
                    .when(self.hp_active, |el| {
                        el.child(ctrl_row(
                            "Sound",
                            "Play remote Mac audio here",
                            toggle_btn(
                                "ctrl-audio",
                                if self.audio_muted { "Muted" } else { "On" },
                                !self.audio_muted,
                                theme,
                                cx.listener(|this, _, _, cx| this.toggle_audio_mute(cx)),
                            ),
                            theme,
                        ))
                    })
                    .child(ctrl_row(
                        "View Only",
                        "Disable keyboard and pointer input",
                        toggle_btn(
                            "ctrl-observe",
                            if self.observe_only { "On" } else { "Off" },
                            self.observe_only,
                            theme,
                            cx.listener(|this, _, _, cx| this.toggle_observe_only(cx)),
                        ),
                        theme,
                    ))
                    .when(
                        self.observe_only && self.apple_889 && self.supports_assist_cursor,
                        |el| {
                            el.child(ctrl_row(
                                "Assist Pointer",
                                "Highlight cursor while observing",
                                toggle_btn(
                                    "ctrl-assist-cursor",
                                    if self.assist_cursor_enabled {
                                        "On"
                                    } else {
                                        "Off"
                                    },
                                    self.assist_cursor_enabled,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.assist_cursor_enabled = !this.assist_cursor_enabled;
                                        if !this.assist_cursor_enabled && this.assist_cursor_active
                                        {
                                            this.assist_cursor_active = false;
                                            if let Some(ref s) = this.session {
                                                s.send_assist_cursor(false, 0, 0, 0);
                                            }
                                        }
                                        cx.notify();
                                    }),
                                ),
                                theme,
                            ))
                        },
                    )
                    .child(ctrl_row(
                        "Privacy Curtain",
                        if self.apple_889 && self.supports_curtain {
                            "Hide the Mac's physical screen"
                        } else {
                            "Blank local preview"
                        },
                        toggle_btn(
                            "ctrl-curtain",
                            if self.server_curtain_active || self.curtain_active {
                                "On"
                            } else {
                                "Off"
                            },
                            self.server_curtain_active || self.curtain_active,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.special_keys_open = false;
                                this.toggle_curtain(cx);
                                cx.emit(ScreenViewEvent::ToolbarStateChanged);
                            }),
                        ),
                        theme,
                    ))
                    .when(self.can_use_server_curtain(), |el| {
                        el.child(
                            div()
                                .id("ctrl-curtain-msg-box")
                                .p(px(9.0))
                                .rounded(px(9.0))
                                .bg(theme.card_bg)
                                .border_1()
                                .border_color(theme.border_subtle)
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, window, cx| {
                                        this.focus_handle.focus(window, cx);
                                        this.curtain_message_focused = true;
                                        cx.notify();
                                        cx.stop_propagation();
                                    }),
                                )
                                .child(
                                    div()
                                        .text_size(px(10.5))
                                        .text_color(theme.text_muted)
                                        .child("Curtain screen message"),
                                )
                                .child(self.curtain_message_field.render(
                                    "Remote session in progress",
                                    self.curtain_message_focused,
                                    theme,
                                )),
                        )
                    })
                    .when_some(self.remote_keyboard_source.clone(), |el, remote_id| {
                        let local_id = crate::macos_hotkeys::current_keyboard_input_source();
                        let can_sync = self.supports_keyboard_sync
                            && !self.observe_only
                            && local_id.as_deref().is_some_and(|l| l != remote_id.as_str());
                        let remote_short = short_keyboard_source_label(&remote_id);
                        el.child(ctrl_row(
                            "Keyboard Layout",
                            &remote_short,
                            div().when_some(
                                if can_sync { local_id } else { None },
                                |row, local_src| {
                                    row.child(toggle_btn(
                                        "ctrl-kb-sync",
                                        "Match Mine",
                                        false,
                                        theme,
                                        cx.listener(move |this, _, _, _cx| {
                                            if let Some(ref session) = this.session {
                                                session.set_keyboard_input_source(
                                                    local_src.clone(),
                                                );
                                            }
                                        }),
                                    ))
                                },
                            ),
                            theme,
                        ))
                    }),
            )
            // Send to Mac shortcuts
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(section_heading("SEND TO MAC", theme))
                    .child(
                        div()
                            .flex()
                            .flex_wrap()
                            .gap(px(5.0))
                            .child(drawer_chord_btn(
                                "sk-spotlight",
                                "Spotlight",
                                &[x11::SUPER_L, 0x20],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-apptab",
                                "Switch App",
                                &[x11::SUPER_L, x11::TAB],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-mission",
                                "Mission Control",
                                &[x11::CONTROL_L, x11::UP],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-forcequit",
                                "Force Quit",
                                &[x11::SUPER_L, x11::ALT_L, x11::ESCAPE],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-lock",
                                "Lock Mac",
                                &[x11::CONTROL_L, x11::SUPER_L, b'q' as u32],
                                theme,
                                cx,
                            ))
                            .child(toggle_btn(
                                "sk-clip",
                                "Paste Clipboard",
                                false,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    this.sync_local_clipboard_to_remote(cx, true);
                                    this.special_keys_open = false;
                                    cx.emit(ScreenViewEvent::ToolbarStateChanged);
                                    cx.notify();
                                }),
                            ))
                            .child(drawer_chord_btn(
                                "sk-vol-mute",
                                "Mute",
                                &[x11::XF86_AUDIO_MUTE],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-vol-down",
                                "Vol −",
                                &[x11::XF86_AUDIO_LOWER_VOLUME],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-vol-up",
                                "Vol +",
                                &[x11::XF86_AUDIO_RAISE_VOLUME],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-media-play",
                                "Play/Pause",
                                &[x11::XF86_AUDIO_PLAY],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-bright-down",
                                "Bright −",
                                &[x11::XF86_MON_BRIGHTNESS_DOWN],
                                theme,
                                cx,
                            ))
                            .child(drawer_chord_btn(
                                "sk-bright-up",
                                "Bright +",
                                &[x11::XF86_MON_BRIGHTNESS_UP],
                                theme,
                                cx,
                            )),
                    ),
            )
            // Session actions
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(section_heading("SESSION", theme))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .when(!self._is_standalone_window, |el| {
                                el.child(
                                    div().flex_1().child(full_width_btn(
                                        "ctrl-popout",
                                        "Separate Window",
                                        false,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.special_keys_open = false;
                                            cx.emit(ScreenViewEvent::ToolbarStateChanged);
                                            this.emit_pop_out(cx);
                                        }),
                                    )),
                                )
                            })
                            .child(
                                div().flex_1().child(full_width_btn(
                                    "ctrl-reconnect",
                                    "Reconnect",
                                    false,
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.special_keys_open = false;
                                        cx.emit(ScreenViewEvent::ToolbarStateChanged);
                                        this.reconnect(cx);
                                    }),
                                )),
                            ),
                    )
                    .child(full_width_btn(
                        "ctrl-disconnect",
                        "Disconnect",
                        true,
                        theme,
                        cx.listener(|_, _, _, cx| {
                            cx.emit(ScreenViewEvent::CloseRequested);
                        }),
                    )),
            )
    }

    fn render_diagnostics_tab(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let prof_on = self
            .session
            .as_ref()
            .is_some_and(|s| s.profiler().is_enabled());

        let proto = if self.apple_889 {
            "RFB 003.889"
        } else {
            "RFB 003.008"
        };
        let auth_label = if self.host_rsa_fingerprint.is_some() {
            "RSA-SRP (Type 33)"
        } else if self.encrypted {
            "Apple SRP / DH"
        } else if self.ssh_tunnel_cfg.is_some() {
            "SSH Tunnel"
        } else {
            "VNC Auth"
        };
        let cipher_label = if self.encrypted {
            "AES-128-CBC + SHA-1"
        } else if self.ssh_tunnel_cfg.is_some() {
            "SSH Transport"
        } else {
            "Plaintext"
        };
        let rsa_short = self
            .host_rsa_fingerprint
            .as_deref()
            .map(blick_rfb::short_rsa_fingerprint)
            .unwrap_or_else(|| "—".to_string());

        let transport_label = if self.hp_active {
            "SRTP UDP"
        } else {
            "RFB TCP"
        };
        let codec_label = if self.hp_active {
            let base = self.hp_codec.map(|c| c.label()).unwrap_or("Video");
            if self.hp_hdr_active {
                format!("{base} · 10-bit HDR")
            } else {
                base.to_string()
            }
        } else {
            self.stats.encoding.to_string()
        };
        let res_label = format!(
            "{}×{} ({:.0}×)",
            self.fb_width, self.fb_height, self.display_density
        );
        let audio_label = if !self.hp_active {
            "Inactive (Standard RFB)"
        } else if self.audio_muted {
            "AAC-ELD 48 kHz (Muted)"
        } else {
            "AAC-ELD 48 kHz Stereo"
        };
        let audio_backend = if cfg!(target_os = "macos") {
            "CoreAudio AudioQueue"
        } else if cfg!(target_os = "windows") {
            "WASAPI Shared"
        } else {
            "None"
        };
        let kb_label = self
            .remote_keyboard_source
            .as_deref()
            .map(short_keyboard_source_label)
            .unwrap_or_else(|| "Default".to_string());
        let hook_label = if !self.keyboard_capture {
            "Off"
        } else if cfg!(target_os = "macos") {
            "CGS Global Hotkey"
        } else if cfg!(target_os = "windows") {
            "WH_KEYBOARD_LL"
        } else {
            "Active"
        };
        let conn_state_label = match self.connection_state() {
            super::ConnectionState::Connected => "Connected",
            super::ConnectionState::Connecting(_) => "Connecting",
            super::ConnectionState::HostKeyMismatch { .. } => "Host Key Mismatch",
            super::ConnectionState::Error(_) => "Error",
            super::ConnectionState::Disconnected => "Disconnected",
        };
        let telem = self
            .session
            .as_ref()
            .map(|s| s.profiler().live_telemetry())
            .unwrap_or_default();
        let pipeline_timing_label = if telem.decode_us > 0 || telem.present_us > 0 {
            let total_dec_ms = (telem.decode_us + telem.nv12_diff_us + telem.tile_write_us) as f64 / 1000.0;
            let pres_ms = telem.present_us as f64 / 1000.0;
            if telem.dirty_tiles > 0 {
                format!("{total_dec_ms:.1} ms dec · {pres_ms:.1} ms gpu ({} tiles)", telem.dirty_tiles)
            } else {
                format!("{total_dec_ms:.1} ms dec · {pres_ms:.1} ms gpu")
            }
        } else {
            "—".to_string()
        };
        let log_dir_str = LocalAppConfig::config_dir().display().to_string();

        div()
            .w_full()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(14.0))
            // 2x2 KPI grid
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(
                        div()
                            .flex()
                            .gap(px(7.0))
                            .child(kpi_card(
                                "FRAME RATE",
                                format!("{} fps", self.stats.fps),
                                if self.hp_active {
                                    "60 fps target"
                                } else {
                                    self.stats.encoding
                                },
                                theme,
                            ))
                            .child(kpi_card(
                                "RESOLUTION",
                                format!("{}×{}", self.fb_width, self.fb_height),
                                format!(
                                    "{:.0}× · {}",
                                    self.display_density,
                                    if self.on_virtual_display {
                                        "Virtual"
                                    } else {
                                        "Physical"
                                    }
                                ),
                                theme,
                            )),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(7.0))
                            .child(kpi_card("PROTOCOL", proto.to_string(), transport_label, theme))
                            .child(kpi_card("SECURITY", auth_label.to_string(), cipher_label, theme)),
                    ),
            )
            // Protocol & Security
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(section_heading("PROTOCOL & SECURITY", theme))
                    .child(
                        kv_card(theme)
                            .child(kv_row("State", conn_state_label, theme))
                            .child(kv_row("Endpoint", self.host_label(), theme))
                            .child(kv_row("RFB", proto, theme))
                            .child(kv_row("Auth", auth_label, theme))
                            .child(kv_row("Cipher", cipher_label, theme))
                            .child(kv_row("RSA Host Key", rsa_short, theme)),
                    ),
            )
            // Video & Render Pipeline
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(section_heading("VIDEO & RENDER PIPELINE", theme))
                    .child(
                        kv_card(theme)
                            .child(kv_row("Transport", transport_label, theme))
                            .child(kv_row("Codec", codec_label, theme))
                            .child(kv_row("Presenter", self.presenter_label(), theme))
                            .child(kv_row("Pipeline", pipeline_timing_label, theme))
                            .child(kv_row("Resolution", res_label, theme))
                            .child(kv_row(
                                "Streams",
                                if self.hp_active {
                                    format!("{} video + audio", self.hp_video_streams)
                                } else {
                                    "1 RFB framebuffer".to_string()
                                },
                                theme,
                            )),
                    ),
            )
            // Audio & Input
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .child(section_heading("AUDIO & INPUT", theme))
                    .child(
                        kv_card(theme)
                            .child(kv_row("Audio", audio_label, theme))
                            .child(kv_row("Output", audio_backend, theme))
                            .child(kv_row("Keyboard", kb_label, theme))
                            .child(kv_row("Key Hook", hook_label, theme))
                            .child(kv_row(
                                "FileCopy",
                                if self.supports_file_copy {
                                    "RFB 0x22 (32 KiB)"
                                } else {
                                    "Unavailable"
                                },
                                theme,
                            )),
                    ),
            )
            // 1-Click Debug Tools
            .child(
                div()
                    .flex()
                    .flex_col()
                    .gap(px(7.0))
                    .child(section_heading("DEBUG TOOLS", theme))
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(div().flex_1().child(full_width_btn(
                                "diag-profiler-toggle",
                                if prof_on {
                                    "Stop Profiler"
                                } else {
                                    "Record Profile"
                                },
                                prof_on,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    if let Some(ref s) = this.session {
                                        let p = s.profiler();
                                        if p.is_enabled() {
                                            p.stop_recording();
                                            let path = p.summary_path().display().to_string();
                                            cx.write_to_clipboard(ClipboardItem::new_string(
                                                path.clone(),
                                            ));
                                            this.push_diag_event(
                                                "Profiler flushed -> latest-summary.txt",
                                            );
                                            this.diag_feedback =
                                                Some("Saved summary (path copied)".to_string());
                                        } else {
                                            p.start_recording();
                                            p.milestone(
                                                "profile_recording_started",
                                                format!(
                                                    "{}x{} (@{:.0}x) hp={} codec={} presenter={}",
                                                    this.fb_width,
                                                    this.fb_height,
                                                    this.display_density,
                                                    this.hp_active,
                                                    this.hp_codec
                                                        .map(|c| c.label())
                                                        .unwrap_or(this.stats.encoding),
                                                    this.presenter_label(),
                                                ),
                                            );
                                            this.push_diag_event(
                                                "Profiler recording -> latest.jsonl",
                                            );
                                            this.diag_feedback =
                                                Some("Recording latest.jsonl".to_string());
                                        }
                                        cx.emit(ScreenViewEvent::ToolbarStateChanged);
                                        cx.notify();
                                    }
                                }),
                            )))
                            .child(div().flex_1().child(full_width_btn(
                                "diag-copy-snapshot",
                                "Copy Snapshot",
                                false,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    let snap = this.build_diagnostic_snapshot();
                                    cx.write_to_clipboard(ClipboardItem::new_string(snap));
                                    this.diag_feedback =
                                        Some("Diagnostic snapshot copied".to_string());
                                    cx.notify();
                                }),
                            ))),
                    )
                    .child(
                        div()
                            .flex()
                            .gap(px(6.0))
                            .child(div().flex_1().child(full_width_btn(
                                "diag-refresh-screen",
                                "Refresh Screen",
                                false,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    if let Some(ref s) = this.session {
                                        s.request_full_refresh();
                                    }
                                    this.push_diag_event("Requested full framebuffer refresh");
                                    this.diag_feedback = Some("Refresh requested".to_string());
                                    cx.notify();
                                }),
                            )))
                            .child(div().flex_1().child(full_width_btn(
                                "diag-open-logs",
                                "Open Logs Folder",
                                false,
                                theme,
                                cx.listener(|this, _, _, cx| {
                                    open_logs_folder();
                                    this.diag_feedback = Some("Opened logs folder".to_string());
                                    cx.notify();
                                }),
                            ))),
                    )
                    .when(self.apple_889 && self.config.virtual_display, |el| {
                        el.child(full_width_btn(
                            "diag-toggle-hp",
                            if self.hp_active || self.config.high_performance {
                                "Switch to Standard RFB (TCP)"
                            } else {
                                "Enable 60 fps Video Stream (UDP)"
                            },
                            false,
                            theme,
                            cx.listener(|this, _, _, cx| {
                                this.toggle_high_performance(cx);
                            }),
                        ))
                    })
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(theme.text_muted)
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .child(SharedString::from(log_dir_str)),
                    )
                    .when_some(self.diag_feedback.clone(), |el, msg| {
                        el.child(
                            div()
                                .text_size(px(11.0))
                                .text_color(theme.accent)
                                .child(SharedString::from(msg)),
                        )
                    }),
            )
            // Recent Session Events
            .when(!self.recent_events.is_empty(), |el| {
                el.child(
                    div()
                        .flex()
                        .flex_col()
                        .gap(px(6.0))
                        .child(section_heading("RECENT EVENTS", theme))
                        .child(
                            div()
                                .p(px(9.0))
                                .rounded(px(9.0))
                                .bg(theme.input_bg)
                                .border_1()
                                .border_color(theme.border_subtle)
                                .flex()
                                .flex_col()
                                .gap(px(4.0))
                                .children(self.recent_events.iter().take(10).map(|line| {
                                    div()
                                        .overflow_hidden()
                                        .whitespace_nowrap()
                                        .truncate()
                                        .text_size(px(10.5))
                                        .text_color(theme.text_secondary)
                                        .child(SharedString::from(line.clone()))
                                })),
                        ),
                )
            })
    }
}

fn section_heading(title: &'static str, theme: &Theme) -> impl IntoElement {
    div()
        .text_size(px(10.0))
        .text_color(theme.text_muted)
        .child(title)
}

fn seg_tab_btn<F>(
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

fn ctrl_row(
    title: &str,
    subtitle: &str,
    control: impl IntoElement,
    theme: &Theme,
) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(9.0))
        .bg(theme.card_bg)
        .border_1()
        .border_color(theme.border_subtle)
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .flex_1()
                .min_w_0()
                .flex()
                .flex_col()
                .gap(px(1.0))
                .child(
                    div()
                        .text_size(px(12.0))
                        .text_color(theme.text_primary)
                        .child(SharedString::from(title.to_string())),
                )
                .child(
                    div()
                        .text_size(px(10.5))
                        .text_color(theme.text_muted)
                        .child(SharedString::from(subtitle.to_string())),
                ),
        )
        .child(control)
}

fn toggle_btn<F>(
    id: &'static str,
    label: impl Into<SharedString>,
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
        .rounded(px(7.0))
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
        .text_size(px(11.5))
        .text_color(if active {
            theme.accent
        } else {
            theme.text_secondary
        })
        .cursor_pointer()
        .hover(|s| s.bg(theme.card_hover_bg).text_color(theme.text_primary))
        .on_click(on_click)
        .child(label.into())
}

fn full_width_btn<F>(
    id: &'static str,
    label: &'static str,
    danger: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .w_full()
        .py(px(6.0))
        .px(px(10.0))
        .rounded(px(8.0))
        .bg(if danger {
            theme.danger_soft
        } else {
            theme.card_bg
        })
        .border_1()
        .border_color(if danger {
            theme.status_error
        } else {
            theme.border
        })
        .flex()
        .items_center()
        .justify_center()
        .text_size(px(12.0))
        .text_color(if danger {
            theme.status_error
        } else {
            theme.text_primary
        })
        .cursor_pointer()
        .hover(|s| {
            if danger {
                s.bg(theme.status_error).text_color(gpui::white())
            } else {
                s.bg(theme.card_hover_bg)
            }
        })
        .on_click(on_click)
        .child(label)
}

fn drawer_chord_btn(
    id: &'static str,
    label: &'static str,
    keys: &'static [u32],
    theme: &Theme,
    cx: &mut Context<ScreenView>,
) -> impl IntoElement {
    toggle_btn(
        id,
        label,
        false,
        theme,
        cx.listener(move |this, _, _, cx| {
            this.send_chord(keys);
            this.special_keys_open = false;
            cx.emit(ScreenViewEvent::ToolbarStateChanged);
            cx.notify();
        }),
    )
}

fn kpi_card(
    label: &'static str,
    value: impl Into<SharedString>,
    sub: impl Into<SharedString>,
    theme: &Theme,
) -> impl IntoElement {
    div()
        .flex_1()
        .min_w_0()
        .p(px(9.0))
        .rounded(px(9.0))
        .bg(theme.card_bg)
        .border_1()
        .border_color(theme.border_subtle)
        .flex()
        .flex_col()
        .gap(px(2.0))
        .child(
            div()
                .text_size(px(9.5))
                .text_color(theme.text_muted)
                .child(label),
        )
        .child(
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(13.0))
                .text_color(theme.text_primary)
                .child(value.into()),
        )
        .child(
            div()
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(10.0))
                .text_color(theme.text_muted)
                .child(sub.into()),
        )
}

fn kv_card(theme: &Theme) -> gpui::Div {
    div()
        .px(px(10.0))
        .py(px(8.0))
        .rounded(px(9.0))
        .bg(theme.card_bg)
        .border_1()
        .border_color(theme.border_subtle)
        .flex()
        .flex_col()
        .gap(px(5.0))
}

fn kv_row(label: &'static str, value: impl Into<SharedString>, theme: &Theme) -> impl IntoElement {
    div()
        .w_full()
        .min_w_0()
        .flex()
        .items_center()
        .justify_between()
        .gap(px(10.0))
        .child(
            div()
                .flex_shrink_0()
                .text_size(px(11.0))
                .text_color(theme.text_muted)
                .child(label),
        )
        .child(
            div()
                .flex_1()
                .min_w_0()
                .text_right()
                .overflow_hidden()
                .whitespace_nowrap()
                .truncate()
                .text_size(px(11.0))
                .text_color(theme.text_primary)
                .child(value.into()),
        )
}
