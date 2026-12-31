//! Encrypted Vault setup and unlock modal (master passphrase + OS Keychain unlock).

use std::path::PathBuf;

use blick_vault::VaultStore;
use gpui::{
    App, Context, EventEmitter, FocusHandle, Focusable, KeyDownEvent, MouseButton,
    PathPromptOptions, SharedString, Task, Window, div, prelude::*, px,
};
use zeroize::Zeroizing;

use crate::icons::{ICON_CHECK, render_icon};
use crate::text_input::TextField;
use crate::theme::Theme;

/// Mode of the vault modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VaultModalMode {
    Setup,
    Unlock,
}

/// Events emitted by [`VaultModal`].
#[derive(Debug, Clone)]
pub enum VaultModalEvent {
    Initialize {
        vault_dir: PathBuf,
        passphrase: Zeroizing<String>,
        save_to_keychain: bool,
    },
    Unlock {
        vault_dir: PathBuf,
        passphrase: Zeroizing<String>,
        save_to_keychain: bool,
    },
    UnlockWithKeychain {
        vault_dir: PathBuf,
    },
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveField {
    VaultDir,
    Passphrase,
    Confirm,
}

pub struct VaultModal {
    mode: VaultModalMode,
    theme: Theme,
    focus_handle: FocusHandle,
    vault_dir: TextField,
    passphrase: TextField,
    confirm: TextField,
    active_field: ActiveField,
    save_to_keychain: bool,
    has_keychain_key: bool,
    error: Option<String>,
    _browse_task: Option<Task<()>>,
}

impl EventEmitter<VaultModalEvent> for VaultModal {}

impl Focusable for VaultModal {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl VaultModal {
    pub fn new(
        mode: VaultModalMode,
        vault_dir: PathBuf,
        save_to_keychain: bool,
        has_keychain_key: bool,
        theme: Theme,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        Self {
            mode,
            theme,
            focus_handle,
            vault_dir: TextField::with_text(vault_dir.display().to_string(), false),
            passphrase: TextField::new(true),
            confirm: TextField::new(true),
            active_field: ActiveField::Passphrase,
            save_to_keychain,
            has_keychain_key,
            error: None,
            _browse_task: None,
        }
    }

    fn sync_mode_from_vault_dir(&mut self) {
        let dir_text = self.vault_dir.text();
        let trimmed = dir_text.trim();
        let already_exists = !trimmed.is_empty() && VaultStore::open(PathBuf::from(trimmed)).exists();
        self.mode = if already_exists {
            VaultModalMode::Unlock
        } else {
            VaultModalMode::Setup
        };
        if self.mode == VaultModalMode::Unlock && self.active_field == ActiveField::Confirm {
            self.active_field = ActiveField::Passphrase;
        }
    }

