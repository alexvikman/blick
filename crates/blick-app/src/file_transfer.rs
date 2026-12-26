//! Interactive File Transfer modal supporting:
//! 1. Native Apple `RFB 003.889` (`0x22`) File Copy over port 5900 (works without SSH,
//!    supports multi-file/folder upload, drag-and-drop, and direct path download)
//! 2. Optional SFTP directory browser over SSH (port 22) when Remote Login is enabled.

use std::path::PathBuf;

use blick_net::{SftpClient, SftpEntry, SshConnectConfig, net_runtime};
use blick_rfb::FileTransferDirection;
use gpui::{
    App, ClipboardItem, Context, Entity, EventEmitter, ExternalPaths, FocusHandle, Focusable,
    FontWeight, KeyDownEvent, MouseButton, PathPromptOptions, SharedString, Subscription, Task,
    Window, div, prelude::*, px, relative,
};

use crate::screen_view::{FileTransferRecord, ScreenView};
use crate::text_input::TextField;
use crate::theme::Theme;

#[derive(Debug, Clone)]
pub enum FileTransferEvent {
    Close,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TransferTab {
    NativeRfb,
    SftpBrowse,
}

enum SftpOpResult {
    Listed {
        path: String,
        entries: Vec<SftpEntry>,
    },
    Uploaded {
        filename: String,
        bytes: u64,
    },
    Downloaded {
        local_path: PathBuf,
        bytes: u64,
    },
    Error(String),
}

pub struct FileTransferModal {
    screen_view: Entity<ScreenView>,
    _screen_obs: Subscription,
    ssh_cfg: SshConnectConfig,
    host_label: String,
    theme: Theme,
    focus_handle: FocusHandle,
    active_tab: TransferTab,
    // Native RFB 003.889 (port 5900) transfer state
    rfb_dest_dir: String,
    local_download_dir: PathBuf,
    download_path_input: TextField,
    download_input_focused: bool,
    // Optional SFTP browser state (lazily connected)
    sftp_started: bool,
    current_path: String,
    entries: Vec<SftpEntry>,
    busy: bool,
    status: String,
    error: Option<String>,
    error_copied: bool,
    _op_task: Option<Task<()>>,
}

impl EventEmitter<FileTransferEvent> for FileTransferModal {}

impl Focusable for FileTransferModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl FileTransferModal {
    pub fn new(
        host_label: String,
        screen_view: Entity<ScreenView>,
        ssh_cfg: SshConnectConfig,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let supports_rfb = screen_view.read(cx).supports_file_copy();
        let active_tab = if supports_rfb {
            TransferTab::NativeRfb
        } else {
            TransferTab::SftpBrowse
        };
        let screen_obs = cx.observe(&screen_view, |_, _, cx| cx.notify());

        let mut modal = Self {
            screen_view,
            _screen_obs: screen_obs,
            ssh_cfg,
            host_label,
            theme,
            focus_handle,
            active_tab,
            rfb_dest_dir: "~/Desktop".to_string(),
            local_download_dir: dirs::download_dir().unwrap_or_else(|| PathBuf::from(".")),
            download_path_input: TextField::new(false),
            download_input_focused: false,
            sftp_started: false,
            current_path: ".".to_string(),
            entries: Vec::new(),
            busy: false,
            status: "Idle".to_string(),
            error: None,
            error_copied: false,
            _op_task: None,
        };
        if active_tab == TransferTab::SftpBrowse {
            modal.ensure_sftp_loaded(cx);
        }
        modal
    }

    fn switch_tab(&mut self, tab: TransferTab, cx: &mut Context<Self>) {
        self.active_tab = tab;
        if tab == TransferTab::SftpBrowse {
            self.download_input_focused = false;
            self.ensure_sftp_loaded(cx);
        }
        cx.notify();
    }

    fn ensure_sftp_loaded(&mut self, cx: &mut Context<Self>) {
        if !self.sftp_started {
            self.sftp_started = true;
            self.load_dir(".", cx);
        }
    }

