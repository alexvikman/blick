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
    DisplayMode, HostIcon, LocalAppConfig, MacHost, QualityPreset, RecentHost, VaultSnapshot,
    VaultStore, keychain, start_vault_watcher,
};
use gpui::{
    App, Context, Entity, FocusHandle, Focusable, PathPromptOptions, Subscription, Task, Window,
    prelude::*,
};
use tracing::warn;
use uuid::Uuid;

use crate::command_palette::{CommandPalette, CommandPaletteEvent, PaletteAction};
use crate::file_transfer::{FileTransferEvent, FileTransferModal};
use crate::host_editor::{HostEditorEvent, HostEditorModal};
use crate::observe_grid::{ObserveGridEvent, ObserveGridView};
use crate::quick_connect::{QuickConnectEvent, QuickConnectModal};
use crate::screen_view::{ScreenView, ScreenViewEvent, compute_stage_viewport_points};
use crate::settings_view::{SettingsEvent, SettingsView};
use crate::text_input::TextField;
use crate::theme::Theme;
use crate::updater::{self, InstallTarget, UpdateChannel, UpdateState, open_release_url, relaunch_installed_app};
use crate::url_handler::BlickUrlAction;
use crate::vault_modal::{VaultModal, VaultModalEvent, VaultModalMode};

#[path = "workspace_ui.rs"]
mod ui;

struct SessionTab {
    id: Uuid,
    saved_host_id: Option<Uuid>,
    title: String,
    icon: HostIcon,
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

/// Selected Mac in the Home (`Macs`) master–detail split view.
#[derive(Debug, Clone, PartialEq, Eq)]
enum HomeSelection {
    Saved(Uuid),
    Nearby(String),
}

/// Top-level window view for both the main tabbed workspace and standalone popped-out Mac windows.
pub struct Workspace {
    focus_handle: FocusHandle,
    config: LocalAppConfig,
    theme: Theme,
    is_standalone_window: bool,
    sidebar_open: bool,
    /// Inline filter / quick-connect field on the Home (`Macs`) directory.
    home_query: TextField,
    home_query_focused: bool,
    /// Currently selected Mac in the Home master–detail inspector.
    selected_home_item: Option<HomeSelection>,

    // Encrypted Vault + live folder watcher
    vault: VaultStore,
    vault_snapshot: VaultSnapshot,
    _vault_watcher: Option<Box<dyn std::any::Any>>,
    _vault_watch_task: Option<Task<()>>,
    _vault_browse_task: Option<Task<()>>,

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
        let theme = Theme::resolve(&config.theme_id, window.appearance());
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
            home_query: TextField::new(false),
            home_query_focused: false,
            selected_home_item: vault_snapshot
                .hosts
                .first()
                .map(|h| HomeSelection::Saved(h.id)),
            vault,
            vault_snapshot,
            _vault_watcher: None,
            _vault_watch_task: None,
            _vault_browse_task: None,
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

        // Live OS Dark/Light tracking when Theme is set to "system".
        cx.observe_window_appearance(window, |this, window, cx| {
            if this.config.theme_id == "system" {
                this.apply_resolved_theme(window, cx);
            }
        })
        .detach();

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
        let theme = Theme::resolve(&config.theme_id, window.appearance());
        let focus_handle = cx.focus_handle();
        let vault = VaultStore::open(&config.vault_dir);