    fn browse_vault_folder(&mut self, cx: &mut Context<Self>) {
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
                            this.vault_dir =
                                TextField::with_text(dir.display().to_string(), false);
                            // Automatically switch between Create and Unlock based on whether the
                            // chosen synced folder already contains a Blick vault.
                            this.sync_mode_from_vault_dir();
                            this.active_field = ActiveField::Passphrase;
                            this.error = None;
                            cx.notify();
                        });
                    }
                });
            }
        });
        self._browse_task = Some(task);
    }

    pub fn set_error(&mut self, msg: String, cx: &mut Context<Self>) {
        self.error = Some(msg);
        cx.notify();
    }

    fn active_field_mut(&mut self) -> &mut TextField {
        match self.active_field {
            ActiveField::VaultDir => &mut self.vault_dir,
            ActiveField::Passphrase => &mut self.passphrase,
            ActiveField::Confirm => &mut self.confirm,
        }
    }

    fn cycle_field(&mut self, reverse: bool) {
        let order: &[ActiveField] = match self.mode {
            VaultModalMode::Setup => &[
                ActiveField::VaultDir,
                ActiveField::Passphrase,
                ActiveField::Confirm,
            ],
            VaultModalMode::Unlock => &[ActiveField::VaultDir, ActiveField::Passphrase],
        };
        let cur = order
            .iter()
            .position(|&f| f == self.active_field)
            .unwrap_or(0);
        let next = if reverse {
            (cur + order.len() - 1) % order.len()
        } else {
            (cur + 1) % order.len()
        };
        self.active_field = order[next];
    }

    fn submit(&mut self, cx: &mut Context<Self>) {
        self.sync_mode_from_vault_dir();
        let pass = self.passphrase.text();
        if pass.len() < 4 {
            self.error = Some("Master passphrase must be at least 4 characters.".to_string());
            self.active_field = ActiveField::Passphrase;
            cx.notify();
            return;
        }
        match self.mode {
            VaultModalMode::Setup => {
                if pass != self.confirm.text() {
                    self.error = Some("Passphrases do not match.".to_string());
                    self.active_field = ActiveField::Confirm;
                    cx.notify();
                    return;
                }
                let dir_text = self.vault_dir.text();
                let raw_dir = dir_text.trim();
                if raw_dir.is_empty() {
                    self.error = Some("Choose a folder path for the encrypted vault.".to_string());
                    self.active_field = ActiveField::VaultDir;
                    cx.notify();
                    return;
                }
                cx.emit(VaultModalEvent::Initialize {
                    vault_dir: PathBuf::from(raw_dir),
                    passphrase: Zeroizing::new(pass),
                    save_to_keychain: self.save_to_keychain,
                });
            }
            VaultModalMode::Unlock => {
                let dir_text = self.vault_dir.text();
                let raw_dir = dir_text.trim();
                if raw_dir.is_empty() {
                    self.error = Some("Choose a folder path for the encrypted vault.".to_string());
                    self.active_field = ActiveField::VaultDir;
                    cx.notify();
                    return;
                }
                cx.emit(VaultModalEvent::Unlock {
                    vault_dir: PathBuf::from(raw_dir),
                    passphrase: Zeroizing::new(pass),
                    save_to_keychain: self.save_to_keychain,
                });
            }
        }
    }

    fn on_key_down(&mut self, event: &KeyDownEvent, _window: &mut Window, cx: &mut Context<Self>) {
        match event.keystroke.key.as_str() {
            "escape" => {
                cx.emit(VaultModalEvent::Cancel);
                cx.stop_propagation();
            }
            "tab" => {
                self.cycle_field(event.keystroke.modifiers.shift);
                cx.notify();
                cx.stop_propagation();
            }
            "enter" | "return" => {
                self.submit(cx);
                cx.stop_propagation();
            }
            _ => {
                let was_vault_dir = self.active_field == ActiveField::VaultDir;
                if self.active_field_mut().handle_key_down(event, cx) {
                    if was_vault_dir {
                        self.sync_mode_from_vault_dir();
                    }
                    self.error = None;
                    cx.notify();
                    cx.stop_propagation();
                }
            }
        }
    }
}

impl Render for VaultModal {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let is_setup = self.mode == VaultModalMode::Setup;
        let keychain_label = if cfg!(target_os = "macos") {
            "Remember key in macOS Keychain"
        } else {
            "Remember key in Windows Credential Manager"
        };