    fn prompt_rfb_upload(&mut self, folders: bool, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: !folders,
            directories: folders,
            multiple: true,
            prompt: Some(
                if folders {
                    "Select folder(s) to send to the remote Mac"
                } else {
                    "Select file(s) to send to the remote Mac"
                }
                .into(),
            ),
        });
        let dest = self.rfb_dest_dir.clone();
        let screen = self.screen_view.clone();
        let task = cx.spawn(async move |_weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await {
                cx.update(|cx| {
                    screen.update(cx, |sv, cx| {
                        for p in paths {
                            sv.upload_local_path(p, dest.clone(), cx);
                        }
                    });
                });
            }
        });
        self._op_task = Some(task);
    }

    fn prompt_local_download_dir(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose local folder for downloaded files".into()),
        });
        let task = cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(dir) = paths.into_iter().next()
            {
                cx.update(|cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.local_download_dir = dir;
                            cx.notify();
                        });
                    }
                });
            }
        });
        self._op_task = Some(task);
    }

    fn start_rfb_download(&mut self, cx: &mut Context<Self>) {
        let remote = self.download_path_input.text().trim().to_string();
        if remote.is_empty() {
            return;
        }
        let local_dir = self.local_download_dir.clone();
        self.screen_view.update(cx, |sv, cx| {
            sv.download_remote_path(remote, local_dir, cx);
        });
        self.download_path_input = TextField::new(false);
        cx.notify();
    }

    fn on_external_drop(
        &mut self,
        paths: &ExternalPaths,
        _window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let dest = self.rfb_dest_dir.clone();
        self.screen_view.update(cx, |sv, cx| {
            if sv.supports_file_copy() {
                for p in paths.paths() {
                    sv.upload_local_path(p.clone(), dest.clone(), cx);
                }
            }
        });
        cx.notify();
    }

    fn load_dir(&mut self, target: &str, cx: &mut Context<Self>) {
        self.busy = true;
        self.error = None;
        self.error_copied = false;
        self.status = format!("Listing {target}…");
        let cfg = self.ssh_cfg.clone();
        let path_owned = target.to_string();

        let (tx, rx) = tokio::sync::oneshot::channel::<SftpOpResult>();
        net_runtime().spawn(async move {
            let res = async {
                let mut client = SftpClient::connect(&cfg).await?;
                let resolved = client.realpath(&path_owned).await?;
                let entries = client.list_dir(&resolved).await?;
                Ok::<_, blick_net::NetError>((resolved, entries))
            }
            .await;
            let _ = tx.send(match res {
                Ok((path, entries)) => SftpOpResult::Listed { path, entries },
                Err(err) => SftpOpResult::Error(err.to_string()),
            });
        });
        self.await_op(rx, cx);
        cx.notify();
    }

    fn upload_local_file_sftp(&mut self, local_path: PathBuf, cx: &mut Context<Self>) {
        let filename = local_path
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| "upload.bin".to_string());
        let remote_path = if self.current_path.ends_with('/') {
            format!("{}{filename}", self.current_path)
        } else {
            format!("{}/{filename}", self.current_path)
        };
        self.busy = true;
        self.error = None;
        self.error_copied = false;
        self.status = format!("Uploading {filename}…");

        let cfg = self.ssh_cfg.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<SftpOpResult>();
        net_runtime().spawn(async move {
            let res = async {
                let mut client = SftpClient::connect(&cfg).await?;
                let bytes = client.upload_file(&local_path, &remote_path).await?;
                Ok::<_, blick_net::NetError>(bytes)
            }
            .await;
            let _ = tx.send(match res {
                Ok(bytes) => SftpOpResult::Uploaded { filename, bytes },
                Err(err) => SftpOpResult::Error(err.to_string()),
            });
        });
        self.await_op(rx, cx);
        cx.notify();
    }

    fn download_entry_sftp(&mut self, entry: &SftpEntry, cx: &mut Context<Self>) {
        let safe_name = match blick_rfb::file_copy::validate_single_component(&entry.name) {
            Ok(name) => name,
            Err(err) => {
                self.error = Some(err.to_string());
                self.status = "Download blocked".to_string();
                cx.notify();
                return;
            }
        };
        let local_dir = self.local_download_dir.clone();
        let local_path = blick_rfb::file_copy::unique_dest_path(&local_dir, safe_name);
        let remote_path = entry.full_path.clone();

        self.busy = true;
        self.error = None;
        self.error_copied = false;
        self.status = format!("Downloading {}…", entry.name);

        let cfg = self.ssh_cfg.clone();
        let (tx, rx) = tokio::sync::oneshot::channel::<SftpOpResult>();
        net_runtime().spawn(async move {
            let res = async {
                let mut client = SftpClient::connect(&cfg).await?;
                let bytes = client.download_file(&remote_path, &local_path).await?;
                Ok::<_, blick_net::NetError>((local_path, bytes))
            }
            .await;
            let _ = tx.send(match res {
                Ok((local_path, bytes)) => SftpOpResult::Downloaded { local_path, bytes },
                Err(err) => SftpOpResult::Error(err.to_string()),
            });
        });
        self.await_op(rx, cx);
        cx.notify();
    }

    fn await_op(
        &mut self,
        rx: tokio::sync::oneshot::Receiver<SftpOpResult>,
        cx: &mut Context<Self>,
    ) {
        let task = cx.spawn(async move |weak, cx| {
            let Ok(result) = rx.await else {
                return;
            };
            cx.update(|cx| {
                let Some(entity) = weak.upgrade() else {
                    return;
                };
                entity.update(cx, |this, cx| {
                    this.busy = false;
                    match result {
                        SftpOpResult::Listed { path, entries } => {
                            this.current_path = path;
                            this.status = format!("{} items", entries.len());
                            this.entries = entries;
                        }
                        SftpOpResult::Uploaded { filename, bytes } => {
                            this.status = format!("Uploaded {filename} ({bytes} bytes)");
                            let cur = this.current_path.clone();
                            this.load_dir(&cur, cx);
                            return;
                        }
                        SftpOpResult::Downloaded { local_path, bytes } => {
                            this.status = format!(
                                "Saved to {} ({bytes} bytes)",
                                local_path.display()
                            );
                        }
                        SftpOpResult::Error(err) => {
                            this.error = Some(err);
                            this.status = "Transfer error".to_string();
                        }
                    }
                    cx.notify();
                });
            });
        });
        self._op_task = Some(task);
    }

    fn prompt_sftp_upload(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select a file to upload over SFTP".into()),
        });
        let task = cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(first) = paths.into_iter().next()
            {
                cx.update(|cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.upload_local_file_sftp(first, cx);
                        });
                    }
                });
            }
        });
        self._op_task = Some(task);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        let key = event.keystroke.key.as_str();
        if key == "escape" {
            cx.emit(FileTransferEvent::Close);
            cx.stop_propagation();
            return;
        }
        if self.active_tab == TransferTab::NativeRfb && self.download_input_focused {
            if key == "enter" {
                self.start_rfb_download(cx);
                cx.stop_propagation();
                return;
            }
            if self.download_path_input.handle_key_down(event, cx) {
                cx.notify();
                cx.stop_propagation();
            }
        }
    }

    fn render_native_rfb_tab(
        &self,
        transfers: Vec<FileTransferRecord>,
        supports_rfb: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = &self.theme;
        let has_finished = transfers.iter().any(|r| r.finished);
        let dest_options = [
            ("Desktop", "~/Desktop"),
            ("Downloads", "~/Downloads"),
            ("Documents", "~/Documents"),
            ("Home", "~"),
        ];

        div()
            .flex_1()
            .flex()
            .flex_col()
            .gap(px(12.0))
            .overflow_hidden()
            // Send section
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(theme.input_bg)
                    .border_1()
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
                                    .text_size(px(12.5))
                                    .text_color(theme.text_primary)
                                    .child("Send to Mac"),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .child("Or drop files anywhere on the Mac screen"),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(6.0))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .child("Destination:"),
                            )
                            .children(dest_options.into_iter().enumerate().map(|(idx, (label, path))| {
                                let selected = self.rfb_dest_dir == path;
                                let p_owned = path.to_string();
                                div()
                                    .id(("rfb-dest", idx))
                                    .px(px(8.0))
                                    .py(px(3.0))
                                    .rounded(px(5.0))
                                    .bg(if selected {
                                        theme.accent_soft
                                    } else {
                                        theme.card_bg
                                    })
                                    .border_1()
                                    .border_color(if selected {
                                        theme.accent
                                    } else {
                                        theme.border_subtle
                                    })
                                    .text_size(px(11.0))
                                    .text_color(if selected {
                                        theme.text_primary
                                    } else {
                                        theme.text_secondary
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        this.rfb_dest_dir = p_owned.clone();
                                        cx.notify();
                                    }))
                                    .child(label)
                            })),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("rfb-send-files")
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(if supports_rfb {
                                        theme.accent
                                    } else {
                                        theme.tab_hover_bg
                                    })
                                    .text_size(px(12.0))
                                    .text_color(if supports_rfb {
                                        theme.accent_fg
                                    } else {
                                        theme.text_muted
                                    })
                                    .cursor_pointer()
                                    .when(supports_rfb, |el| {
                                        el.on_click(cx.listener(|this, _, _, cx| {
                                            this.prompt_rfb_upload(false, cx);
                                        }))
                                    })
                                    .child("Send Files…"),
                            )
                            .child(
                                div()
                                    .id("rfb-send-folder")
                                    .px(px(12.0))
                                    .py(px(6.0))
                                    .rounded(px(6.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .text_size(px(12.0))
                                    .text_color(if supports_rfb {
                                        theme.text_primary
                                    } else {
                                        theme.text_muted
                                    })
                                    .cursor_pointer()
                                    .when(supports_rfb, |el| {
                                        el.on_click(cx.listener(|this, _, _, cx| {
                                            this.prompt_rfb_upload(true, cx);
                                        }))
                                    })
                                    .child("Send Folder…"),
                            ),
                    ),
            )
            // Download section
            .child(
                div()
                    .p(px(12.0))
                    .rounded(px(10.0))
                    .bg(theme.input_bg)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .flex()
                    .flex_col()
                    .gap(px(8.0))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme.text_primary)
                                    .child("Download from Mac"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .min_w_0()
                                    .child(
                                        div()
                                            .max_w(px(230.0))
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child(SharedString::from(format!(
                                                "Save to: {}",
                                                self.local_download_dir.display()
                                            ))),
                                    )
                                    .child(
                                        div()
                                            .id("rfb-dl-browse-local")
                                            .flex_shrink_0()
                                            .px(px(8.0))
                                            .py(px(3.0))
                                            .rounded(px(5.0))
                                            .bg(theme.card_bg)
                                            .border_1()
                                            .border_color(theme.border_subtle)
                                            .text_size(px(11.0))
                                            .text_color(theme.text_primary)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.card_hover_bg))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.prompt_local_download_dir(cx);
                                            }))
                                            .child("Browse…"),
                                    ),
                            ),
                    )
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap(px(8.0))
                            .child(
                                div()
                                    .id("rfb-dl-input-wrap")
                                    .flex_1()
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(|this, _, _, cx| {
                                            this.download_input_focused = true;
                                            cx.stop_propagation();
                                            cx.notify();
                                        }),
                                    )
                                    .child(self.download_path_input.render(
                                        "/Users/name/Desktop/file.pdf",
                                        self.download_input_focused,
                                        theme,
                                    )),
                            )
                            .child(
                                div()
                                    .id("rfb-dl-browse-mac")
                                    .px(px(10.0))
                                    .py(px(7.0))
                                    .rounded(px(6.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .text_size(px(12.0))
                                    .text_color(theme.text_secondary)
                                    .cursor_pointer()
                                    .hover(|s| {
                                        s.bg(theme.card_hover_bg).text_color(theme.text_primary)
                                    })
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.switch_tab(TransferTab::SftpBrowse, cx);
                                    }))
                                    .child("Browse Mac…"),
                            )
                            .child(
                                div()
                                    .id("rfb-dl-go")
                                    .px(px(12.0))
                                    .py(px(7.0))
                                    .rounded(px(6.0))
                                    .bg(theme.accent)
                                    .text_size(px(12.0))
                                    .text_color(theme.accent_fg)
                                    .cursor_pointer()
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.start_rfb_download(cx);
                                    }))
                                    .child("Download"),
                            ),
                    ),
            )
            // Transfer queue
            .child(
                div()
                    .flex_1()
                    .flex()
                    .flex_col()
                    .gap(px(6.0))
                    .overflow_hidden()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .child(
                                div()
                                    .text_size(px(11.5))
                                    .text_color(theme.text_muted)
                                    .child("Recent Transfers"),
                            )
                            .when(has_finished, |el| {
                                el.child(nav_chip(
                                    "rfb-clear-done",
                                    "Clear Finished",
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.screen_view.update(cx, |sv, cx| {
                                            sv.clear_finished_transfers(cx);
                                        });
                                        cx.notify();
                                    }),
                                ))
                            }),
                    )
                    .child(
                        div()
                            .id("rfb-transfer-list")
                            .flex_1()
                            .w_full()
                            .rounded(px(8.0))
                            .bg(theme.input_bg)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .p(px(8.0))
                            .overflow_y_scroll()
                            .flex()
                            .flex_col()
                            .gap(px(6.0))
                            .when(transfers.is_empty(), |el| {
                                el.items_center().justify_center().child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.text_muted)
                                        .child("No transfers yet — drop files here or click Send Files"),
                                )
                            })
                            .children(transfers.into_iter().map(|rec| {
                                let tid = rec.id;
                                let dir_badge = match rec.direction {
                                    FileTransferDirection::Upload => "↑",
                                    FileTransferDirection::Download => "↓",
                                };
                                let detail = if let Some(ref err) = rec.error {
                                    err.clone()
                                } else if rec.finished {
                                    match rec.direction {
                                        FileTransferDirection::Upload => format!(
                                            "Saved to {}",
                                            rec.remote_dest.as_deref().unwrap_or("Mac")
                                        ),
                                        FileTransferDirection::Download => rec
                                            .local_path
                                            .as_ref()
                                            .map(|p| format!("Saved to {}", p.display()))
                                            .unwrap_or_else(|| "Downloaded".to_string()),
                                    }
                                } else if rec.total_bytes > 0 {
                                    format!(
                                        "{} / {} ({:.0}%)",
                                        format_size(rec.bytes_done),
                                        format_size(rec.total_bytes),
                                        rec.percent
                                    )
                                } else {
                                    format!("{:.0}%", rec.percent)
                                };
                                let pct_frac = (rec.percent / 100.0).clamp(0.0, 1.0) as f32;
                                div()
                                    .id(("rfb-tx-row", tid))
                                    .p(px(8.0))
                                    .rounded(px(7.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .flex()
                                            .items_center()
                                            .justify_between()
                                            .gap(px(8.0))
                                            .child(
                                                div()
                                                    .flex_1()
                                                    .min_w_0()
                                                    .overflow_hidden()
                                                    .whitespace_nowrap()
                                                    .truncate()
                                                    .text_size(px(12.0))
                                                    .text_color(theme.text_primary)
                                                    .child(SharedString::from(format!(
                                                        "{dir_badge} {}",
                                                        rec.name
                                                    ))),
                                            )
                                            .when(!rec.finished, |el| {
                                                el.child(
                                                    div()
                                                        .id(("rfb-cancel-one", tid))
                                                        .px(px(8.0))
                                                        .py(px(3.0))
                                                        .rounded(px(5.0))
                                                        .bg(theme.input_bg)
                                                        .border_1()
                                                        .border_color(theme.border_subtle)
                                                        .text_size(px(11.0))
                                                        .text_color(theme.text_secondary)
                                                        .cursor_pointer()
                                                        .hover(|s| s.text_color(theme.text_primary))
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.screen_view.update(
                                                                    cx,
                                                                    |sv, cx| {
                                                                        sv.cancel_file_transfer(
                                                                            tid, cx,
                                                                        );
                                                                    },
                                                                );
                                                            },
                                                        ))
                                                        .child("Cancel"),
                                                )
                                            }),
                                    )
                                    .child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .text_size(px(11.0))
                                            .line_height(px(16.0))
                                            .text_color(if rec.error.is_some() {
                                                theme.status_error
                                            } else if rec.finished {
                                                theme.status_connected
                                            } else {
                                                theme.text_muted
                                            })
                                            .child(SharedString::from(detail)),
                                    )
                                    .when(!rec.finished, |el| {
                                        el.child(
                                            div()
                                                .w_full()
                                                .h(px(4.0))
                                                .rounded_full()
                                                .bg(theme.input_bg)
                                                .overflow_hidden()
                                                .child(
                                                    div()
                                                        .h_full()
                                                        .w(relative(pct_frac))
                                                        .bg(theme.accent),
                                                ),
                                        )
                                    })
                            })),
                    ),
            )
    }

    fn render_sftp_tab(
        &self,
        supports_rfb: bool,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let theme = &self.theme;
        let parent_dir = parent_remote_path(&self.current_path);
        let entries = self.entries.clone();
        let has_entries = !entries.is_empty();
        let full_panel_error = if !has_entries && !self.busy {
            self.error.clone()
        } else {
            None
        };
        let inline_banner_error = if has_entries {
            self.error.clone()
        } else {
            None
        };
        let copy_label = if self.error_copied {
            "Copied"
        } else {
            "Copy Error"
        };

        div()
            .flex_1()
            .min_w_0()
            .flex()
            .flex_col()
            .gap(px(10.0))
            .overflow_hidden()
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap(px(6.0))
                    .child(nav_chip(
                        "sftp-up",
                        ".. Up",
                        theme,
                        cx.listener(move |this, _, _, cx| this.load_dir(&parent_dir, cx)),
                    ))
                    .child(nav_chip(
                        "sftp-home",
                        "Home",
                        theme,
                        cx.listener(|this, _, _, cx| this.load_dir(".", cx)),
                    ))
                    .child(nav_chip(
                        "sftp-desktop",
                        "Desktop",
                        theme,
                        cx.listener(|this, _, _, cx| this.load_dir("./Desktop", cx)),
                    ))
                    .child(nav_chip(
                        "sftp-downloads",
                        "Downloads",
                        theme,
                        cx.listener(|this, _, _, cx| this.load_dir("./Downloads", cx)),
                    ))
                    .child(div().flex_1())
                    .child(
                        div()
                            .id("sftp-upload")
                            .px(px(10.0))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(theme.accent)
                            .text_size(px(11.5))
                            .text_color(theme.accent_fg)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.prompt_sftp_upload(cx);
                            }))
                            .child("Upload…"),
                    ),
            )
            .when_some(inline_banner_error, |el, err| {
                let retry_path = self.current_path.clone();
                let err_for_copy = err.clone();
                el.child(
                    div()
                        .w_full()
                        .min_w_0()
                        .p(px(10.0))
                        .rounded(px(8.0))
                        .bg(theme.danger_soft)
                        .border_1()
                        .border_color(theme.status_error)
                        .flex()
                        .flex_col()
                        .gap(px(8.0))
                        .child(
                            div()
                                .w_full()
                                .min_w_0()
                                .text_size(px(11.5))
                                .line_height(px(17.0))
                                .text_color(theme.status_error)
                                .child(SharedString::from(err)),
                        )
                        .child(
                            div()
                                .flex()
                                .items_center()
                                .gap(px(6.0))
                                .child(nav_chip(
                                    "sftp-banner-retry",
                                    "Try Again",
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.load_dir(&retry_path, cx);
                                    }),
                                ))
                                .child(nav_chip(
                                    "sftp-banner-copy",
                                    copy_label,
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        cx.write_to_clipboard(ClipboardItem::new_string(
                                            err_for_copy.clone(),
                                        ));
                                        this.error_copied = true;
                                        cx.notify();
                                    }),
                                ))
                                .child(nav_chip(
                                    "sftp-banner-dismiss",
                                    "Dismiss",
                                    theme,
                                    cx.listener(|this, _, _, cx| {
                                        this.error = None;
                                        this.error_copied = false;
                                        cx.notify();
                                    }),
                                )),
                        ),
                )
            })
            .child(
                div()
                    .id("sftp-file-list")
                    .flex_1()
                    .w_full()
                    .min_w_0()
                    .rounded(px(8.0))
                    .bg(theme.input_bg)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .p(if full_panel_error.is_some() {
                        px(20.0)
                    } else {
                        px(6.0)
                    })
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap(px(2.0))
                    .when(entries.is_empty() && self.busy, |el| {
                        el.items_center().justify_center().child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child(SharedString::from(format!(
                                    "Connecting via SFTP to {}:{}…",
                                    self.ssh_cfg.host, self.ssh_cfg.port
                                ))),
                        )
                    })
                    .when_some(full_panel_error, |el, err| {
                        let retry_path = self.current_path.clone();
                        let err_for_copy = err.clone();
                        let (title, hint) = classify_sftp_error(&err, supports_rfb);
                        el.items_center().justify_center().child(
                            div()
                                .w_full()
                                .max_w(px(480.0))
                                .min_w_0()
                                .flex()
                                .flex_col()
                                .gap(px(12.0))
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .text_size(px(14.0))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(theme.text_primary)
                                        .child(SharedString::from(title)),
                                )
                                .child(
                                    div()
                                        .w_full()
                                        .min_w_0()
                                        .p(px(12.0))
                                        .rounded(px(8.0))
                                        .bg(theme.danger_soft)
                                        .border_1()
                                        .border_color(theme.status_error)
                                        .text_size(px(12.0))
                                        .line_height(px(18.0))
                                        .text_color(theme.status_error)
                                        .child(SharedString::from(err)),
                                )
                                .when_some(hint, |el, tip| {
                                    el.child(
                                        div()
                                            .w_full()
                                            .min_w_0()
                                            .text_size(px(12.0))
                                            .line_height(px(18.0))
                                            .text_color(theme.text_secondary)
                                            .child(SharedString::from(tip)),
                                    )
                                })
                                .child(
                                    div()
                                        .flex()
                                        .items_center()
                                        .flex_wrap()
                                        .gap(px(8.0))
                                        .pt(px(2.0))
                                        .child(
                                            div()
                                                .id("sftp-retry")
                                                .px(px(12.0))
                                                .py(px(6.0))
                                                .rounded(px(6.0))
                                                .bg(theme.accent)
                                                .text_size(px(12.0))
                                                .font_weight(FontWeight::MEDIUM)
                                                .text_color(theme.accent_fg)
                                                .cursor_pointer()
                                                .hover(|s| s.opacity(0.92))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.load_dir(&retry_path, cx);
                                                }))
                                                .child("Try Again"),
                                        )
                                        .when(supports_rfb, |el| {
                                            el.child(
                                                div()
                                                    .id("sftp-switch-quick")
                                                    .px(px(12.0))
                                                    .py(px(6.0))
                                                    .rounded(px(6.0))
                                                    .bg(theme.card_bg)
                                                    .border_1()
                                                    .border_color(theme.border)
                                                    .text_size(px(12.0))
                                                    .text_color(theme.text_primary)
                                                    .cursor_pointer()
                                                    .hover(|s| s.bg(theme.card_hover_bg))
                                                    .on_click(cx.listener(|this, _, _, cx| {
                                                        this.switch_tab(
                                                            TransferTab::NativeRfb,
                                                            cx,
                                                        );
                                                    }))
                                                    .child("Use Quick Transfer"),
                                            )
                                        })
                                        .child(
                                            div()
                                                .id("sftp-copy-err")
                                                .px(px(12.0))
                                                .py(px(6.0))
                                                .rounded(px(6.0))
                                                .bg(theme.card_bg)
                                                .border_1()
                                                .border_color(theme.border)
                                                .text_size(px(12.0))
                                                .text_color(theme.text_secondary)
                                                .cursor_pointer()
                                                .hover(|s| s.text_color(theme.text_primary))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    cx.write_to_clipboard(
                                                        ClipboardItem::new_string(
                                                            err_for_copy.clone(),
                                                        ),
                                                    );
                                                    this.error_copied = true;
                                                    cx.notify();
                                                }))
                                                .child(copy_label),
                                        ),
                                ),
                        )
                    })
                    .when(entries.is_empty() && !self.busy && self.error.is_none(), |el| {
                        el.items_center().justify_center().child(
                            div()
                                .text_size(px(12.0))
                                .text_color(theme.text_muted)
                                .child("Empty folder"),
                        )
                    })
                    .children(entries.into_iter().enumerate().map(|(idx, entry)| {
                        let is_dir = entry.is_dir;
                        let path_c = entry.full_path.clone();
                        let entry_dl = entry.clone();
                        let size_str = if is_dir {
                            "Folder".to_string()
                        } else {
                            format_size(entry.size)
                        };
                        div()
                            .id(("sftp-row", idx))
                            .px(px(8.0))
                            .py(px(5.0))
                            .rounded(px(6.0))
                            .flex()
                            .items_center()
                            .justify_between()
                            .hover(|s| s.bg(theme.card_hover_bg))
                            .child(
                                div()
                                    .id(("sftp-open", idx))
                                    .flex_1()
                                    .text_size(px(12.0))
                                    .text_color(if is_dir {
                                        theme.accent
                                    } else {
                                        theme.text_primary
                                    })
                                    .cursor_pointer()
                                    .on_click(cx.listener(move |this, _, _, cx| {
                                        if is_dir {
                                            this.load_dir(&path_c, cx);
                                        }
                                    }))
                                    .child(SharedString::from(if is_dir {
                                        format!("{}/", entry.name)
                                    } else {
                                        entry.name
                                    })),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child(SharedString::from(size_str)),
                                    )
                                    .when(!is_dir, |el| {
                                        el.child(
                                            div()
                                                .id(("sftp-dl", idx))
                                                .px(px(7.0))
                                                .py(px(2.0))
                                                .rounded(px(5.0))
                                                .bg(theme.tab_hover_bg)
                                                .text_size(px(10.0))
                                                .text_color(theme.text_secondary)
                                                .cursor_pointer()
                                                .hover(|s| s.text_color(theme.text_primary))
                                                .on_click(cx.listener(move |this, _, _, cx| {
                                                    this.download_entry_sftp(&entry_dl, cx);
                                                }))
                                                .child("Download"),
                                        )
                                    }),
                            )
                    })),
            )
    }
}

