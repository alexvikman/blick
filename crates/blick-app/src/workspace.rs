//! Main Blick workspace window: transparent titlebar, session tabs, collapsible Macs sidebar,
//! Home dashboard with Bonjour LAN discovery and encrypted Vault, Settings tab, Command Palette,
//! Host Editor, Quick Connect modal, and standalone popped-out session windows.

use std::path::PathBuf;
use std::time::Duration;

use blick_net::{
    DiscoveredMac, LanDiscovery, SshConnectConfig, parse_mac_address, send_wol_packet,
};
use blick_rfb::{ConnectionConfig, QualityProfile};
use blick_vault::{
    DisplayMode, LocalAppConfig, MacHost, QualityPreset, RecentHost, VaultSnapshot, VaultStore,
    keychain, start_vault_watcher,
};
use gpui::{
    App, Bounds, Context, Entity, FocusHandle, Focusable, KeyDownEvent, MouseButton, PathBuilder,
    Pixels, SharedString, Subscription, Task, Window, WindowControlArea, canvas, div, point,
    prelude::*, px, rgba,
};
use tracing::warn;
use uuid::Uuid;

use crate::actions::{
    AddHost, CheckForUpdates, CloseTab, LockVault, NextTab, OpenCommandPalette, OpenObserveGrid,
    OpenSettings, PopOutSession, PrevTab, QuickConnect, ToggleKeyboardCapture, ToggleObserveOnly,
    ToggleScaling, ToggleSidebar, ToggleTheme,
};
use crate::command_palette::{CommandPalette, CommandPaletteEvent, PaletteAction};
use crate::file_transfer::{FileTransferEvent, FileTransferModal};
use crate::host_editor::{HostEditorEvent, HostEditorModal};
use crate::observe_grid::{ObserveGridEvent, ObserveGridView};
use crate::quick_connect::{QuickConnectEvent, QuickConnectModal};
use crate::screen_view::{ConnectionState, ScreenView, ScreenViewEvent};
use crate::settings_view::{SettingsEvent, SettingsView};
use crate::theme::Theme;
use crate::updater::{
    self, InstallTarget, UpdateChannel, UpdateState, can_self_install_release, open_release_url,
    relaunch_installed_app,
};
use crate::url_handler::BlickUrlAction;
use crate::vault_modal::{VaultModal, VaultModalEvent, VaultModalMode};

struct SessionTab {
    id: Uuid,
    title: String,
    view: Entity<ScreenView>,
    _sub: Subscription,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ActiveTab {
    Home,
    ObserveGrid,
    Settings,
    Session(Uuid),
}

enum ActiveModal {
    QuickConnect {
        view: Entity<QuickConnectModal>,
        _sub: Subscription,
    },
    CommandPalette {
        view: Entity<CommandPalette>,
        _sub: Subscription,
    },
    HostEditor {
        view: Entity<HostEditorModal>,
        _sub: Subscription,
    },
    Vault {
        view: Entity<VaultModal>,
        _sub: Subscription,
    },
    FileTransfer {
        view: Entity<FileTransferModal>,
        _sub: Subscription,
    },
}

/// Top-level window view for both the main tabbed workspace and standalone popped-out Mac windows.
pub struct Workspace {
    focus_handle: FocusHandle,
    config: LocalAppConfig,
    theme: Theme,
    is_standalone_window: bool,
    sidebar_open: bool,
    /// Temporary overlay Macs drawer when viewing an active remote desktop session.
    session_drawer_open: bool,

    // Encrypted Vault + live folder watcher
    vault: VaultStore,
    vault_snapshot: VaultSnapshot,
    _vault_watcher: Option<Box<dyn std::any::Any>>,
    _vault_watch_task: Option<Task<()>>,

    // Live mDNS / Bonjour LAN discovery
    _discovery_handle: Option<LanDiscovery>,
    _discovery_task: Option<Task<()>>,
    discovered_macs: Vec<DiscoveredMac>,

    // Tabs, Observe Grid, Settings view, active modal, updater state, and toast notification
    tabs: Vec<SessionTab>,
    active_tab: ActiveTab,
    observe_grid: Option<(Entity<ObserveGridView>, Subscription)>,
    settings_view: Option<(Entity<SettingsView>, Subscription)>,
    modal: Option<ActiveModal>,
    update_state: UpdateState,
    _update_task: Option<Task<()>>,
    toast: Option<String>,
}

impl Focusable for Workspace {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Workspace {
    pub fn new_main(window: &mut Window, cx: &mut Context<Self>) -> Self {
        let config = LocalAppConfig::load();
        let theme = Theme::by_id(&config.theme_id);
        let sidebar_open = config.sidebar_open;
        let focus_handle = cx.focus_handle();
        focus_handle.focus(window, cx);

        let mut vault = VaultStore::open(&config.vault_dir);
        if vault.exists()
            && config.use_keychain_unlock
            && let Ok(Some(key)) = keychain::load_vault_key()
            && let Err(err) = vault.unlock_with_key(key)
        {
            warn!(%err, "Stored keychain key did not unlock vault");
        }
        let vault_snapshot = vault.snapshot();

        let mut ws = Self {
            focus_handle,
            config,
            theme,
            is_standalone_window: false,
            sidebar_open,
            session_drawer_open: false,
            vault,
            vault_snapshot,
            _vault_watcher: None,
            _vault_watch_task: None,
            _discovery_handle: None,
            _discovery_task: None,
            discovered_macs: Vec::new(),
            tabs: Vec::new(),
            active_tab: ActiveTab::Home,
            observe_grid: None,
            settings_view: None,
            modal: None,
            update_state: UpdateState::Idle,
            _update_task: None,
            toast: None,
        };
        ws.start_bonjour_discovery(cx);
        ws.restart_vault_watcher(cx);
        ws.schedule_startup_update_check(cx);

        // Persist window size, position, monitor, and maximized state across restarts.
        cx.observe_window_bounds(window, |_this, window, cx| {
            let display_uuid = window
                .display(cx)
                .and_then(|d| d.uuid().ok())
                .map(|u| u.to_string());
            let placement = crate::window_state::SavedWindowPlacement::from_window_bounds(
                display_uuid,
                window.window_bounds(),
            );
            crate::window_state::save_window_placement(&placement);
        })
        .detach();

        // Restore focus to the active view when the OS window regains focus (Alt+Tab / click),
        // keeping Workspace shortcuts and Windows Win-key capture responsive.
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && this.modal.is_none() {
                this.focus_active_view(window, cx);
            }
        })
        .detach();

        ws
    }

    pub fn new_standalone(
        initial_conn: ConnectionConfig,
        ssh_tunnel: Option<SshConnectConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Self {
        let config = LocalAppConfig::load();
        let theme = Theme::by_id(&config.theme_id);
        let focus_handle = cx.focus_handle();
        let vault = VaultStore::open(&config.vault_dir);

        let mut ws = Self {
            focus_handle,
            config,
            theme,
            is_standalone_window: true,
            sidebar_open: false,
            session_drawer_open: false,
            vault,
            vault_snapshot: VaultSnapshot::default(),
            _vault_watcher: None,
            _vault_watch_task: None,
            _discovery_handle: None,
            _discovery_task: None,
            discovered_macs: Vec::new(),
            tabs: Vec::new(),
            active_tab: ActiveTab::Home,
            observe_grid: None,
            settings_view: None,
            modal: None,
            update_state: UpdateState::Idle,
            _update_task: None,
            toast: None,
        };
        ws.open_session_tab(initial_conn, ssh_tunnel, window, cx);
        cx.observe_window_activation(window, |this, window, cx| {
            if window.is_window_active() && this.modal.is_none() {
                this.focus_active_view(window, cx);
            }
        })
        .detach();
        ws
    }

    /// Dispatch a parsed `blick://` automation URL into this workspace.
    pub fn handle_url_action(
        &mut self,
        action: BlickUrlAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            BlickUrlAction::OpenObserveGrid => self.open_observe_grid(window, cx),
            BlickUrlAction::Connect {
                host,
                port,
                username,
                observe_only,
                new_window,
            } => {
                let _ = (observe_only, new_window);
                self.open_quick_connect(Some(&host), Some(port), username.as_deref(), window, cx);
            }
            BlickUrlAction::SavedHost {
                query,
                use_vpn,
                new_window,
            } => {
                let matched = self
                    .vault_snapshot
                    .hosts
                    .iter()
                    .find(|h| {
                        h.id.to_string().eq_ignore_ascii_case(&query)
                            || h.name.eq_ignore_ascii_case(&query)
                            || h.hostname.eq_ignore_ascii_case(&query)
                    })
                    .cloned();
                if let Some(host) = matched {
                    if new_window {
                        let (conn, ssh) = build_host_connection(
                            &host,
                            use_vpn,
                            false,
                            self.config.default_display_mode,
                        );
                        crate::open_session_window(cx, conn, ssh);
                    } else {
                        self.connect_saved_host(&host, use_vpn, false, window, cx);
                    }
                } else {
                    self.toast = Some(format!(
                        "No saved Mac matched `{query}` (unlock your vault first if locked)."
                    ));
                    cx.notify();
                }
            }
        }
    }

    fn open_file_transfer(
        &mut self,
        host_label: String,
        ssh: SshConnectConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modal =
            cx.new(|cx| FileTransferModal::new(host_label, ssh, self.theme.clone(), window, cx));
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _m, event: &FileTransferEvent, window, cx| match event {
                FileTransferEvent::Close => {
                    this.modal = None;
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
            },
        );
        self.modal = Some(ActiveModal::FileTransfer {
            view: modal,
            _sub: sub,
        });
        cx.notify();
    }

    fn start_bonjour_discovery(&mut self, cx: &mut Context<Self>) {
        match LanDiscovery::start() {
            Ok((handle, mut rx)) => {
                self._discovery_handle = Some(handle);
                let task = cx.spawn(async move |weak, cx| {
                    while let Some(macs) = rx.recv().await {
                        let keep = cx.update(|cx| {
                            let Some(entity) = weak.upgrade() else {
                                return false;
                            };
                            entity.update(cx, |this, cx| {
                                this.discovered_macs = macs;
                                cx.notify();
                            });
                            true
                        });
                        if !keep {
                            break;
                        }
                    }
                });
                self._discovery_task = Some(task);
            }
            Err(err) => {
                warn!(%err, "Bonjour LAN discovery unavailable");
            }
        }
    }