        div()
            .id("vault-modal-backdrop")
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
                cx.listener(|_, _, _, cx| cx.emit(VaultModalEvent::Cancel)),
            )
            .child(
                div()
                    .id("vault-modal-card")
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
                            .flex_col()
                            .gap(px(3.0))
                            .child(
                                div()
                                    .text_size(px(16.0))
                                    .text_color(theme.text_primary)
                                    .child(if is_setup {
                                        "Create Encrypted Vault"
                                    } else {
                                        "Unlock Encrypted Vault"
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child(if is_setup {
                                        "Argon2id + XChaCha20-Poly1305 file-per-Mac storage ready for iCloud, Dropbox, OneDrive, or Git."
                                    } else {
                                        "Enter your master passphrase to decrypt your saved Macs and credentials."
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("vault-dir-field")
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_secondary)
                                    .child("Vault Sync Folder"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .items_center()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("vault-dir-input-wrap")
                                            .flex_1()
                                            .min_w_0()
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(|this, _, _, cx| {
                                                    this.active_field = ActiveField::VaultDir;
                                                    cx.notify();
                                                }),
                                            )
                                            .child(self.vault_dir.render(
                                                "Choose folder (iCloud, OneDrive, Dropbox, Git…)",
                                                self.active_field == ActiveField::VaultDir,
                                                theme,
                                            )),
                                    )
                                    .child(
                                        div()
                                            .id("vault-dir-browse")
                                            .flex_shrink_0()
                                            .px(px(11.0))
                                            .py(px(6.5))
                                            .rounded(px(8.0))
                                            .bg(theme.surface_bg)
                                            .border_1()
                                            .border_color(theme.border)
                                            .text_size(px(12.0))
                                            .text_color(theme.text_primary)
                                            .cursor_pointer()
                                            .hover(|s| s.bg(theme.card_hover_bg))
                                            .on_click(cx.listener(|this, _, _, cx| {
                                                cx.stop_propagation();
                                                this.browse_vault_folder(cx);
                                            }))
                                            .child("Browse…"),
                                    ),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(if is_setup {
                                        theme.text_muted
                                    } else {
                                        theme.accent
                                    })
                                    .child(if is_setup {
                                        "No existing vault in this folder — a new vault will be created here."
                                    } else {
                                        "Existing Blick vault detected — enter your master passphrase to unlock."
                                    }),
                            ),
                    )
                    .child(
                        div()
                            .id("vault-pass-field")
                            .flex()
                            .flex_col()
                            .gap(px(5.0))
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(|this, _, _, cx| {
                                    this.active_field = ActiveField::Passphrase;
                                    cx.notify();
                                }),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_secondary)
                                    .child("Master Passphrase"),
                            )
                            .child(self.passphrase.render(
                                "Enter master passphrase",
                                self.active_field == ActiveField::Passphrase,
                                theme,
                            )),
                    )
                    .when(is_setup, |el| {
                        el.child(
                            div()
                                .id("vault-confirm-field")
                                .flex()
                                .flex_col()
                                .gap(px(5.0))
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, _, _, cx| {
                                        this.active_field = ActiveField::Confirm;
                                        cx.notify();
                                    }),
                                )
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.text_secondary)
                                        .child("Confirm Passphrase"),
                                )
                                .child(self.confirm.render(
                                    "Repeat master passphrase",
                                    self.active_field == ActiveField::Confirm,
                                    theme,
                                )),
                        )
                    })
                    .child(
                        div()
                            .id("vault-keychain-toggle")
                            .py(px(4.0))
                            .flex()
                            .items_center()
                            .gap(px(9.0))
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, _, cx| {
                                this.save_to_keychain = !this.save_to_keychain;
                                cx.notify();
                            }))
                            .child(
                                div()
                                    .w(px(16.0))
                                    .h(px(16.0))
                                    .flex_shrink_0()
                                    .rounded(px(4.5))
                                    .bg(if self.save_to_keychain {
                                        theme.accent
                                    } else {
                                        theme.input_bg
                                    })
                                    .border_1()
                                    .border_color(if self.save_to_keychain {
                                        theme.accent
                                    } else {
                                        theme.border
                                    })
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .when(self.save_to_keychain, |el| {
                                        el.child(render_icon(ICON_CHECK, 11.0, theme.accent_fg))
                                    }),
                            )
                            .child(
                                div()
                                    .text_size(px(12.5))
                                    .text_color(theme.text_primary)
                                    .child(SharedString::from(keychain_label)),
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
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pt(px(4.0))
                            .child(div().when(!is_setup && self.has_keychain_key, |el| {
                                el.child(
                                    div()
                                        .id("vault-keychain-unlock")
                                        .px(px(12.0))
                                        .py(px(7.0))
                                        .rounded(px(7.0))
                                        .bg(theme.accent_soft)
                                        .border_1()
                                        .border_color(theme.accent)
                                        .text_size(px(12.0))
                                        .text_color(theme.accent)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            let dir_text = this.vault_dir.text();
                                            cx.emit(VaultModalEvent::UnlockWithKeychain {
                                                vault_dir: PathBuf::from(dir_text.trim()),
                                            });
                                        }))
                                        .child("Unlock via Keychain"),
                                )
                            }))
                            .child(
                                div()
                                    .flex()
                                    .gap(px(8.0))
                                    .child(
                                        div()
                                            .id("vault-cancel")
                                            .px(px(14.0))
                                            .py(px(7.0))
                                            .rounded(px(7.0))
                                            .bg(theme.tab_hover_bg)
                                            .text_size(px(13.0))
                                            .text_color(theme.text_secondary)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|_, _, _, cx| {
                                                cx.emit(VaultModalEvent::Cancel);
                                            }))
                                            .child("Cancel"),
                                    )
                                    .child(
                                        div()
                                            .id("vault-submit")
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
                                            .child(if is_setup {
                                                "Create Vault"
                                            } else {
                                                "Unlock"
                                            }),
                                    ),
                            ),
                    ),
            )
    }
}