impl Render for FileTransferModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let (supports_rfb, transfers) = {
            let sv = self.screen_view.read(cx);
            (sv.supports_file_copy(), sv.file_transfers().to_vec())
        };
        let theme = &self.theme;
        let drop_accent = theme.accent;
        let subtitle = match self.active_tab {
            TransferTab::NativeRfb => "Direct over Screen Sharing (no SSH needed)".to_string(),
            TransferTab::SftpBrowse => {
                let display_path = if self.current_path == "." {
                    "Home"
                } else {
                    self.current_path.as_str()
                };
                if self.error.is_some() {
                    format!("SFTP ({}:{})", self.ssh_cfg.host, self.ssh_cfg.port)
                } else {
                    format!("{display_path} — {}", self.status)
                }
            }
        };

        div()
            .id("sftp-backdrop")
            .occlude()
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
                cx.listener(|_, _, _, cx| cx.emit(FileTransferEvent::Close)),
            )
            .child(
                div()
                    .id("sftp-card")
                    .w(px(640.0))
                    .h(px(540.0))
                    .p(px(20.0))
                    .rounded(px(14.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(|this, _, _, cx| {
                            this.download_input_focused = false;
                            cx.stop_propagation();
                            cx.notify();
                        }),
                    )
                    .drag_over::<ExternalPaths>(move |style, _, _, _| {
                        style.border_2().border_color(drop_accent)
                    })
                    .on_drop::<ExternalPaths>(cx.listener(Self::on_external_drop))
                    // Header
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
                                            .text_size(px(15.0))
                                            .text_color(theme.text_primary)
                                            .child(SharedString::from(format!(
                                                "File Transfer — {}",
                                                self.host_label
                                            ))),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child(SharedString::from(subtitle)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(6.0))
                                    .when(supports_rfb, |el| {
                                        el.child(tab_pill(
                                            "ft-tab-rfb",
                                            "Quick Transfer",
                                            self.active_tab == TransferTab::NativeRfb,
                                            theme,
                                            cx.listener(|this, _, _, cx| {
                                                this.switch_tab(TransferTab::NativeRfb, cx);
                                            }),
                                        ))
                                    })
                                    .child(tab_pill(
                                        "ft-tab-sftp",
                                        "Browse (SFTP)",
                                        self.active_tab == TransferTab::SftpBrowse,
                                        theme,
                                        cx.listener(|this, _, _, cx| {
                                            this.switch_tab(TransferTab::SftpBrowse, cx);
                                        }),
                                    ))
                                    .child(
                                        div()
                                            .id("sftp-close")
                                            .px(px(10.0))
                                            .py(px(5.0))
                                            .rounded(px(6.0))
                                            .bg(theme.tab_hover_bg)
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(FileTransferEvent::Close);
                                            }))
                                            .child("Close"),
                                    ),
                            ),
                    )
                    // Body
                    .child(match self.active_tab {
                        TransferTab::NativeRfb => self
                            .render_native_rfb_tab(transfers, supports_rfb, cx)
                            .into_any_element(),
                        TransferTab::SftpBrowse => {
                            self.render_sftp_tab(supports_rfb, cx).into_any_element()
                        }
                    }),
            )
    }
}

