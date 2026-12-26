//! Interactive SFTP File Transfer modal for uploading and downloading files to a remote Mac.

use std::path::PathBuf;

use blick_net::{SftpClient, SftpEntry, SshConnectConfig, net_runtime};
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, PathPromptOptions,
    SharedString, Task, Window, div, prelude::*, px,
};

use crate::theme::Theme;

#[derive(Debug, Clone)]
pub enum FileTransferEvent {
    Close,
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
    ssh_cfg: SshConnectConfig,
    host_label: String,
    theme: Theme,
    focus_handle: FocusHandle,
    current_path: String,
    entries: Vec<SftpEntry>,
    busy: bool,
    status: String,
    error: Option<String>,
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
        ssh_cfg: SshConnectConfig,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let mut modal = Self {
            ssh_cfg,
            host_label,
            theme,
            focus_handle,
            current_path: ".".to_string(),
            entries: Vec::new(),
            busy: true,
            status: "Connecting over SFTP…".to_string(),
            error: None,
            _op_task: None,
        };
        modal.load_dir(".", cx);
        modal
    }

    fn load_dir(&mut self, target: &str, cx: &mut Context<Self>) {
        self.busy = true;
        self.error = None;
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

    fn upload_local_file(&mut self, local_path: PathBuf, cx: &mut Context<Self>) {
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

    fn download_entry(&mut self, entry: &SftpEntry, cx: &mut Context<Self>) {
        let local_dir = dirs::download_dir().unwrap_or_else(|| PathBuf::from("."));
        let local_path = local_dir.join(&entry.name);
        let remote_path = entry.full_path.clone();

        self.busy = true;
        self.error = None;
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

    fn prompt_upload(&mut self, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: Some("Select a file to upload to the remote Mac".into()),
        });
        let task = cx.spawn(async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(first) = paths.into_iter().next()
            {
                cx.update(|cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.upload_local_file(first, cx);
                        });
                    }
                });
            }
        });
        self._op_task = Some(task);
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        if event.keystroke.key.as_str() == "escape" {
            cx.emit(FileTransferEvent::Close);
            cx.stop_propagation();
        }
    }
}

impl Render for FileTransferModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let parent_dir = parent_remote_path(&self.current_path);
        let cur_path = self.current_path.clone();
        let entries = self.entries.clone();

        div()
            .id("sftp-backdrop")
            .absolute()
            .inset_0()
            .bg(theme.overlay_backdrop)
            .flex()
            .items_center()
            .justify_center()
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(Self::on_key_down))
            .on_click(cx.listener(|_, _, _, cx| cx.emit(FileTransferEvent::Close)))
            .child(
                div()
                    .id("sftp-card")
                    .w(px(640.0))
                    .h(px(520.0))
                    .p(px(20.0))
                    .rounded(px(14.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(theme.border)
                    .flex()
                    .flex_col()
                    .gap(px(12.0))
                    .on_click(|_, _, cx| cx.stop_propagation())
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
                                                "File Transfer (SFTP) — {}",
                                                self.host_label
                                            ))),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(theme.text_muted)
                                            .child(SharedString::from(cur_path)),
                                    ),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id("sftp-upload")
                                            .px(px(12.0))
                                            .py(px(5.0))
                                            .rounded(px(6.0))
                                            .bg(theme.accent)
                                            .text_size(px(12.0))
                                            .text_color(theme.accent_fg)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                this.prompt_upload(cx);
                                            }))
                                            .child("Upload File…"),
                                    )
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
                    // Navigation bar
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
                                    .text_size(px(11.0))
                                    .text_color(if self.busy {
                                        theme.status_connecting
                                    } else {
                                        theme.text_muted
                                    })
                                    .child(SharedString::from(self.status.clone())),
                            ),
                    )
                    .when_some(self.error.clone(), |el, err| {
                        let retry_path = self.current_path.clone();
                        el.child(
                            div()
                                .p(px(10.0))
                                .rounded(px(8.0))
                                .bg(theme.input_bg)
                                .border_1()
                                .border_color(theme.status_error)
                                .flex()
                                .items_center()
                                .justify_between()
                                .gap(px(10.0))
                                .child(
                                    div()
                                        .flex_1()
                                        .text_size(px(11.5))
                                        .text_color(theme.status_error)
                                        .child(SharedString::from(err)),
                                )
                                .child(nav_chip(
                                    "sftp-retry",
                                    "Retry",
                                    theme,
                                    cx.listener(move |this, _, _, cx| {
                                        this.load_dir(&retry_path, cx);
                                    }),
                                )),
                        )
                    })
                    // File list
                    .child(
                        div()
                            .id("sftp-file-list")
                            .flex_1()
                            .w_full()
                            .rounded(px(8.0))
                            .bg(theme.input_bg)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .p(px(6.0))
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
                            .when(
                                entries.is_empty() && !self.busy && self.error.is_none(),
                                |el| {
                                    el.items_center().justify_center().child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_muted)
                                            .child("Empty folder"),
                                    )
                                },
                            )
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
                                                        .hover(|s| {
                                                            s.text_color(theme.text_primary)
                                                        })
                                                        .on_click(cx.listener(
                                                            move |this, _, _, cx| {
                                                                this.download_entry(&entry_dl, cx);
                                                            },
                                                        ))
                                                        .child("Download"),
                                                )
                                            }),
                                    )
                            })),
                    ),
            )
    }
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