    fn restart_vault_watcher(&mut self, cx: &mut Context<Self>) {
        self._vault_watcher = None;
        self._vault_watch_task = None;

        let dir = self.vault.root().to_path_buf();
        if !dir.exists() {
            return;
        }
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<()>();
        match start_vault_watcher(&dir, move || {
            let _ = tx.send(());
        }) {
            Ok(watcher) => {
                self._vault_watcher = Some(Box::new(watcher));
                let task = cx.spawn(async move |weak, cx| {
                    while rx.recv().await.is_some() {
                        // Drain burst events
                        while rx.try_recv().is_ok() {}
                        let keep = cx.update(|cx| {
                            let Some(entity) = weak.upgrade() else {
                                return false;
                            };
                            entity.update(cx, |this, cx| {
                                if this.vault.is_unlocked() && this.vault.reload_from_disk().is_ok()
                                {
                                    this.vault_snapshot = this.vault.snapshot();
                                    cx.notify();
                                }
                            });
                            true
                        });
                        if !keep {
                            break;
                        }
                    }
                });
                self._vault_watch_task = Some(task);
            }
            Err(err) => warn!(%err, "Could not watch vault directory"),
        }
    }

    fn sync_observe_grid(&self, cx: &mut Context<Self>) {
        if let Some((ref grid, _)) = self.observe_grid {
            let hosts = self.vault_snapshot.hosts.clone();
            let theme = self.theme.clone();
            grid.update(cx, |g, cx| {
                g.set_theme(theme, cx);
                g.sync_hosts(hosts, cx);
            });
        }
    }

    fn open_observe_grid(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_standalone_window {
            return;
        }
        if self.observe_grid.is_none() {
            let hosts = self.vault_snapshot.hosts.clone();
            let theme = self.theme.clone();
            let grid = cx.new(|cx| ObserveGridView::new(hosts, theme, cx));
            let sub = cx.subscribe_in(
                &grid,
                window,
                |this, _g, event: &ObserveGridEvent, window, cx| match event {
                    ObserveGridEvent::TakeControl { host_id, pop_out } => {
                        if let Some(host) = this
                            .vault_snapshot
                            .hosts
                            .iter()
                            .find(|h| h.id == *host_id)
                            .cloned()
                        {
                            if *pop_out {
                                let (conn, ssh) = build_host_connection(
                                    &host,
                                    false,
                                    false,
                                    this.config.default_display_mode,
                                );
                                crate::open_session_window(cx, conn, ssh);
                            } else {
                                this.connect_saved_host(&host, false, false, window, cx);
                            }
                        }
                    }
                    ObserveGridEvent::WakeHost(host_id) => {
                        if let Some(host) = this
                            .vault_snapshot
                            .hosts
                            .iter()
                            .find(|h| h.id == *host_id)
                            .cloned()
                        {
                            this.send_wol_for_host(&host, cx);
                        }
                    }
                },
            );
            self.observe_grid = Some((grid, sub));
        } else {
            self.sync_observe_grid(cx);
        }
        self.active_tab = ActiveTab::ObserveGrid;
        cx.notify();
    }