fn tab_pill<F>(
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

fn nav_chip<F>(id: &'static str, label: &'static str, theme: &Theme, on_click: F) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    div()
        .id(id)
        .px(px(8.0))
        .py(px(3.0))
        .rounded(px(5.0))
        .bg(theme.input_bg)
        .border_1()
        .border_color(theme.border_subtle)
        .text_size(px(11.0))
        .text_color(theme.text_secondary)
        .cursor_pointer()
        .hover(|s| s.text_color(theme.text_primary))
        .on_click(on_click)
        .child(label)
}

fn classify_sftp_error(err: &str, supports_rfb: bool) -> (&'static str, Option<&'static str>) {
    let lower = err.to_ascii_lowercase();
    if lower.contains("timed out")
        || lower.contains("connection refused")
        || lower.contains("remote login")
        || lower.contains("unreachable")
    {
        let tip = if supports_rfb {
            "Enable Remote Login in macOS System Settings → General → Sharing to browse folders over SFTP. You can also use Quick Transfer without SSH."
        } else {
            "Enable Remote Login in macOS System Settings → General → Sharing to allow SFTP connections on port 22."
        };
        ("Remote Login (SSH) isn't reachable", Some(tip))
    } else if lower.contains("auth") || lower.contains("password") || lower.contains("permission") {
        (
            "SSH authentication failed",
            Some("Check the macOS username and password saved for this Mac in Edit Host."),
        )
    } else {
        ("Could not browse remote files", None)
    }
}

fn parent_remote_path(path: &str) -> String {
    let trimmed = path.trim_end_matches('/');
    match trimmed.rsplit_once('/') {
        Some(("", _)) | None => "/".to_string(),
        Some((parent, _)) => parent.to_string(),
    }
}

fn format_size(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}