        let mut ws = Self {
            focus_handle,
            config,
            theme,
            is_standalone_window: true,
            sidebar_open: false,
            home_query: TextField::new(false),
            home_query_focused: false,
            selected_home_item: None,
            vault,
            vault_snapshot: VaultSnapshot::default(),
            _vault_watcher: None,
            _vault_watch_task: None,
            _vault_browse_task: None,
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
        let inferred = HostIcon::infer_from_name(&initial_conn.host, &initial_conn.host);
        ws.open_session_tab(initial_conn, ssh_tunnel, None, inferred, window, cx);
        cx.observe_window_appearance(window, |this, window, cx| {
            if this.config.theme_id == "system" {
                this.apply_resolved_theme(window, cx);
            }
        })
        .detach();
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
                            self.config.default_hdr,
                            self.config.video_codec,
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
        screen_view: Entity<ScreenView>,
        ssh: SshConnectConfig,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let modal = cx.new(|cx| {
            FileTransferModal::new(host_label, screen_view, ssh, self.theme.clone(), window, cx)
        });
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
                                    this.config.default_hdr,
                                    this.config.video_codec,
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
                        let scaling_changed =
                            new_cfg.default_scaling != this.config.default_scaling;
                        this.config = new_cfg.clone();
                        this.apply_resolved_theme(window, cx);
                        for tab in &this.tabs {
                            let sync_clip = this.config.sync_clipboard;
                            let win_map = this.config.windows_modifier_map;
                            let new_scaling = this.config.default_scaling;
                            tab.view.update(cx, |v, cx| {
                                v.set_input_preferences(sync_clip, win_map, cx);
                                if scaling_changed {
                                    v.set_scaling(new_scaling, cx);
                                }
                            });
                        }
                        cx.notify();
                    }
                    SettingsEvent::VaultPathChanged(path) => {
                        this.switch_vault_dir(path.clone(), window, cx);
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

    fn browse_for_existing_vault(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: false,
            directories: true,
            multiple: false,
            prompt: Some("Choose existing Blick encrypted vault folder".into()),
        });
        let task = cx.spawn_in(window, async move |weak, cx| {
            if let Ok(Ok(Some(paths))) = rx.await
                && let Some(dir) = paths.into_iter().next()
            {
                let _ = cx.update(|window, cx| {
                    if let Some(entity) = weak.upgrade() {
                        entity.update(cx, |this, cx| {
                            let exists = VaultStore::open(&dir).exists();
                            this.switch_vault_dir(dir, window, cx);
                            if !exists {
                                this.open_vault_modal(window, cx);
                            }
                        });
                    }
                });
            }
        });
        self._vault_browse_task = Some(task);
    }

    fn vault_unlocked_toast(&self, prefix: &str) -> String {
        let count = self.vault_snapshot.hosts.len();
        match count {
            0 => format!("{prefix}."),
            1 => format!("{prefix} — 1 saved Mac loaded."),
            n => format!("{prefix} — {n} saved Macs loaded."),
        }
    }

    fn switch_vault_dir(&mut self, path: PathBuf, window: &mut Window, cx: &mut Context<Self>) {
        self.config.vault_dir = path.clone();
        let _ = self.config.save();
        self.vault = VaultStore::open(&path);
        self.selected_home_item = None;

        if self.vault.exists() {
            if self.config.use_keychain_unlock
                && let Ok(Some(key)) = keychain::load_vault_key()
            {
                let _ = self.vault.unlock_with_key(key);
            }
            self.vault_snapshot = self.vault.snapshot();
            self.selected_home_item = self
                .vault_snapshot
                .hosts
                .first()
                .map(|h| HomeSelection::Saved(h.id));
            self.restart_vault_watcher(cx);
            self.sync_settings_view(cx);
            self.sync_observe_grid(cx);
            if self.vault.is_unlocked() {
                self.toast = Some(self.vault_unlocked_toast("Vault unlocked"));
            } else {
                // Immediately prompt for the master passphrase instead of leaving the user
                // staring at an apparently empty/stale UI after choosing an existing vault.
                self.open_vault_modal(window, cx);
            }
        } else {
            self.vault_snapshot = VaultSnapshot::default();
            self.restart_vault_watcher(cx);
            self.sync_settings_view(cx);
            self.sync_observe_grid(cx);
            self.toast = Some(format!(
                "No existing Blick vault found in {}. Create a new vault or choose another folder.",
                path.display()
            ));
        }
        cx.notify();
    }