    fn schedule_startup_update_check(&mut self, cx: &mut Context<Self>) {
        let channel = UpdateChannel::from_name(&self.config.update_channel);
        self._update_task = Some(cx.spawn(async move |weak, cx| {
            cx.background_executor().timer(Duration::from_secs(3)).await;
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(updater::check_for_update(channel));
            });
            let Ok(res) = rx.await else {
                return;
            };
            cx.update(|cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, cx| {
                        if let Ok(Some(release)) = res {
                            this.set_update_state(UpdateState::Available { release }, cx);
                        }
                    });
                }
            });
        }));
    }

    fn set_update_state(&mut self, state: UpdateState, cx: &mut Context<Self>) {
        self.update_state = state.clone();
        if let Some((ref view, _)) = self.settings_view {
            view.update(cx, |v, cx| v.set_update_state(state, cx));
        }
        cx.notify();
    }

    fn check_for_updates(&mut self, channel: UpdateChannel, cx: &mut Context<Self>) {
        self.set_update_state(UpdateState::Checking, cx);
        self._update_task = Some(cx.spawn(async move |weak, cx| {
            let (tx, rx) = tokio::sync::oneshot::channel();
            std::thread::spawn(move || {
                let _ = tx.send(updater::check_for_update(channel));
            });
            let Ok(res) = rx.await else {
                return;
            };
            cx.update(|cx| {
                if let Some(entity) = weak.upgrade() {
                    entity.update(cx, |this, cx| match res {
                        Ok(Some(release)) => {
                            this.set_update_state(UpdateState::Available { release }, cx);
                        }
                        Ok(None) => {
                            this.set_update_state(
                                UpdateState::UpToDate {
                                    checked_channel: channel,
                                },
                                cx,
                            );
                        }
                        Err(err) => {
                            this.set_update_state(UpdateState::Error(err), cx);
                        }
                    });
                }
            });
        }));
    }

    fn install_available_update(&mut self, cx: &mut Context<Self>) {
        let release = match &self.update_state {
            UpdateState::Available { release, .. } => release.clone(),
            _ => return,
        };
        let Some(target) = InstallTarget::detect() else {
            open_release_url(&release.html_url, cx);
            return;
        };

        self.set_update_state(
            UpdateState::Downloading {
                release: release.clone(),
                progress: 0.02,
            },
            cx,
        );

        let rel_bg = release.clone();
        let target_bg = target.clone();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Result<f32, String>>();
        std::thread::spawn(move || {
            let tx_prog = tx.clone();
            let res = updater::download_and_install(&rel_bg, &target_bg, move |pct| {
                let _ = tx_prog.send(Ok(pct));
            });
            if let Err(err) = res {
                let _ = tx.send(Err(err));
            }
        });

        self._update_task = Some(cx.spawn(async move |weak, cx| {
            let mut failed = false;
            while let Some(msg) = rx.recv().await {
                let keep = cx.update(|cx| {
                    let Some(entity) = weak.upgrade() else {
                        return false;
                    };
                    entity.update(cx, |this, cx| match msg {
                        Ok(progress) => {
                            this.set_update_state(
                                UpdateState::Downloading {
                                    release: release.clone(),
                                    progress,
                                },
                                cx,
                            );
                        }
                        Err(err) => {
                            failed = true;
                            this.set_update_state(UpdateState::Error(err), cx);
                        }
                    });
                    true
                });
                if !keep || failed {
                    return;
                }
            }
            if !failed {
                cx.update(|cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            this.set_update_state(
                                UpdateState::Installed {
                                    release: release.clone(),
                                    target: target.clone(),
                                },
                                cx,
                            );
                            if relaunch_installed_app(&target).is_ok() {
                                cx.quit();
                            }
                        });
                    }
                });
            }
        }));
    }

    fn sync_settings_view(&self, cx: &mut Context<Self>) {
        if let Some((ref view, _)) = self.settings_view {
            let cfg = self.config.clone();
            let exists = self.vault.exists();
            let unlocked = self.vault.is_unlocked();
            let upd = self.update_state.clone();
            let theme = self.theme.clone();
            view.update(cx, |v, cx| v.sync_state(cfg, exists, unlocked, upd, theme, cx));
        }
    }

    fn open_settings_tab(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.is_standalone_window {
            return;
        }
        if self.settings_view.is_none() {
            let cfg = self.config.clone();
            let exists = self.vault.exists();
            let unlocked = self.vault.is_unlocked();
            let upd = self.update_state.clone();
            let theme = self.theme.clone();
            let view = cx.new(|cx| SettingsView::new(cfg, exists, unlocked, upd, theme, cx));
            let sub = cx.subscribe_in(
                &view,
                window,
                |this, _view, event: &SettingsEvent, window, cx| match event {
                    SettingsEvent::ConfigUpdated(new_cfg) => {
                        this.config = new_cfg.clone();
                        this.theme = Theme::by_id(&this.config.theme_id);
                        for tab in &this.tabs {
                            let t = this.theme.clone();
                            let sync_clip = this.config.sync_clipboard;
                            let win_map = this.config.windows_modifier_map;
                            tab.view.update(cx, |v, cx| {
                                v.set_theme(t, cx);
                                v.set_input_preferences(sync_clip, win_map, cx);
                            });
                        }
                        this.sync_settings_view(cx);
                        cx.notify();
                    }
                    SettingsEvent::VaultPathChanged(path) => {
                        this.switch_vault_dir(path.clone(), cx);
                    }
                    SettingsEvent::RequestVaultUnlockOrSetup => {
                        this.open_vault_modal(window, cx);
                    }
                    SettingsEvent::RequestVaultLock => {
                        this.lock_vault(cx);
                    }
                    SettingsEvent::CheckUpdates(channel) => {
                        this.check_for_updates(*channel, cx);
                    }
                    SettingsEvent::InstallUpdate(_channel) => {
                        this.install_available_update(cx);
                    }
                    SettingsEvent::RestartToApplyUpdate => {
                        if let UpdateState::Installed { target, .. } = &this.update_state
                            && relaunch_installed_app(target).is_ok()
                        {
                            cx.quit();
                        }
                    }
                },
            );
            self.settings_view = Some((view, sub));
        } else {
            self.sync_settings_view(cx);
        }
        self.active_tab = ActiveTab::Settings;
        cx.notify();
    }

    fn switch_vault_dir(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        self.config.vault_dir = path.clone();
        let _ = self.config.save();
        self.vault = VaultStore::open(&path);
        if self.vault.exists()
            && self.config.use_keychain_unlock
            && let Ok(Some(key)) = keychain::load_vault_key()
        {
            let _ = self.vault.unlock_with_key(key);
        }
        self.vault_snapshot = self.vault.snapshot();
        self.restart_vault_watcher(cx);
        self.sync_settings_view(cx);
        self.sync_observe_grid(cx);
        cx.notify();
    }

    fn lock_vault(&mut self, cx: &mut Context<Self>) {
        self.vault.lock();
        self.vault_snapshot = VaultSnapshot::default();
        self.toast = Some("Vault locked — credentials cleared from memory.".to_string());
        self.sync_settings_view(cx);
        self.sync_observe_grid(cx);
        cx.notify();
    }

    fn open_vault_modal(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let mode = if self.vault.exists() {
            VaultModalMode::Unlock
        } else {
            VaultModalMode::Setup
        };
        let has_keychain = keychain::load_vault_key().ok().flatten().is_some();
        let modal = cx.new(|cx| {
            VaultModal::new(
                mode,
                self.config.vault_dir.clone(),
                self.config.use_keychain_unlock,
                has_keychain,
                self.theme.clone(),
                window,
                cx,
            )
        });
        let modal_for_err = modal.clone();
        let sub = cx.subscribe_in(
            &modal,
            window,
            move |this, _m, event: &VaultModalEvent, window, cx| match event {
                VaultModalEvent::Initialize {
                    vault_dir,
                    passphrase,
                    save_to_keychain,
                } => {
                    this.config.vault_dir = vault_dir.clone();
                    this.config.use_keychain_unlock = *save_to_keychain;
                    let _ = this.config.save();
                    this.vault = VaultStore::open(vault_dir);
                    match this.vault.initialize(passphrase) {
                        Ok(key) => {
                            if *save_to_keychain {
                                let _ = keychain::store_vault_key(&key);
                            } else {
                                let _ = keychain::delete_vault_key();
                            }
                            this.vault_snapshot = this.vault.snapshot();
                            this.restart_vault_watcher(cx);
                            this.modal = None;
                            this.toast = Some("Encrypted vault created and unlocked.".to_string());
                            this.sync_settings_view(cx);
                            this.focus_active_view(window, cx);
                            cx.notify();
                        }
                        Err(err) => {
                            modal_for_err.update(cx, |m, cx| m.set_error(err.to_string(), cx));
                        }
                    }
                }
                VaultModalEvent::Unlock {
                    passphrase,
                    save_to_keychain,
                } => {
                    this.config.use_keychain_unlock = *save_to_keychain;
                    let _ = this.config.save();
                    match this.vault.unlock_with_passphrase(passphrase) {
                        Ok(key) => {
                            if *save_to_keychain {
                                let _ = keychain::store_vault_key(&key);
                            } else {
                                let _ = keychain::delete_vault_key();
                            }
                            this.vault_snapshot = this.vault.snapshot();
                            this.restart_vault_watcher(cx);
                            this.modal = None;
                            this.toast = Some("Vault unlocked.".to_string());
                            this.sync_settings_view(cx);
                            this.focus_active_view(window, cx);
                            cx.notify();
                        }
                        Err(err) => {
                            modal_for_err.update(cx, |m, cx| m.set_error(err.to_string(), cx));
                        }
                    }
                }
                VaultModalEvent::UnlockWithKeychain => match keychain::load_vault_key() {
                    Ok(Some(key)) => match this.vault.unlock_with_key(key) {
                        Ok(()) => {
                            this.vault_snapshot = this.vault.snapshot();
                            this.restart_vault_watcher(cx);
                            this.modal = None;
                            this.toast = Some("Vault unlocked via OS Keychain.".to_string());
                            this.sync_settings_view(cx);
                            this.focus_active_view(window, cx);
                            cx.notify();
                        }
                        Err(err) => {
                            modal_for_err.update(cx, |m, cx| m.set_error(err.to_string(), cx));
                        }
                    },
                    _ => {
                        modal_for_err.update(cx, |m, cx| {
                            m.set_error("No valid key stored in OS Keychain.".to_string(), cx);
                        });
                    }
                },
                VaultModalEvent::Cancel => {
                    this.modal = None;
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
            },
        );
        self.modal = Some(ActiveModal::Vault {
            view: modal,
            _sub: sub,
        });
        cx.notify();
    }

    fn open_host_editor(
        &mut self,
        existing: Option<MacHost>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !self.vault.is_unlocked() {
            self.open_vault_modal(window, cx);
            return;
        }
        let modal = cx.new(|cx| HostEditorModal::new(existing, self.theme.clone(), window, cx));
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _m, event: &HostEditorEvent, window, cx| match event {
                HostEditorEvent::Save(host) => {
                    let mut h = (**host).clone();
                    let name = h.name.clone();
                    if let Err(err) = this.vault.save_host(&mut h) {
                        this.toast = Some(format!("Failed to save host: {err}"));
                    } else {
                        this.vault_snapshot = this.vault.snapshot();
                        this.toast = Some(format!("Saved {name} to encrypted vault."));
                    }
                    this.modal = None;
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
                HostEditorEvent::Delete(id) => {
                    let _ = this.vault.delete_host(*id);
                    this.vault_snapshot = this.vault.snapshot();
                    this.modal = None;
                    this.toast = Some("Removed Mac from vault.".to_string());
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
                HostEditorEvent::Cancel => {
                    this.modal = None;
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
            },
        );
        self.modal = Some(ActiveModal::HostEditor {
            view: modal,
            _sub: sub,
        });
        cx.notify();
    }

    fn open_command_palette(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if matches!(self.modal, Some(ActiveModal::CommandPalette { .. })) {
            self.modal = None;
            self.focus_active_view(window, cx);
            cx.notify();
            return;
        }
        let modal = cx.new(|cx| {
            CommandPalette::new(
                &self.vault_snapshot.hosts,
                &self.discovered_macs,
                &self.config.recent_hosts,
                self.vault.is_unlocked(),
                self.theme.clone(),
                window,
                cx,
            )
        });
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _m, event: &CommandPaletteEvent, window, cx| match event {
                CommandPaletteEvent::Selected(action) => {
                    this.modal = None;
                    this.run_palette_action(action.clone(), window, cx);
                }
                CommandPaletteEvent::Cancel => {
                    this.modal = None;
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
            },
        );
        self.modal = Some(ActiveModal::CommandPalette {
            view: modal,
            _sub: sub,
        });
        cx.notify();
    }

    fn run_palette_action(
        &mut self,
        action: PaletteAction,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        match action {
            PaletteAction::ConnectSaved { id, use_vpn } => {
                if let Some(host) = self
                    .vault_snapshot
                    .hosts
                    .iter()
                    .find(|h| h.id == id)
                    .cloned()
                {
                    self.connect_saved_host(&host, use_vpn, false, window, cx);
                }
            }
            PaletteAction::ConnectDiscovered(mac) => {
                let addr = mac.preferred_address();
                self.open_quick_connect(Some(&addr), Some(mac.port), None, window, cx);
            }
            PaletteAction::ConnectRecent(rec) => {
                self.open_quick_connect(
                    Some(&rec.host),
                    Some(rec.port),
                    rec.username.as_deref(),
                    window,
                    cx,
                );
            }
            PaletteAction::QuickConnect => self.open_quick_connect(None, None, None, window, cx),
            PaletteAction::AddHost => self.open_host_editor(None, window, cx),
            PaletteAction::OpenSettings => self.open_settings_tab(window, cx),
            PaletteAction::ToggleSidebar => self.toggle_sidebar(cx),
            PaletteAction::ToggleTheme => self.toggle_theme(cx),
            PaletteAction::LockOrUnlockVault => {
                if self.vault.is_unlocked() {
                    self.lock_vault(cx);
                } else {
                    self.open_vault_modal(window, cx);
                }
            }
        }
    }

    fn connect_saved_host(
        &mut self,
        host: &MacHost,
        use_vpn: bool,
        observe_only: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let (conn, ssh) = build_host_connection(
            host,
            use_vpn,
            observe_only,
            self.config.default_display_mode,
        );
        self.config
            .record_recent(&conn.host, conn.port, conn.username.as_deref());
        let _ = self.config.save();
        self.open_session_tab(conn, ssh, window, cx);
    }

    fn send_wol_for_host(&mut self, host: &MacHost, cx: &mut Context<Self>) {
        let Some(ref mac_str) = host.mac_address else {
            self.toast = Some(format!("No MAC address saved for {}.", host.name));
            cx.notify();
            return;
        };
        match parse_mac_address(mac_str).and_then(|mac| send_wol_packet(mac, None, 9)) {
            Ok(()) => {
                self.toast = Some(format!("Wake-on-LAN magic packet sent to {} ({mac_str}).", host.name));
            }
            Err(err) => {
                self.toast = Some(format!("Wake-on-LAN failed for {}: {err}", host.name));
            }
        }
        cx.notify();
    }

    fn open_quick_connect(
        &mut self,
        prefill_host: Option<&str>,
        prefill_port: Option<u16>,
        prefill_user: Option<&str>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let theme = self.theme.clone();
        let default_display_mode = self.config.default_display_mode;
        let modal = cx.new(|cx| {
            QuickConnectModal::new(
                prefill_host,
                prefill_port,
                prefill_user,
                default_display_mode,
                theme,
                window,
                cx,
            )
        });
        let sub = cx.subscribe_in(
            &modal,
            window,
            |this, _modal, event: &QuickConnectEvent, window, cx| match event {
                QuickConnectEvent::Connect {
                    config,
                    open_in_new_window,
                } => {
                    this.modal = None;
                    this.config.record_recent(
                        &config.host,
                        config.port,
                        config.username.as_deref(),
                    );
                    let _ = this.config.save();

                    if *open_in_new_window {
                        crate::open_session_window(cx, config.clone(), None);
                    } else {
                        this.open_session_tab(config.clone(), None, window, cx);
                    }
                    cx.notify();
                }
                QuickConnectEvent::Cancel => {
                    this.modal = None;
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
            },
        );
        self.modal = Some(ActiveModal::QuickConnect {
            view: modal,
            _sub: sub,
        });
        cx.notify();
    }

    fn open_session_tab(
        &mut self,
        conn: ConnectionConfig,
        ssh_tunnel: Option<SshConnectConfig>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = Uuid::new_v4();
        let initial_title = conn.host.clone();
        let scaling = self.config.default_scaling;
        let sync_clipboard = self.config.sync_clipboard;
        let win_map = self.config.windows_modifier_map;
        let standalone = self.is_standalone_window;
        let theme = self.theme.clone();

        let view = cx.new(|cx| {
            ScreenView::new(
                conn,
                ssh_tunnel,
                scaling,
                sync_clipboard,
                win_map,
                standalone,
                theme,
                window,
                cx,
            )
        });

        let sub = cx.subscribe_in(
            &view,
            window,
            move |this, _view, event: &ScreenViewEvent, window, cx| match event {
                ScreenViewEvent::TitleChanged(new_title) => {
                    if let Some(tab) = this.tabs.iter_mut().find(|t| t.id == id) {
                        tab.title = new_title.clone();
                    }
                    cx.notify();
                }
                ScreenViewEvent::ToolbarStateChanged => {
                    cx.notify();
                }
                ScreenViewEvent::OpenFileTransfer { host_label, ssh } => {
                    this.open_file_transfer(host_label.clone(), ssh.clone(), window, cx);
                }
                ScreenViewEvent::PopOutRequested => {
                    this.pop_out_tab(id, window, cx);
                }
                ScreenViewEvent::CloseRequested => {
                    this.close_tab_by_id(id, window, cx);
                }
            },
        );

        self.tabs.push(SessionTab {
            id,
            title: initial_title,
            view,
            _sub: sub,
        });
        self.active_tab = ActiveTab::Session(id);
        self.session_drawer_open = false;
        cx.notify();
    }

    fn pop_out_tab(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pos) = self.tabs.iter().position(|t| t.id == id) {
            let tab = self.tabs.remove(pos);
            let (cfg, ssh) = tab.view.update(cx, |v, cx| {
                let pair = v.connection_config();
                v.release_gpu_textures(window);
                v.disconnect(cx);
                pair
            });
            if self.active_tab == ActiveTab::Session(id) {
                self.active_tab = self
                    .tabs
                    .get(pos.saturating_sub(1))
                    .map(|t| ActiveTab::Session(t.id))
                    .unwrap_or(ActiveTab::Home);
            }
            crate::open_session_window(cx, cfg, ssh);
            cx.notify();
        }
    }

    fn close_tab_by_id(&mut self, id: Uuid, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(pos) = self.tabs.iter().position(|t| t.id == id) {
            let tab = self.tabs.remove(pos);
            tab.view.update(cx, |v, cx| {
                v.release_gpu_textures(window);
                v.disconnect(cx);
            });
            if self.is_standalone_window && self.tabs.is_empty() {
                window.remove_window();
                return;
            }
            if self.active_tab == ActiveTab::Session(id) {
                self.active_tab = self
                    .tabs
                    .get(pos.saturating_sub(1))
                    .map(|t| ActiveTab::Session(t.id))
                    .unwrap_or(ActiveTab::Home);
                self.focus_active_view(window, cx);
            }
            cx.notify();
        }
    }

    fn active_session_view(&self) -> Option<Entity<ScreenView>> {
        match self.active_tab {
            ActiveTab::Session(id) => self.tabs.iter().find(|t| t.id == id).map(|t| t.view.clone()),
            ActiveTab::Home | ActiveTab::ObserveGrid | ActiveTab::Settings => None,
        }
    }

    fn focus_active_view(&self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(view) = self.active_session_view() {
            view.update(cx, |v, cx| {
                v.mark_all_dirty();
                v.focus_handle(cx).focus(window, cx);
            });
        } else {
            self.focus_handle.focus(window, cx);
        }
    }

    fn switch_to_tab(&mut self, target: ActiveTab, window: &mut Window, cx: &mut Context<Self>) {
        self.active_tab = target;
        self.session_drawer_open = false;
        self.focus_active_view(window, cx);
        cx.notify();
    }

    fn cycle_tab(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        let mut order = Vec::with_capacity(self.tabs.len() + 2);
        if !self.is_standalone_window {
            order.push(ActiveTab::Home);
        }
        order.extend(self.tabs.iter().map(|t| ActiveTab::Session(t.id)));
        if self.settings_view.is_some() {
            order.push(ActiveTab::Settings);
        }
        if order.len() <= 1 {
            return;
        }
        let cur = order.iter().position(|&t| t == self.active_tab).unwrap_or(0);
        let next = if forward {
            (cur + 1) % order.len()
        } else {
            (cur + order.len() - 1) % order.len()
        };
        self.switch_to_tab(order[next], window, cx);
    }

    fn toggle_sidebar(&mut self, cx: &mut Context<Self>) {
        if self.is_standalone_window {
            return;
        }
        if matches!(self.active_tab, ActiveTab::Session(_)) {
            self.session_drawer_open = !self.session_drawer_open;
        } else {
            self.sidebar_open = !self.sidebar_open;
            self.config.sidebar_open = self.sidebar_open;
            let _ = self.config.save();
        }
        cx.notify();
    }

    fn toggle_theme(&mut self, cx: &mut Context<Self>) {
        let next_id = if self.theme.is_dark {
            "daylight"
        } else {
            "slate"
        };
        self.theme = Theme::by_id(next_id);
        self.config.theme_id = next_id.to_string();
        let _ = self.config.save();
        for tab in &self.tabs {
            let t = self.theme.clone();
            tab.view.update(cx, |v, cx| v.set_theme(t, cx));
        }
        self.sync_settings_view(cx);
        self.sync_observe_grid(cx);
        cx.notify();
    }

    fn render_titlebar(&self, window: &Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let mac_inset = if cfg!(target_os = "macos") {
            px(76.0)
        } else {
            px(12.0)
        };

        let home_active = self.active_tab == ActiveTab::Home;
        let observe_active = self.active_tab == ActiveTab::ObserveGrid;
        let settings_active = self.active_tab == ActiveTab::Settings;
        let in_session = matches!(self.active_tab, ActiveTab::Session(_));
        let macs_active = if in_session {
            self.session_drawer_open
        } else {
            self.sidebar_open
        };
        let active_session = self.active_session_view();
        let active_snap = active_session
            .as_ref()
            .map(|v| v.read(cx).toolbar_snapshot());

        let update_pill = match &self.update_state {
            UpdateState::Available { release, .. } => {
                let label = format!("↑ Update {}", release.display_version());
                let self_install = can_self_install_release(release);
                Some(
                    div()
                        .id("titlebar-update-btn")
                        .flex_shrink_0()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .bg(theme.accent_soft)
                        .border_1()
                        .border_color(theme.accent)
                        .text_size(px(11.0))
                        .text_color(theme.accent)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.accent).text_color(theme.accent_fg))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            if self_install {
                                this.install_available_update(cx);
                            } else {
                                this.open_settings_tab(window, cx);
                            }
                        }))
                        .child(SharedString::from(label))
                        .into_any_element(),
                )
            }
            UpdateState::Downloading { progress, .. } => Some(
                div()
                    .id("titlebar-updating-badge")
                    .flex_shrink_0()
                    .px(px(8.0))
                    .py(px(3.0))
                    .rounded(px(6.0))
                    .bg(theme.accent_soft)
                    .text_size(px(11.0))
                    .text_color(theme.accent)
                    .child(SharedString::from(format!(
                        "Updating {:.0}%…",
                        (progress * 100.0).clamp(0.0, 100.0)
                    )))
                    .into_any_element(),
            ),
            UpdateState::Installed { target, .. } => {
                let target = target.clone();
                Some(
                    div()
                        .id("titlebar-restart-update-btn")
                        .flex_shrink_0()
                        .px(px(8.0))
                        .py(px(3.0))
                        .rounded(px(6.0))
                        .bg(theme.status_connected)
                        .text_size(px(11.0))
                        .text_color(theme.accent_fg)
                        .cursor_pointer()
                        .on_click(cx.listener(move |_, _, _, cx| {
                            if relaunch_installed_app(&target).is_ok() {
                                cx.quit();
                            }
                        }))
                        .child("Restart to Update")
                        .into_any_element(),
                )
            }
            _ => None,
        };

        let right_inset = if cfg!(target_os = "windows") {
            px(0.0)
        } else {
            px(12.0)
        };

        // Do NOT attach `WindowControlArea::Drag` to the outer `#titlebar` container.
        // GPUI checks `window_control_hitboxes` in paint order (parent before children), so a
        // parent `Drag` hitbox masks child `Min`/`Max`/`Close` areas on Windows (`HTCAPTION`
        // swallows `HTMINBUTTON`/`HTMAXBUTTON`/`HTCLOSE`) and interferes with titlebar buttons.
        div()
            .id("titlebar")
            .w_full()
            .h(px(theme.titlebar_height))
            .pl(mac_inset)
            .pr(right_inset)
            .bg(theme.chrome_bg)
            .border_b_1()
            .border_color(theme.border_subtle)
            .flex()
            .items_center()
            .gap(px(6.0))
            .when(!self.is_standalone_window, |el| {
                el.child(
                    div()
                        .id("titlebar-sidebar-btn")
                        .px(px(8.0))
                        .py(px(4.0))
                        .rounded(px(6.0))
                        .bg(if macs_active {
                            theme.tab_hover_bg
                        } else {
                            gpui::transparent_black()
                        })
                        .text_size(px(11.0))
                        .text_color(theme.text_secondary)
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.tab_hover_bg).text_color(theme.text_primary))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, _, cx| this.toggle_sidebar(cx)))
                        .child("Macs"),
                )
                .child(
                    div()
                        .id("tab-home")
                        .px(px(11.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(if home_active {
                            theme.tab_active_bg
                        } else {
                            gpui::transparent_black()
                        })
                        .border_1()
                        .border_color(if home_active {
                            theme.border
                        } else {
                            gpui::transparent_black()
                        })
                        .text_size(px(12.0))
                        .text_color(if home_active {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.tab_hover_bg).text_color(theme.text_primary))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.switch_to_tab(ActiveTab::Home, window, cx);
                        }))
                        .child("Home"),
                )
                .child(
                    div()
                        .id("tab-observe-grid")
                        .px(px(11.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(if observe_active {
                            theme.tab_active_bg
                        } else {
                            gpui::transparent_black()
                        })
                        .border_1()
                        .border_color(if observe_active {
                            theme.border
                        } else {
                            gpui::transparent_black()
                        })
                        .text_size(px(12.0))
                        .text_color(if observe_active {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        })
                        .cursor_pointer()
                        .hover(|s| s.bg(theme.tab_hover_bg).text_color(theme.text_primary))
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.open_observe_grid(window, cx);
                        }))
                        .child("Observe"),
                )
            })
            // Open Mac session tabs
            .children(self.tabs.iter().map(|tab| {
                let id = tab.id;
                let active = self.active_tab == ActiveTab::Session(id);
                let dot_color = match tab.view.read(cx).connection_state() {
                    ConnectionState::Connected => theme.status_connected,
                    ConnectionState::Connecting(_) => theme.status_connecting,
                    ConnectionState::Error(_) => theme.status_error,
                    ConnectionState::Disconnected => theme.text_muted,
                };
                div()
                    .id(("session-tab", id.as_u128() as u64))
                    .px(px(10.0))
                    .py(px(4.0))
                    .rounded(px(7.0))
                    .bg(if active {
                        theme.tab_active_bg
                    } else {
                        gpui::transparent_black()
                    })
                    .border_1()
                    .border_color(if active {
                        theme.border
                    } else {
                        gpui::transparent_black()
                    })
                    .flex()
                    .items_center()
                    .gap(px(7.0))
                    .cursor_pointer()
                    .hover(|s| s.bg(theme.tab_hover_bg))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .on_click(cx.listener(move |this, _, window, cx| {
                        this.switch_to_tab(ActiveTab::Session(id), window, cx);
                    }))
                    .child(
                        div()
                            .w(px(6.0))
                            .h(px(6.0))
                            .flex_shrink_0()
                            .rounded_full()
                            .bg(dot_color),
                    )
                    .child(
                        div()
                            .max_w(px(190.0))
                            .overflow_hidden()
                            .whitespace_nowrap()
                            .truncate()
                            .text_size(px(12.0))
                            .text_color(if active {
                                theme.text_primary
                            } else {
                                theme.text_secondary
                            })
                            .child(SharedString::from(tab.title.clone())),
                    )
                    .child(
                        div()
                            .id(("close-tab", id.as_u128() as u64))
                            .px(px(4.0))
                            .rounded(px(4.0))
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .hover(|s| s.bg(theme.card_hover_bg).text_color(theme.text_primary))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                cx.stop_propagation();
                                this.close_tab_by_id(id, window, cx);
                            }))
                            .child("×"),
                    )
            }))
            .when(!self.is_standalone_window && self.settings_view.is_some(), |el| {
                el.child(
                    div()
                        .id("tab-settings")
                        .px(px(10.0))
                        .py(px(4.0))
                        .rounded(px(7.0))
                        .bg(if settings_active {
                            theme.tab_active_bg
                        } else {
                            gpui::transparent_black()
                        })
                        .border_1()
                        .border_color(if settings_active {
                            theme.border
                        } else {
                            gpui::transparent_black()
                        })
                        .text_size(px(12.0))
                        .text_color(if settings_active {
                            theme.text_primary
                        } else {
                            theme.text_secondary
                        })
                        .cursor_pointer()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_click(cx.listener(|this, _, window, cx| {
                            this.switch_to_tab(ActiveTab::Settings, window, cx);
                        }))
                        .child("Settings"),
                )
            })
            .child(
                div()
                    .id("titlebar-drag-spacer")
                    .flex_1()
                    .min_w(px(28.0))
                    .h_full()
                    .window_control_area(WindowControlArea::Drag)
                    .when(cfg!(target_os = "macos"), |el| {
                        el.on_mouse_down(MouseButton::Left, |event, window, cx| {
                            if event.click_count >= 2 {
                                window.titlebar_double_click();
                            } else {
                                window.start_window_move();
                            }
                            cx.stop_propagation();
                        })
                    }),
            )
            .child(
                div()
                    .flex_shrink_0()
                    .flex()
                    .items_center()
                    .gap(px(5.0))
                    .when(cfg!(target_os = "windows"), |el| el.mr(px(4.0)))
                    .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                    .when_some(active_session.zip(active_snap), |el, (sv, snap)| {
                        let sv_vd = sv.clone();
                        let sv_hp = sv.clone();
                        let sv_audio = sv.clone();
                        let sv_disp = sv.clone();
                        let sv_qual = sv.clone();
                        let sv_cap = sv.clone();
                        let sv_act = sv.clone();
                        let sv_files = sv.clone();
                        let sv_pop = sv.clone();
                        let hp_label: &'static str = if snap.high_performance_active {
                            match snap.high_performance_codec {
                                Some(blick_rfb::MediaCodec::Hevc) => "HP · HEVC",
                                Some(blick_rfb::MediaCodec::H264) => "HP · H.264",
                                None => "HP · 60fps",
                            }
                        } else if snap.high_performance_requested {
                            "HP…"
                        } else {
                            "HP"
                        };
                        let badge = if snap.apple_889 {
                            if snap.on_virtual_display && snap.density >= 1.5 {
                                "ARD · 2×"
                            } else if snap.encrypted {
                                "ARD · Enc"
                            } else {
                                "ARD"
                            }
                        } else if snap.ssh_tunnel {
                            "SSH"
                        } else {
                            ""
                        };
                        let res_label = if snap.state == ConnectionState::Connected {
                            format!("{}×{}", snap.fb_width, snap.fb_height)
                        } else {
                            String::new()
                        };
                        let disp_label: &'static str = match snap.selected_display {
                            None => "All Displays",
                            Some(0) => "Display 1",
                            Some(1) => "Display 2",
                            Some(2) => "Display 3",
                            Some(_) => "Display N",
                        };
                        el.when(!badge.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .px(px(6.0))
                                    .py(px(2.0))
                                    .rounded(px(4.0))
                                    .bg(theme.accent_soft)
                                    .text_size(px(10.0))
                                    .text_color(theme.accent)
                                    .child(badge),
                            )
                        })
                        .when(!res_label.is_empty(), |row| {
                            row.child(
                                div()
                                    .flex_shrink_0()
                                    .text_size(px(10.0))
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(res_label)),
                            )
                        })
                        .when(snap.apple_889 && snap.supports_virtual_display, |row| {
                            row.child(titlebar_session_pill(
                                "tb-vd-mode",
                                if snap.virtual_display {
                                    "Match Win"
                                } else {
                                    "Physical"
                                },
                                snap.on_virtual_display,
                                theme,
                                move |_, _, cx| {
                                    sv_vd.update(cx, |v, cx| v.toggle_virtual_display(cx));
                                },
                            ))
                        })
                        .when(
                            snap.apple_889
                                && snap.supports_virtual_display
                                && snap.on_virtual_display,
                            |row| {
                                row.child(titlebar_session_pill(
                                    "tb-hp-mode",
                                    hp_label,
                                    snap.high_performance_active
                                        || snap.high_performance_requested,
                                    theme,
                                    move |_, _, cx| {
                                        sv_hp.update(cx, |v, cx| v.toggle_high_performance(cx));
                                    },
                                ))
                            },
                        )
                        .when(
                            cfg!(target_os = "macos") && snap.high_performance_active,
                            |row| {
                                row.child(titlebar_session_pill(
                                    "tb-hp-audio",
                                    if snap.audio_muted { "Muted" } else { "Sound" },
                                    !snap.audio_muted,
                                    theme,
                                    move |_, _, cx| {
                                        sv_audio.update(cx, |v, cx| v.toggle_audio_mute(cx));
                                    },
                                ))
                            },
                        )
                        .when(!snap.on_virtual_display && snap.screens_len > 1, |row| {
                            row.child(titlebar_session_pill(
                                "tb-disp-cycle",
                                disp_label,
                                snap.selected_display.is_some(),
                                theme,
                                move |_, _, cx| {
                                    sv_disp.update(cx, |v, cx| v.cycle_display(cx));
                                },
                            ))
                        })
                        .child(titlebar_session_pill(
                            "tb-quality",
                            snap.quality.label(),
                            false,
                            theme,
                            move |_, _, cx| {
                                sv_qual.update(cx, |v, cx| v.cycle_quality(cx));
                            },
                        ))
                        .child(titlebar_session_pill(
                            "tb-capture",
                            if snap.keyboard_capture {
                                "Captured"
                            } else {
                                "Capture"
                            },
                            snap.keyboard_capture,
                            theme,
                            move |_, _, cx| {
                                sv_cap.update(cx, |v, cx| v.toggle_keyboard_capture(cx));
                            },
                        ))
                        .child(titlebar_session_pill(
                            "tb-actions",
                            "Actions",
                            snap.special_keys_open,
                            theme,
                            move |_, _, cx| {
                                sv_act.update(cx, |v, cx| v.toggle_special_keys(cx));
                            },
                        ))
                        .child(titlebar_session_pill(
                            "tb-files",
                            "Files",
                            false,
                            theme,
                            move |_, _, cx| {
                                sv_files.update(cx, |v, cx| v.emit_open_files(cx));
                            },
                        ))
                        .when(!self.is_standalone_window, |row| {
                            row.child(titlebar_session_pill(
                                "tb-popout",
                                "Pop Out",
                                false,
                                theme,
                                move |_, _, cx| {
                                    sv_pop.update(cx, |v, cx| v.emit_pop_out(cx));
                                },
                            ))
                        })
                    })
                    .when_some(update_pill, |el, pill| el.child(pill))
                    .when(!in_session && !self.is_standalone_window, |el| {
                        el.child(
                            div()
                                .id("titlebar-palette")
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_secondary)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.tab_hover_bg).text_color(theme.text_primary))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_command_palette(window, cx);
                                }))
                                .child(if cfg!(target_os = "macos") { "⌘K" } else { "Ctrl+K" }),
                        )
                        .child(
                            div()
                                .id("titlebar-settings")
                                .px(px(8.0))
                                .py(px(4.0))
                                .rounded(px(6.0))
                                .text_size(px(11.0))
                                .text_color(theme.text_secondary)
                                .cursor_pointer()
                                .hover(|s| s.bg(theme.tab_hover_bg).text_color(theme.text_primary))
                                .on_click(cx.listener(|this, _, window, cx| {
                                    this.open_settings_tab(window, cx);
                                }))
                                .child("Settings"),
                        )
                    })
                    .child(
                        div()
                            .id("titlebar-connect")
                            .px(px(if in_session { 8.0 } else { 10.0 }))
                            .py(px(4.0))
                            .rounded(px(6.0))
                            .bg(theme.accent)
                            .text_size(px(12.0))
                            .text_color(theme.accent_fg)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_quick_connect(None, None, None, window, cx);
                            }))
                            .child(if in_session { "+" } else { "+ Connect" }),
                    ),
            )
            // Native Windows caption controls (Min / Max+Snap / Close) routed via WM_NCHITTEST
            // so GPUI's Windows backend handles minimize, maximize/restore, Snap Layouts, and close.
            .when(cfg!(target_os = "windows"), |el| {
                el.child(render_windows_caption_controls(theme, window))
            })
    }

    fn render_sidebar(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let saved = self.vault_snapshot.hosts.clone();
        let nearby = self.discovered_macs.clone();
        let unlocked = self.vault.is_unlocked();
        let exists = self.vault.exists();

        div()
            .w(px(252.0))
            .flex_shrink_0()
            .h_full()
            .overflow_hidden()
            .bg(theme.chrome_bg)
            .border_r_1()
            .border_color(theme.border_subtle)
            .p(px(12.0))
            .flex()
            .flex_col()
            .gap(px(14.0))
            // Saved Macs header
            .child(
                div()
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child("SAVED MACS"),
                    )
                    .child(if unlocked {
                        div()
                            .id("sb-add-host")
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(theme.tab_hover_bg)
                            .text_size(px(11.0))
                            .text_color(theme.accent)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_host_editor(None, window, cx);
                            }))
                            .child("+ Add")
                    } else {
                        div()
                            .id("sb-unlock-vault")
                            .px(px(7.0))
                            .py(px(2.0))
                            .rounded(px(5.0))
                            .bg(theme.accent_soft)
                            .text_size(px(11.0))
                            .text_color(theme.accent)
                            .cursor_pointer()
                            .on_click(cx.listener(|this, _, window, cx| {
                                this.open_vault_modal(window, cx);
                            }))
                            .child(if exists { "Unlock" } else { "Setup Vault" })
                    }),
            )
            // Saved Macs list
            .child(if !unlocked {
                div()
                    .p(px(10.0))
                    .rounded(px(8.0))
                    .bg(theme.card_bg)
                    .border_1()
                    .border_color(theme.border_subtle)
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child(if exists {
                        "Vault is locked. Unlock to view your saved Macs."
                    } else {
                        "Create an encrypted vault to sync your Macs across macOS & Windows."
                    })
                    .into_any_element()
            } else if saved.is_empty() {
                div()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child("No saved Macs yet.")
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .children(saved.into_iter().map(|host| {
                        let host_lan = host.clone();
                        let host_vpn = host.clone();
                        let host_edit = host.clone();
                        let has_vpn = host
                            .vpn_hostname
                            .as_deref()
                            .is_some_and(|v| !v.trim().is_empty());
                        let id_u64 = host.id.as_u128() as u64;

                        div()
                            .id(("sb-host", id_u64))
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .px(px(9.0))
                            .py(px(7.0))
                            .rounded(px(7.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .flex()
                            .flex_col()
                            .gap(px(4.0))
                            .hover(|s| s.bg(theme.card_hover_bg).border_color(theme.border))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .id(("sb-conn", id_u64))
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .cursor_pointer()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_primary)
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.connect_saved_host(
                                                    &host_lan, false, false, window, cx,
                                                );
                                            }))
                                            .child(SharedString::from(host.name.clone())),
                                    )
                                    .child(
                                        div()
                                            .id(("sb-edit", id_u64))
                                            .flex_shrink_0()
                                            .px(px(5.0))
                                            .rounded(px(4.0))
                                            .text_size(px(10.0))
                                            .text_color(theme.text_muted)
                                            .cursor_pointer()
                                            .hover(|s| s.text_color(theme.text_primary))
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_host_editor(
                                                    Some(host_edit.clone()),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child("Edit"),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .gap(px(6.0))
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(10.0))
                                            .text_color(theme.text_muted)
                                            .child(SharedString::from(host.hostname.clone())),
                                    )
                                    .when(has_vpn, |el| {
                                        el.child(
                                            div()
                                                .id(("sb-vpn", id_u64))
                                                .flex_shrink_0()
                                                .px(px(5.0))
                                                .py(px(1.0))
                                                .rounded(px(4.0))
                                                .bg(theme.accent_soft)
                                                .text_size(px(9.0))
                                                .text_color(theme.accent)
                                                .cursor_pointer()
                                                .on_click(cx.listener(
                                                    move |this, _, window, cx| {
                                                        this.connect_saved_host(
                                                            &host_vpn, true, false, window, cx,
                                                        );
                                                    },
                                                ))
                                                .child("VPN"),
                                        )
                                    }),
                            )
                    }))
                    .into_any_element()
            })
            // Nearby Bonjour Macs
            .child(
                div()
                    .pt(px(6.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .child(
                        div()
                            .text_size(px(11.0))
                            .text_color(theme.text_muted)
                            .child("NEARBY ON LAN"),
                    )
                    .child(
                        div()
                            .text_size(px(10.0))
                            .text_color(theme.status_connected)
                            .child(SharedString::from(format!("{}", nearby.len()))),
                    ),
            )
            .child(if nearby.is_empty() {
                div()
                    .text_size(px(11.0))
                    .text_color(theme.text_muted)
                    .child("Scanning Bonjour (_rfb._tcp)…")
                    .into_any_element()
            } else {
                div()
                    .flex()
                    .flex_col()
                    .gap(px(4.0))
                    .children(nearby.into_iter().enumerate().map(|(idx, mac)| {
                        let addr = mac.preferred_address();
                        let port = mac.port;
                        div()
                            .id(("sb-bonjour", idx))
                            .w_full()
                            .min_w_0()
                            .overflow_hidden()
                            .px(px(9.0))
                            .py(px(7.0))
                            .rounded(px(7.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border_subtle)
                            .flex()
                            .flex_col()
                            .gap(px(3.0))
                            .cursor_pointer()
                            .hover(|s| s.bg(theme.card_hover_bg).border_color(theme.border))
                            .on_click(cx.listener(move |this, _, window, cx| {
                                this.open_quick_connect(Some(&addr), Some(port), None, window, cx);
                            }))
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .flex()
                                    .items_center()
                                    .gap(px(7.0))
                                    .child(
                                        div()
                                            .w(px(6.0))
                                            .h(px(6.0))
                                            .flex_shrink_0()
                                            .rounded_full()
                                            .bg(theme.status_connected),
                                    )
                                    .child(
                                        div()
                                            .flex_1()
                                            .min_w_0()
                                            .overflow_hidden()
                                            .whitespace_nowrap()
                                            .truncate()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_primary)
                                            .child(SharedString::from(mac.name)),
                                    ),
                            )
                            .child(
                                div()
                                    .w_full()
                                    .min_w_0()
                                    .overflow_hidden()
                                    .whitespace_nowrap()
                                    .truncate()
                                    .text_size(px(10.0))
                                    .text_color(theme.text_muted)
                                    .child(SharedString::from(format!(
                                        "{}:{}",
                                        mac.hostname, mac.port
                                    ))),
                            )
                    }))
                    .into_any_element()
            })
    }

    fn render_home(&self, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = &self.theme;
        let saved = self.vault_snapshot.hosts.clone();
        let nearby = self.discovered_macs.clone();
        let recents: Vec<RecentHost> = self.config.recent_hosts.clone();
        let vault_unlocked = self.vault.is_unlocked();
        let vault_exists = self.vault.exists();

        div()
            .id("home-dashboard")
            .size_full()
            .bg(theme.surface_bg)
            .p(px(28.0))
            .flex()
            .flex_col()
            .items_center()
            .overflow_hidden()
            .child(
                div()
                    .w_full()
                    .max_w(px(960.0))
                    .flex()
                    .flex_col()
                    .gap(px(22.0))
                    // Optional toast banner
                    .when_some(self.toast.clone(), |el, msg| {
                        el.child(
                            div()
                                .px(px(14.0))
                                .py(px(9.0))
                                .rounded(px(9.0))
                                .bg(theme.accent_soft)
                                .border_1()
                                .border_color(theme.accent)
                                .flex()
                                .items_center()
                                .justify_between()
                                .child(
                                    div()
                                        .text_size(px(12.0))
                                        .text_color(theme.text_primary)
                                        .child(SharedString::from(msg)),
                                )
                                .child(
                                    div()
                                        .id("dismiss-toast")
                                        .text_size(px(11.0))
                                        .text_color(theme.accent)
                                        .cursor_pointer()
                                        .on_click(cx.listener(|this, _, _, cx| {
                                            this.toast = None;
                                            cx.notify();
                                        }))
                                        .child("Dismiss"),
                                ),
                        )
                    })
                    // Hero Header
                    .child(
                        div()
                            .p(px(22.0))
                            .rounded(px(14.0))
                            .bg(theme.card_bg)
                            .border_1()
                            .border_color(theme.border)
                            .flex()
                            .items_center()
                            .justify_between()
                            .gap(px(16.0))
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap(px(4.0))
                                    .child(
                                        div()
                                            .text_size(px(20.0))
                                            .text_color(theme.text_primary)
                                            .child("Blick"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child(
                                                "Native Apple Remote Desktop client for macOS & Windows — LAN discovery, VPN hosts, and encrypted cross-device vault.",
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
                                            .id("home-vault-action")
                                            .px(px(12.0))
                                            .py(px(8.0))
                                            .rounded(px(8.0))
                                            .bg(theme.tab_hover_bg)
                                            .border_1()
                                            .border_color(theme.border)
                                            .text_size(px(12.0))
                                            .text_color(theme.text_primary)
                                            .cursor_pointer()
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                if vault_unlocked {
                                                    this.open_host_editor(None, window, cx);
                                                } else {
                                                    this.open_vault_modal(window, cx);
                                                }
                                            }))
                                            .child(if vault_unlocked {
                                                "+ Save Mac"
                                            } else if vault_exists {
                                                "Unlock Vault"
                                            } else {
                                                "Setup Vault"
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("home-quick-connect")
                                            .px(px(14.0))
                                            .py(px(8.0))
                                            .rounded(px(8.0))
                                            .bg(theme.accent)
                                            .text_size(px(12.0))
                                            .text_color(theme.accent_fg)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_quick_connect(None, None, None, window, cx);
                                            }))
                                            .child("Quick Connect"),
                                    ),
                            ),
                    )
                    // Saved Macs section
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .child("SAVED MACS (ENCRYPTED VAULT)"),
                            )
                            .child(if !vault_unlocked {
                                div()
                                    .p(px(16.0))
                                    .rounded(px(10.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .flex()
                                    .items_center()
                                    .justify_between()
                                    .child(
                                        div()
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .child(if vault_exists {
                                                "Unlock your vault to connect to saved LAN & VPN Macs with one click."
                                            } else {
                                                "Set up an encrypted vault (Argon2id + XChaCha20-Poly1305) to store Macs and sync via iCloud, Dropbox, OneDrive, or Git."
                                            }),
                                    )
                                    .child(
                                        div()
                                            .id("home-banner-vault-btn")
                                            .px(px(12.0))
                                            .py(px(6.0))
                                            .rounded(px(6.0))
                                            .bg(theme.accent_soft)
                                            .text_size(px(12.0))
                                            .text_color(theme.accent)
                                            .cursor_pointer()
                                            .on_click(cx.listener(|this, _, window, cx| {
                                                this.open_vault_modal(window, cx);
                                            }))
                                            .child(if vault_exists { "Unlock…" } else { "Create Vault…" }),
                                    )
                                    .into_any_element()
                            } else if saved.is_empty() {
                                div()
                                    .p(px(16.0))
                                    .rounded(px(10.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child("Vault unlocked. Click '+ Save Mac' or save a discovered Mac below.")
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.0))
                                    .children(saved.into_iter().map(|host| {
                                        let id_u64 = host.id.as_u128() as u64;
                                        let h_lan = host.clone();
                                        let h_vpn = host.clone();
                                        let h_wol = host.clone();
                                        let h_edit = host.clone();
                                        let has_vpn = host
                                            .vpn_hostname
                                            .as_deref()
                                            .is_some_and(|v| !v.trim().is_empty());
                                        let has_mac = host
                                            .mac_address
                                            .as_deref()
                                            .is_some_and(|m| !m.trim().is_empty());

                                        div()
                                            .id(("home-saved", id_u64))
                                            .w(px(296.0))
                                            .p(px(14.0))
                                            .rounded(px(10.0))
                                            .bg(theme.card_bg)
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
                                                    .child(
                                                        div()
                                                            .text_size(px(14.0))
                                                            .text_color(theme.text_primary)
                                                            .child(SharedString::from(host.name.clone())),
                                                    )
                                                    .child(
                                                        div()
                                                            .id(("home-edit", id_u64))
                                                            .text_size(px(11.0))
                                                            .text_color(theme.text_muted)
                                                            .cursor_pointer()
                                                            .hover(|s| s.text_color(theme.text_primary))
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.open_host_editor(
                                                                        Some(h_edit.clone()),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("Edit"),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(theme.text_muted)
                                                    .child(SharedString::from(format!(
                                                        "{}:{}",
                                                        host.hostname, host.port
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(6.0))
                                                    .child(
                                                        div()
                                                            .id(("home-conn-lan", id_u64))
                                                            .px(px(10.0))
                                                            .py(px(4.0))
                                                            .rounded(px(6.0))
                                                            .bg(theme.accent)
                                                            .text_size(px(11.0))
                                                            .text_color(theme.accent_fg)
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.connect_saved_host(
                                                                        &h_lan, false, false,
                                                                        window, cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("Connect"),
                                                    )
                                                    .when(has_vpn, |el| {
                                                        el.child(
                                                            div()
                                                                .id(("home-conn-vpn", id_u64))
                                                                .px(px(9.0))
                                                                .py(px(4.0))
                                                                .rounded(px(6.0))
                                                                .bg(theme.accent_soft)
                                                                .text_size(px(11.0))
                                                                .text_color(theme.accent)
                                                                .cursor_pointer()
                                                                .on_click(cx.listener(
                                                                    move |this, _, window, cx| {
                                                                        this.connect_saved_host(
                                                                            &h_vpn, true, false,
                                                                            window, cx,
                                                                        );
                                                                    },
                                                                ))
                                                                .child("VPN"),
                                                        )
                                                    })
                                                    .when(has_mac, |el| {
                                                        el.child(
                                                            div()
                                                                .id(("home-wol", id_u64))
                                                                .px(px(9.0))
                                                                .py(px(4.0))
                                                                .rounded(px(6.0))
                                                                .bg(theme.tab_hover_bg)
                                                                .text_size(px(11.0))
                                                                .text_color(theme.text_secondary)
                                                                .cursor_pointer()
                                                                .hover(|s| {
                                                                    s.text_color(theme.text_primary)
                                                                })
                                                                .on_click(cx.listener(
                                                                    move |this, _, _, cx| {
                                                                        this.send_wol_for_host(
                                                                            &h_wol, cx,
                                                                        );
                                                                    },
                                                                ))
                                                                .child("Wake"),
                                                        )
                                                    }),
                                            )
                                    }))
                                    .into_any_element()
                            }),
                    )
                    // Nearby on LAN (Bonjour)
                    .child(
                        div()
                            .flex()
                            .flex_col()
                            .gap(px(10.0))
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(theme.text_muted)
                                    .child("NEARBY ON LAN (BONJOUR / MDNS)"),
                            )
                            .child(if nearby.is_empty() {
                                div()
                                    .p(px(14.0))
                                    .rounded(px(10.0))
                                    .bg(theme.card_bg)
                                    .border_1()
                                    .border_color(theme.border_subtle)
                                    .text_size(px(12.0))
                                    .text_color(theme.text_muted)
                                    .child("Listening for Macs advertising Screen Sharing / Apple Remote Desktop (_rfb._tcp.local.)…")
                                    .into_any_element()
                            } else {
                                div()
                                    .flex()
                                    .flex_wrap()
                                    .gap(px(10.0))
                                    .children(nearby.into_iter().enumerate().map(|(idx, mac)| {
                                        let addr = mac.preferred_address();
                                        let port = mac.port;
                                        let save_draft = MacHost::new(
                                            mac.name.clone(),
                                            mac.hostname.clone(),
                                            mac.port,
                                            None,
                                        );
                                        div()
                                            .id(("home-lan", idx))
                                            .w(px(296.0))
                                            .p(px(14.0))
                                            .rounded(px(10.0))
                                            .bg(theme.card_bg)
                                            .border_1()
                                            .border_color(theme.border_subtle)
                                            .flex()
                                            .flex_col()
                                            .gap(px(6.0))
                                            .child(
                                                div()
                                                    .flex()
                                                    .items_center()
                                                    .gap(px(7.0))
                                                    .child(
                                                        div()
                                                            .w(px(7.0))
                                                            .h(px(7.0))
                                                            .rounded_full()
                                                            .bg(theme.status_connected),
                                                    )
                                                    .child(
                                                        div()
                                                            .text_size(px(13.0))
                                                            .text_color(theme.text_primary)
                                                            .child(SharedString::from(mac.name)),
                                                    ),
                                            )
                                            .child(
                                                div()
                                                    .text_size(px(11.0))
                                                    .text_color(theme.text_muted)
                                                    .child(SharedString::from(format!(
                                                        "{} ({}:{})",
                                                        mac.hostname, addr, port
                                                    ))),
                                            )
                                            .child(
                                                div()
                                                    .flex()
                                                    .gap(px(6.0))
                                                    .pt(px(2.0))
                                                    .child(
                                                        div()
                                                            .id(("home-lan-conn", idx))
                                                            .px(px(10.0))
                                                            .py(px(4.0))
                                                            .rounded(px(6.0))
                                                            .bg(theme.accent)
                                                            .text_size(px(11.0))
                                                            .text_color(theme.accent_fg)
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.open_quick_connect(
                                                                        Some(&addr),
                                                                        Some(port),
                                                                        None,
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("Connect"),
                                                    )
                                                    .child(
                                                        div()
                                                            .id(("home-lan-save", idx))
                                                            .px(px(9.0))
                                                            .py(px(4.0))
                                                            .rounded(px(6.0))
                                                            .bg(theme.tab_hover_bg)
                                                            .text_size(px(11.0))
                                                            .text_color(theme.text_secondary)
                                                            .cursor_pointer()
                                                            .on_click(cx.listener(
                                                                move |this, _, window, cx| {
                                                                    this.open_host_editor(
                                                                        Some(save_draft.clone()),
                                                                        window,
                                                                        cx,
                                                                    );
                                                                },
                                                            ))
                                                            .child("Save"),
                                                    ),
                                            )
                                    }))
                                    .into_any_element()
                            }),
                    )
                    // Recent Macs strip
                    .when(!recents.is_empty(), |el| {
                        el.child(
                            div()
                                .flex()
                                .flex_col()
                                .gap(px(8.0))
                                .child(
                                    div()
                                        .text_size(px(11.0))
                                        .text_color(theme.text_muted)
                                        .child("RECENT CONNECTIONS"),
                                )
                                .child(div().flex().flex_wrap().gap(px(8.0)).children(
                                    recents.into_iter().map(|r| {
                                        let host_c = r.host.clone();
                                        let port_c = r.port;
                                        let user_c = r.username.clone();
                                        div()
                                            .id(("recent-mac", r.id.as_u128() as u64))
                                            .px(px(12.0))
                                            .py(px(7.0))
                                            .rounded(px(8.0))
                                            .bg(theme.card_bg)
                                            .border_1()
                                            .border_color(theme.border_subtle)
                                            .text_size(px(12.0))
                                            .text_color(theme.text_secondary)
                                            .cursor_pointer()
                                            .hover(|s| {
                                                s.bg(theme.card_hover_bg)
                                                    .text_color(theme.text_primary)
                                            })
                                            .on_click(cx.listener(move |this, _, window, cx| {
                                                this.open_quick_connect(
                                                    Some(&host_c),
                                                    Some(port_c),
                                                    user_c.as_deref(),
                                                    window,
                                                    cx,
                                                );
                                            }))
                                            .child(SharedString::from(format!(
                                                "{}:{}",
                                                r.host, r.port
                                            )))
                                    }),
                                )),
                        )
                    }),
            )
    }
}

impl Render for Workspace {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let active_session = self.active_session_view();
        let in_session = active_session.is_some();
        let hide_titlebar = in_session && window.is_fullscreen();
        let show_docked_sidebar = !self.is_standalone_window && !in_session && self.sidebar_open;
        let show_overlay_drawer =
            !self.is_standalone_window && in_session && self.session_drawer_open;

        let active_observe = if self.active_tab == ActiveTab::ObserveGrid {
            self.observe_grid.as_ref().map(|(v, _)| v.clone())
        } else {
            None
        };
        let active_settings = if self.active_tab == ActiveTab::Settings {
            self.settings_view.as_ref().map(|(v, _)| v.clone())
        } else {
            None
        };
        let modal_el = self.modal.as_ref().map(|m| match m {
            ActiveModal::QuickConnect { view, .. } => view.clone().into_any_element(),
            ActiveModal::CommandPalette { view, .. } => view.clone().into_any_element(),
            ActiveModal::HostEditor { view, .. } => view.clone().into_any_element(),
            ActiveModal::Vault { view, .. } => view.clone().into_any_element(),
            ActiveModal::FileTransfer { view, .. } => view.clone().into_any_element(),
        });

        let draw_manual_border =
            !cfg!(target_os = "macos") && !window.is_fullscreen() && !window.is_maximized();
        let border_color = self.theme.border;

        div()
            .id("workspace-root")
            .key_context("Workspace")
            .relative()
            .size_full()
            .flex()
            .flex_col()
            .bg(self.theme.surface_bg)
            .when(draw_manual_border, |el| {
                el.border_1().border_color(border_color).overflow_hidden()
            })
            .track_focus(&self.focus_handle)
            .on_key_down(cx.listener(|this, event: &KeyDownEvent, window, cx| {
                if event.keystroke.key == "escape" {
                    if this.session_drawer_open {
                        this.session_drawer_open = false;
                        this.focus_active_view(window, cx);
                        cx.notify();
                        cx.stop_propagation();
                    } else if this.toast.take().is_some() {
                        cx.notify();
                        cx.stop_propagation();
                    }
                }
            }))
            .on_action(cx.listener(|this, _: &OpenCommandPalette, window, cx| {
                this.open_command_palette(window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenObserveGrid, window, cx| {
                this.open_observe_grid(window, cx);
            }))
            .on_action(cx.listener(|this, _: &QuickConnect, window, cx| {
                this.open_quick_connect(None, None, None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &AddHost, window, cx| {
                this.open_host_editor(None, window, cx);
            }))
            .on_action(cx.listener(|this, _: &OpenSettings, window, cx| {
                this.open_settings_tab(window, cx);
            }))
            .on_action(cx.listener(|this, _: &CheckForUpdates, window, cx| {
                let channel = UpdateChannel::from_name(&this.config.update_channel);
                this.open_settings_tab(window, cx);
                this.check_for_updates(channel, cx);
            }))
            .on_action(cx.listener(|this, _: &ToggleSidebar, _, cx| {
                this.toggle_sidebar(cx);
            }))
            .on_action(cx.listener(|this, _: &LockVault, _, cx| {
                this.lock_vault(cx);
            }))
            .on_action(cx.listener(|this, _: &CloseTab, window, cx| match this.active_tab {
                ActiveTab::Session(id) => this.close_tab_by_id(id, window, cx),
                ActiveTab::ObserveGrid => {
                    if let Some((grid, _)) = this.observe_grid.take() {
                        grid.update(cx, |g, _| g.release_gpu_textures(window));
                    }
                    this.switch_to_tab(ActiveTab::Home, window, cx);
                }
                ActiveTab::Settings => {
                    this.settings_view = None;
                    this.switch_to_tab(ActiveTab::Home, window, cx);
                }
                ActiveTab::Home => window.remove_window(),
            }))
            .on_action(cx.listener(|this, _: &NextTab, window, cx| {
                this.cycle_tab(true, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PrevTab, window, cx| {
                this.cycle_tab(false, window, cx);
            }))
            .on_action(cx.listener(|this, _: &PopOutSession, window, cx| {
                if !this.is_standalone_window
                    && let ActiveTab::Session(id) = this.active_tab
                {
                    this.pop_out_tab(id, window, cx);
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleScaling, _, cx| {
                if let Some(view) = this.active_session_view() {
                    view.update(cx, |v, cx| v.toggle_scaling(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleKeyboardCapture, _, cx| {
                if let Some(view) = this.active_session_view() {
                    view.update(cx, |v, cx| v.toggle_keyboard_capture(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleObserveOnly, _, cx| {
                if let Some(view) = this.active_session_view() {
                    view.update(cx, |v, cx| v.toggle_observe_only(cx));
                }
            }))
            .on_action(cx.listener(|this, _: &ToggleTheme, _, cx| {
                this.toggle_theme(cx);
            }))
            .when(!hide_titlebar, |el| el.child(self.render_titlebar(window, cx)))
            .child(
                div()
                    .relative()
                    .flex_1()
                    .w_full()
                    .flex()
                    .overflow_hidden()
                    .when(show_docked_sidebar, |el| el.child(self.render_sidebar(cx)))
                    .child(div().flex_1().h_full().overflow_hidden().child(
                        if let Some(session_view) = active_session {
                            session_view.into_any_element()
                        } else if let Some(observe) = active_observe {
                            observe.into_any_element()
                        } else if let Some(settings) = active_settings {
                            settings.into_any_element()
                        } else {
                            self.render_home(cx).into_any_element()
                        },
                    ))
                    .when(show_overlay_drawer, |el| {
                        let backdrop = self.theme.overlay_backdrop;
                        el.child(
                            div()
                                .id("session-drawer-backdrop")
                                .absolute()
                                .inset_0()
                                .occlude()
                                .flex()
                                .child(self.render_sidebar(cx))
                                .child(
                                    div()
                                        .id("session-drawer-dismiss")
                                        .flex_1()
                                        .h_full()
                                        .bg(backdrop)
                                        .on_mouse_down(
                                            MouseButton::Left,
                                            cx.listener(|this, _, window, cx| {
                                                this.session_drawer_open = false;
                                                this.focus_active_view(window, cx);
                                                cx.notify();
                                                cx.stop_propagation();
                                            }),
                                        ),
                                ),
                        )
                    }),
            )
            .when_some(modal_el, |el, m| {
                el.child(
                    div()
                        .id("workspace-modal-layer")
                        .absolute()
                        .inset_0()
                        .occlude()
                        .on_mouse_down(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .on_mouse_down(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                        .on_mouse_up(MouseButton::Left, |_, _, cx| cx.stop_propagation())
                        .on_mouse_up(MouseButton::Right, |_, _, cx| cx.stop_propagation())
                        .on_mouse_up(MouseButton::Middle, |_, _, cx| cx.stop_propagation())
                        .on_mouse_move(|_, _, cx| cx.stop_propagation())
                        .on_scroll(|_, _, cx| cx.stop_propagation())
                        .child(m),
                )
            })
    }
}

fn titlebar_session_pill<F>(
    id: &'static str,
    label: impl Into<SharedString>,
    active: bool,
    theme: &Theme,
    on_click: F,
) -> impl IntoElement
where
    F: Fn(&gpui::ClickEvent, &mut Window, &mut App) + 'static,
{
    let bg = if active {
        theme.accent_soft
    } else {
        theme.tab_hover_bg
    };
    let fg = if active {
        theme.accent
    } else {
        theme.text_secondary
    };
    let border = if active {
        theme.accent
    } else {
        theme.border_subtle
    };

    div()
        .id(id)
        .flex_shrink_0()
        .px(px(7.0))
        .py(px(2.0))
        .rounded(px(5.0))
        .bg(bg)
        .border_1()
        .border_color(border)
        .text_size(px(11.0))
        .text_color(fg)
        .cursor_pointer()
        .hover(|s| s.bg(theme.card_hover_bg).text_color(theme.text_primary))
        .on_click(on_click)
        .child(label.into())
}

fn render_windows_caption_controls(theme: &Theme, window: &Window) -> impl IntoElement {
    #[derive(Clone, Copy)]
    enum CaptionGlyph {
        Minimize,
        Maximize,
        Restore,
        Close,
    }

    fn caption_glyph_canvas(glyph: CaptionGlyph) -> impl IntoElement {
        canvas(
            move |_bounds, _window, _cx| {},
            move |bounds: Bounds<Pixels>, _, window, _cx| {
                let color = window.text_style().color;
                let x0 = f32::from(bounds.origin.x);
                let y0 = f32::from(bounds.origin.y);
                let mut pb = PathBuilder::stroke(px(match glyph {
                    CaptionGlyph::Close => 1.15,
                    _ => 1.0,
                }));
                match glyph {
                    CaptionGlyph::Minimize => {
                        pb.move_to(point(px(x0), px(y0 + 5.0)));
                        pb.line_to(point(px(x0 + 10.0), px(y0 + 5.0)));
                    }
                    CaptionGlyph::Maximize => {
                        pb.move_to(point(px(x0 + 0.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 9.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 9.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 0.5)));
                    }
                    CaptionGlyph::Restore => {
                        pb.move_to(point(px(x0 + 2.5), px(y0 + 2.5)));
                        pb.line_to(point(px(x0 + 2.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 7.5)));
                        pb.line_to(point(px(x0 + 7.5), px(y0 + 7.5)));
                        pb.move_to(point(px(x0 + 0.5), px(y0 + 2.5)));
                        pb.line_to(point(px(x0 + 7.5), px(y0 + 2.5)));
                        pb.line_to(point(px(x0 + 7.5), px(y0 + 9.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 9.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 2.5)));
                    }
                    CaptionGlyph::Close => {
                        pb.move_to(point(px(x0 + 0.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 9.5), px(y0 + 9.5)));
                        pb.move_to(point(px(x0 + 9.5), px(y0 + 0.5)));
                        pb.line_to(point(px(x0 + 0.5), px(y0 + 9.5)));
                    }
                }
                if let Ok(path) = pb.build() {
                    window.paint_path(path, color);
                }
            },
        )
        .w(px(10.0))
        .h(px(10.0))
    }

    let is_maximized = window.is_maximized();
    let hover_bg: gpui::Hsla = if theme.is_dark {
        rgba(0xffffff1a).into()
    } else {
        rgba(0x00000014).into()
    };

    div()
        .flex_none()
        .h_full()
        .flex()
        .items_center()
        .child(
            div()
                .id("win-btn-min")
                .w(px(46.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.text_primary)
                .hover(move |s| s.bg(hover_bg))
                .window_control_area(WindowControlArea::Min)
                .child(caption_glyph_canvas(CaptionGlyph::Minimize)),
        )
        .child(
            div()
                .id("win-btn-max")
                .w(px(46.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.text_primary)
                .hover(move |s| s.bg(hover_bg))
                .window_control_area(WindowControlArea::Max)
                .child(caption_glyph_canvas(if is_maximized {
                    CaptionGlyph::Restore
                } else {
                    CaptionGlyph::Maximize
                })),
        )
        .child(
            div()
                .id("win-btn-close")
                .w(px(46.0))
                .h_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(theme.text_primary)
                .hover(|s| s.bg(gpui::rgb(0xc42b1c)).text_color(gpui::white()))
                .window_control_area(WindowControlArea::Close)
                .child(caption_glyph_canvas(CaptionGlyph::Close)),
        )
}

fn map_quality_preset(preset: QualityPreset) -> QualityProfile {
    match preset {
        QualityPreset::Auto => QualityProfile::Auto,
        QualityPreset::LanCrisp => QualityProfile::LanCrisp,
        QualityPreset::VpnBalanced => QualityProfile::VpnBalanced,
        QualityPreset::LowBandwidth => QualityProfile::LowBandwidth,
    }
}

fn build_host_connection(
    host: &MacHost,
    use_vpn: bool,
    observe_only: bool,
    default_display_mode: DisplayMode,
) -> (ConnectionConfig, Option<SshConnectConfig>) {
    let addr = host.display_address(use_vpn).to_string();
    let mut conn = ConnectionConfig::new(
        addr.clone(),
        host.port,
        host.username.clone(),
        host.password.clone(),
    );
    conn.quality = map_quality_preset(host.default_quality);
    conn.observe_only = observe_only;
    let virtual_hp = host.resolved_display_mode(default_display_mode).is_virtual_hp();
    conn.virtual_display = virtual_hp;
    conn.high_performance = virtual_hp;

    let ssh = if host.use_ssh_tunnel {
        let ssh_host = host
            .ssh_host
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&addr)
            .to_string();
        let ssh_user = host
            .ssh_username
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .or(host.username.as_deref())
            .unwrap_or("root")
            .to_string();
        Some(SshConnectConfig::new(
            ssh_host,
            host.ssh_port,
            ssh_user,
            host.password.clone(),
        ))
    } else {
        None
    };

    (conn, ssh)
}