    fn lock_vault(&mut self, cx: &mut Context<Self>) {
        self.vault.lock();
        self.vault_snapshot = VaultSnapshot::default();
        self.selected_home_item = None;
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
                            this.selected_home_item = this
                                .vault_snapshot
                                .hosts
                                .first()
                                .map(|h| HomeSelection::Saved(h.id));
                            this.restart_vault_watcher(cx);
                            this.modal = None;
                            this.toast = Some("Encrypted vault created and unlocked.".to_string());
                            this.sync_settings_view(cx);
                            this.sync_observe_grid(cx);
                            this.focus_active_view(window, cx);
                            cx.notify();
                        }
                        Err(err) => {
                            modal_for_err.update(cx, |m, cx| m.set_error(err.to_string(), cx));
                        }
                    }
                }
                VaultModalEvent::Unlock {
                    vault_dir,
                    passphrase,
                    save_to_keychain,
                } => {
                    this.config.vault_dir = vault_dir.clone();
                    this.config.use_keychain_unlock = *save_to_keychain;
                    let _ = this.config.save();
                    this.vault = VaultStore::open(vault_dir);
                    match this.vault.unlock_with_passphrase(passphrase) {
                        Ok(key) => {
                            if *save_to_keychain {
                                let _ = keychain::store_vault_key(&key);
                            } else {
                                let _ = keychain::delete_vault_key();
                            }
                            this.vault_snapshot = this.vault.snapshot();
                            this.selected_home_item = this
                                .vault_snapshot
                                .hosts
                                .first()
                                .map(|h| HomeSelection::Saved(h.id));
                            this.restart_vault_watcher(cx);
                            this.modal = None;
                            this.toast = Some(this.vault_unlocked_toast("Vault unlocked"));
                            this.sync_settings_view(cx);
                            this.sync_observe_grid(cx);
                            this.focus_active_view(window, cx);
                            cx.notify();
                        }
                        Err(err) => {
                            modal_for_err.update(cx, |m, cx| m.set_error(err.to_string(), cx));
                        }
                    }
                }
                VaultModalEvent::UnlockWithKeychain { vault_dir } => {
                    let target_dir = if vault_dir.as_os_str().is_empty() {
                        this.config.vault_dir.clone()
                    } else {
                        vault_dir.clone()
                    };
                    match keychain::load_vault_key() {
                        Ok(Some(key)) => {
                            let mut store = VaultStore::open(&target_dir);
                            match store.unlock_with_key(key) {
                                Ok(()) => {
                                    this.config.vault_dir = target_dir;
                                    let _ = this.config.save();
                                    this.vault = store;
                                    this.vault_snapshot = this.vault.snapshot();
                                    this.selected_home_item = this
                                        .vault_snapshot
                                        .hosts
                                        .first()
                                        .map(|h| HomeSelection::Saved(h.id));
                                    this.restart_vault_watcher(cx);
                                    this.modal = None;
                                    this.toast =
                                        Some(this.vault_unlocked_toast("Vault unlocked via OS Keychain"));
                                    this.sync_settings_view(cx);
                                    this.sync_observe_grid(cx);
                                    this.focus_active_view(window, cx);
                                    cx.notify();
                                }
                                Err(err) => {
                                    modal_for_err
                                        .update(cx, |m, cx| m.set_error(err.to_string(), cx));
                                }
                            }
                        }
                        _ => {
                            modal_for_err.update(cx, |m, cx| {
                                m.set_error("No valid key stored in OS Keychain.".to_string(), cx);
                            });
                        }
                    }
                }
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
                        this.selected_home_item = Some(HomeSelection::Saved(h.id));
                        this.sync_tab_labels_from_vault(cx);
                        this.toast = Some(format!("Saved {name} to encrypted vault."));
                    }
                    this.modal = None;
                    this.focus_active_view(window, cx);
                    cx.notify();
                }
                HostEditorEvent::Delete(id) => {
                    let _ = this.vault.delete_host(*id);
                    this.vault_snapshot = this.vault.snapshot();
                    if this.selected_home_item == Some(HomeSelection::Saved(*id)) {
                        this.selected_home_item = this
                            .vault_snapshot
                            .hosts
                            .first()
                            .map(|h| HomeSelection::Saved(h.id));
                    }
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
        let unsaved_recents = self.unsaved_recent_hosts();
        let unsaved_discovered: Vec<DiscoveredMac> = self
            .discovered_macs
            .iter()
            .filter(|mac| {
                self.find_saved_host_for_address(&mac.hostname).is_none()
                    && !mac
                        .addresses
                        .iter()
                        .any(|ip| self.find_saved_host_for_address(&ip.to_string()).is_some())
                    && self.find_saved_host_for_address(&mac.name).is_none()
            })
            .cloned()
            .collect();
        let modal = cx.new(|cx| {
            CommandPalette::new(
                &self.vault_snapshot.hosts,
                &unsaved_discovered,
                &unsaved_recents,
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
            PaletteAction::ToggleTheme => self.toggle_theme(window, cx),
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
            self.config.default_hdr,
            self.config.video_codec,
        );
        self.open_session_tab(
            conn,
            ssh,
            Some((host.id, host.name.clone())),
            host.resolved_icon(),
            window,
            cx,
        );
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
                    let mut config = config.clone();
                    config.preferred_media_codec = crate::media_worker::resolve_preferred_codec(
                        this.config.video_codec,
                        crate::media_worker::host_supports_hevc_decode(),
                    );
                    this.modal = None;
                    let matched_saved = this
                        .find_saved_host_for_address(&config.host)
                        .map(|h| (h.id, h.name.clone(), h.resolved_icon()));
                    if matched_saved.is_none() {
                        this.config.record_recent(
                            &config.host,
                            config.port,
                            config.username.as_deref(),
                        );
                        let _ = this.config.save();
                    }

                    if *open_in_new_window {
                        crate::open_session_window(cx, config.clone(), None);
                    } else {
                        let inferred = HostIcon::infer_from_name(&config.host, &config.host);
                        let (saved_host, icon) = match matched_saved {
                            Some((id, name, icon)) => (Some((id, name)), icon),
                            None => (None, inferred),
                        };
                        this.open_session_tab(
                            config.clone(),
                            None,
                            saved_host,
                            icon,
                            window,
                            cx,
                        );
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

    fn active_tab_for_saved_host(&self, host_id: Uuid) -> Option<usize> {
        self.tabs
            .iter()
            .position(|t| t.saved_host_id == Some(host_id))
    }

    fn update_saved_host_pref(
        &mut self,
        host_id: Uuid,
        mutate: impl FnOnce(&mut MacHost),
        cx: &mut Context<Self>,
    ) {
        if !self.vault.is_unlocked() {
            return;
        }
        let Some(mut host) = self
            .vault_snapshot
            .hosts
            .iter()
            .find(|h| h.id == host_id)
            .cloned()
        else {
            return;
        };
        mutate(&mut host);
        if let Err(err) = self.vault.save_host(&mut host) {
            self.toast = Some(format!("Failed to update host: {err}"));
        } else {
            self.vault_snapshot = self.vault.snapshot();
            self.sync_tab_labels_from_vault(cx);
        }
        cx.notify();
    }

    fn unsaved_recent_hosts(&self) -> Vec<RecentHost> {
        self.config
            .recent_hosts
            .iter()
            .filter(|r| self.find_saved_host_for_address(&r.host).is_none())
            .cloned()
            .collect()
    }

    fn find_saved_host_for_address(&self, addr: &str) -> Option<&MacHost> {
        let norm = addr.trim().trim_end_matches('.').to_ascii_lowercase();
        if norm.is_empty() {
            return None;
        }
        self.vault_snapshot.hosts.iter().find(|h| {
            let h_lan = h.hostname.trim().trim_end_matches('.').to_ascii_lowercase();
            let h_vpn = h
                .vpn_hostname
                .as_deref()
                .map(|v| v.trim().trim_end_matches('.').to_ascii_lowercase())
                .filter(|v| !v.is_empty());
            let h_short = h_lan.strip_suffix(".local").unwrap_or(&h_lan);
            h_lan == norm
                || h_short == norm
                || h_vpn.as_deref() == Some(norm.as_str())
                || self.discovered_macs.iter().any(|mac| {
                    let mac_host = mac.hostname.trim().trim_end_matches('.').to_ascii_lowercase();
                    let mac_matches_saved = mac_host == h_lan
                        || h_vpn.as_deref() == Some(mac_host.as_str())
                        || mac.addresses.iter().any(|ip| {
                            let ip_s = ip.to_string();
                            h_lan == ip_s || h_vpn.as_deref() == Some(ip_s.as_str())
                        })
                        || mac.name.eq_ignore_ascii_case(&h.name);
                    mac_matches_saved
                        && (mac_host == norm
                            || mac.addresses.iter().any(|ip| ip.to_string() == norm)
                            || mac.name.eq_ignore_ascii_case(&norm))
                })
        })
    }

    fn sync_tab_labels_from_vault(&mut self, cx: &mut Context<Self>) {
        let mut updates: Vec<(usize, Uuid, String, HostIcon)> = Vec::new();
        for (idx, tab) in self.tabs.iter().enumerate() {
            if let Some(hid) = tab.saved_host_id {
                if let Some(host) = self.vault_snapshot.hosts.iter().find(|h| h.id == hid)
                    && !host.name.trim().is_empty()
                {
                    updates.push((idx, host.id, host.name.clone(), host.resolved_icon()));
                }
            } else {
                let (cfg, _) = tab.view.read(cx).connection_config();
                if let Some(host) = self
                    .find_saved_host_for_address(&cfg.host)
                    .or_else(|| self.find_saved_host_for_address(&tab.title))
                    && !host.name.trim().is_empty()
                {
                    updates.push((idx, host.id, host.name.clone(), host.resolved_icon()));
                }
            }
        }
        for (idx, host_id, name, icon) in updates {
            if let Some(tab) = self.tabs.get_mut(idx) {
                tab.saved_host_id = Some(host_id);
                tab.title = name.clone();
                tab.icon = icon;
                tab.view.update(cx, |v, cx| {
                    v.set_display_title(Some(name), cx);
                });
            }
        }
    }

    fn open_session_tab(
        &mut self,
        conn: ConnectionConfig,
        ssh_tunnel: Option<SshConnectConfig>,
        saved_host: Option<(Uuid, String)>,
        icon: HostIcon,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let id = Uuid::new_v4();
        let (saved_host_id, initial_title, saved_display_title) = match saved_host {
            Some((hid, name)) if !name.trim().is_empty() => (Some(hid), name.clone(), Some(name)),
            Some((hid, _)) => (Some(hid), conn.host.clone(), None),
            None => (None, conn.host.clone(), None),
        };
        let scaling = self.config.default_scaling;
        let sync_clipboard = self.config.sync_clipboard;
        let win_map = self.config.windows_modifier_map;
        let standalone = self.is_standalone_window;
        let theme = self.theme.clone();

        // Pre-compute the exact stage canvas dimensions (subtracting the left rail, titlebar,
        // inset stage borders, and non-macOS manual window border) so macOS creates the virtual
        // display at the final size on first connect without clipping the bottom row in Native
        // scaling or triggering an immediate second resize.
        let mut conn = conn;
        if conn.initial_viewport.is_none() {
            let vp = window.viewport_size();
            let show_titlebar = !window.is_fullscreen();
            let show_rail = !standalone && self.sidebar_open && show_titlebar;
            let has_manual_border =
                !cfg!(target_os = "macos") && !window.is_fullscreen() && !window.is_maximized();
            let (w_pts, h_pts) = compute_stage_viewport_points(
                f32::from(vp.width),
                f32::from(vp.height),
                theme.titlebar_height,
                theme.rail_width,
                show_titlebar,
                show_rail,
                has_manual_border,
            );
            conn.initial_viewport = Some((w_pts, h_pts, window.scale_factor()));
        }

        let view = cx.new(|cx| {
            let mut v = ScreenView::new(
                conn,
                ssh_tunnel,
                scaling,
                sync_clipboard,
                win_map,
                standalone,
                theme,
                window,
                cx,
            );
            if saved_display_title.is_some() {
                v.set_display_title(saved_display_title, cx);
            }
            v
        });

        let sub = cx.subscribe_in(
            &view,
            window,
            move |this, view, event: &ScreenViewEvent, window, cx| match event {
                ScreenViewEvent::TitleChanged(new_title) => {
                    if let Some(tab) = this.tabs.iter_mut().find(|t| t.id == id) {
                        // Keep the user-chosen name from the vault for saved Macs instead of
                        // overwriting it with the remote macOS Bonjour/system desktop name.
                        if tab.saved_host_id.is_none() {
                            tab.title = new_title.clone();
                        }
                    }
                    cx.notify();
                }
                ScreenViewEvent::ToolbarStateChanged => {
                    cx.notify();
                }
                ScreenViewEvent::ScalingChanged(mode) => {
                    if this.config.default_scaling != *mode {
                        this.config.default_scaling = *mode;
                        let _ = this.config.save();
                        this.sync_settings_view(cx);
                    }
                    cx.notify();
                }
                ScreenViewEvent::OpenFileTransfer { host_label, ssh } => {
                    this.open_file_transfer(
                        host_label.clone(),
                        view.clone(),
                        ssh.clone(),
                        window,
                        cx,
                    );
                }
                ScreenViewEvent::HostKeyObserved {
                    fingerprint,
                    replace_existing,
                } => {
                    let host_id = this
                        .tabs
                        .iter()
                        .find(|t| t.id == id)
                        .and_then(|t| t.saved_host_id);
                    if let Some(host_id) = host_id
                        && this.vault.is_unlocked()
                        && let Some(mut host) = this
                            .vault_snapshot
                            .hosts
                            .iter()
                            .find(|h| h.id == host_id)
                            .cloned()
                        && (*replace_existing || host.rsa_host_fingerprint.is_none())
                    {
                        let host_name = host.name.clone();
                        host.rsa_host_fingerprint = Some(fingerprint.clone());
                        if let Err(err) = this.vault.save_host(&mut host) {
                            warn!(%err, host = %host_name, "Failed to persist pinned RSA host key");
                        } else {
                            this.vault_snapshot = this.vault.snapshot();
                            this.sync_observe_grid(cx);
                            if *replace_existing {
                                this.toast = Some(format!(
                                    "Updated pinned RSA host key for {host_name}."
                                ));
                                cx.notify();
                            }
                        }
                    }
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
            saved_host_id,
            title: initial_title,
            icon,
            view,
            _sub: sub,
        });
        self.active_tab = ActiveTab::Session(id);
        self.home_query_focused = false;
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
        self.home_query_focused = false;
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
        self.sidebar_open = !self.sidebar_open;
        self.config.sidebar_open = self.sidebar_open;
        let _ = self.config.save();
        cx.notify();
    }

    fn apply_resolved_theme(&mut self, window: &Window, cx: &mut Context<Self>) {
        self.theme = Theme::resolve(&self.config.theme_id, window.appearance());
        for tab in &self.tabs {
            let t = self.theme.clone();
            tab.view.update(cx, |v, cx| v.set_theme(t, cx));
        }
        self.sync_settings_view(cx);
        self.sync_observe_grid(cx);
        cx.notify();
    }

    fn toggle_theme(&mut self, window: &Window, cx: &mut Context<Self>) {
        let next_id = if self.theme.is_dark {
            "daylight"
        } else {
            "slate"
        };
        self.config.theme_id = next_id.to_string();
        let _ = self.config.save();
        self.apply_resolved_theme(window, cx);
    }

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
    default_hdr: bool,
    video_codec: blick_vault::VideoCodecPreference,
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
    conn.ask_for_permission = host.ask_for_permission;
    conn.expected_rsa_fingerprint = host.rsa_host_fingerprint.clone();
    if host.ask_for_permission {
        conn.requester_name = host.username.clone();
    }
    let virtual_hp = host.resolved_display_mode(default_display_mode).is_virtual_hp();
    conn.virtual_display = virtual_hp;
    conn.high_performance = virtual_hp;
    conn.hdr = virtual_hp && default_hdr;
    conn.preferred_media_codec = crate::media_worker::resolve_preferred_codec(
        video_codec,
        crate::media_worker::host_supports_hevc_decode(),
    );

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
