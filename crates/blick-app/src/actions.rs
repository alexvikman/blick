//! Application-wide GPUI actions and platform keybindings.
//!
//! All local workspace shortcuts are bound to the `Workspace` context and explicitly suppressed
//! via `NoAction` in the deeper `RemoteSession` context so that:
//! - Outside a capturing session (Home, Settings, Observe Grid, modals, or Capture OFF), every
//!   shortcut (`Ctrl+K` / `Cmd+K`, `Ctrl+,` / `Cmd+,`, `Ctrl+B`, `Cmd+W`, etc.) fires reliably.
//! - Inside a capturing remote Mac session (`RemoteSession` context), standard shortcuts pass
//!   straight through to the remote Mac instead of closing or controlling Blick.
//! - `Ctrl+Alt+G` (Toggle Keyboard Capture) and `Ctrl+Cmd+F` / `F11` (Full Screen) remain global.

use gpui::{App, KeyBinding, NoAction, actions};

actions!(
    blick,
    [
        OpenCommandPalette,
        OpenObserveGrid,
        QuickConnect,
        AddHost,
        OpenSettings,
        CheckForUpdates,
        ToggleSidebar,
        LockVault,
        NewWindow,
        CloseTab,
        CloseWindow,
        NextTab,
        PrevTab,
        PopOutSession,
        ToggleScaling,
        ToggleKeyboardCapture,
        ToggleObserveOnly,
        ToggleTheme,
        ToggleFullScreen,
        Quit,
    ]
);

const WORKSPACE_CTX: Option<&str> = Some("Workspace");
const REMOTE_CTX: Option<&str> = Some("RemoteSession");

fn build_default_bindings(is_macos: bool) -> Vec<KeyBinding> {
    let mut bindings = Vec::with_capacity(48);

    // Always-available escape & fullscreen bindings even while capturing remote input.
    bindings.push(KeyBinding::new("ctrl-alt-g", ToggleKeyboardCapture, None));
    if is_macos {
        bindings.push(KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None));
    } else {
        bindings.push(KeyBinding::new("f11", ToggleFullScreen, None));
    }

    let passthrough_keys: &[&str] = if is_macos {
        bindings.extend([
            KeyBinding::new("cmd-k", OpenCommandPalette, WORKSPACE_CTX),
            KeyBinding::new("cmd-g", OpenObserveGrid, WORKSPACE_CTX),
            KeyBinding::new("cmd-t", QuickConnect, WORKSPACE_CTX),
            KeyBinding::new("cmd-shift-c", QuickConnect, WORKSPACE_CTX),
            KeyBinding::new("cmd-shift-a", AddHost, WORKSPACE_CTX),
            KeyBinding::new("cmd-,", OpenSettings, WORKSPACE_CTX),
            KeyBinding::new("cmd-\\", ToggleSidebar, WORKSPACE_CTX),
            KeyBinding::new("cmd-b", ToggleSidebar, WORKSPACE_CTX),
            KeyBinding::new("cmd-shift-l", LockVault, WORKSPACE_CTX),
            KeyBinding::new("cmd-n", NewWindow, WORKSPACE_CTX),
            KeyBinding::new("cmd-w", CloseTab, WORKSPACE_CTX),
            KeyBinding::new("cmd-shift-w", CloseWindow, WORKSPACE_CTX),
            KeyBinding::new("cmd-shift-]", NextTab, WORKSPACE_CTX),
            KeyBinding::new("cmd-shift-[", PrevTab, WORKSPACE_CTX),
            KeyBinding::new("ctrl-tab", NextTab, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-tab", PrevTab, WORKSPACE_CTX),
            KeyBinding::new("cmd-shift-p", PopOutSession, WORKSPACE_CTX),
            KeyBinding::new("cmd-0", ToggleScaling, WORKSPACE_CTX),
            KeyBinding::new("cmd-shift-o", ToggleObserveOnly, WORKSPACE_CTX),
            KeyBinding::new("cmd-q", Quit, WORKSPACE_CTX),
        ]);
        &[
            "cmd-k",
            "cmd-g",
            "cmd-t",
            "cmd-shift-c",
            "cmd-shift-a",
            "cmd-,",
            "cmd-\\",
            "cmd-b",
            "cmd-shift-l",
            "cmd-n",
            "cmd-w",
            "cmd-shift-w",
            "cmd-shift-]",
            "cmd-shift-[",
            "ctrl-tab",
            "ctrl-shift-tab",
            "cmd-shift-p",
            "cmd-0",
            "cmd-shift-o",
            "cmd-q",
        ]
    } else {
        bindings.extend([
            KeyBinding::new("ctrl-k", OpenCommandPalette, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-g", OpenObserveGrid, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-t", QuickConnect, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-c", QuickConnect, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-a", AddHost, WORKSPACE_CTX),
            KeyBinding::new("ctrl-,", OpenSettings, WORKSPACE_CTX),
            KeyBinding::new("ctrl-b", ToggleSidebar, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-l", LockVault, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-n", NewWindow, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-w", CloseTab, WORKSPACE_CTX),
            KeyBinding::new("ctrl-tab", NextTab, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-tab", PrevTab, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-p", PopOutSession, WORKSPACE_CTX),
            KeyBinding::new("ctrl-0", ToggleScaling, WORKSPACE_CTX),
            KeyBinding::new("ctrl-shift-o", ToggleObserveOnly, WORKSPACE_CTX),
            KeyBinding::new("alt-f4", Quit, WORKSPACE_CTX),
        ]);
        &[
            "ctrl-k",
            "ctrl-shift-g",
            "ctrl-shift-t",
            "ctrl-shift-c",
            "ctrl-shift-a",
            "ctrl-,",
            "ctrl-b",
            "ctrl-shift-l",
            "ctrl-shift-n",
            "ctrl-shift-w",
            "ctrl-tab",
            "ctrl-shift-tab",
            "ctrl-shift-p",
            "ctrl-0",
            "ctrl-shift-o",
            "alt-f4",
        ]
    };

    // Suppress workspace shortcuts inside capturing remote Mac sessions so the raw KeyDownEvent
    // is delivered directly to `ScreenView::on_key_down` and forwarded over RFB.
    for key in passthrough_keys {
        bindings.push(KeyBinding::new(key, NoAction, REMOTE_CTX));
    }

    bindings
}

/// Register default platform keybindings on startup.
pub fn bind_default_keys(cx: &mut App) {
    cx.bind_keys(build_default_bindings(cfg!(target_os = "macos")));
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{KeyContext, Keymap, Keystroke};

    #[test]
    fn windows_and_macos_shortcuts_fire_in_workspace_and_pass_through_in_remote_session() {
        let ws_only = [KeyContext::parse("Workspace").unwrap()];
        let ws_and_remote = [
            KeyContext::parse("Workspace").unwrap(),
            KeyContext::parse("RemoteSession").unwrap(),
        ];

        // Windows keymap: Ctrl+K fires in Workspace, is suppressed in RemoteSession, Ctrl+Alt+G fires everywhere.
        let win_map = Keymap::new(build_default_bindings(false));
        let ctrl_k = [Keystroke::parse("ctrl-k").unwrap()];
        let ctrl_alt_g = [Keystroke::parse("ctrl-alt-g").unwrap()];
        let f11 = [Keystroke::parse("f11").unwrap()];

        let (ws_hits, _) = win_map.bindings_for_input(&ctrl_k, &ws_only);
        assert_eq!(ws_hits.len(), 1);
        assert!(ws_hits[0].action().partial_eq(&OpenCommandPalette));

        let (remote_hits, _) = win_map.bindings_for_input(&ctrl_k, &ws_and_remote);
        assert!(remote_hits.is_empty(), "Ctrl+K must pass through in RemoteSession");

        let (cap_hits, _) = win_map.bindings_for_input(&ctrl_alt_g, &ws_and_remote);
        assert_eq!(cap_hits.len(), 1);
        assert!(cap_hits[0].action().partial_eq(&ToggleKeyboardCapture));

        let (fs_hits, _) = win_map.bindings_for_input(&f11, &ws_and_remote);
        assert_eq!(fs_hits.len(), 1);
        assert!(fs_hits[0].action().partial_eq(&ToggleFullScreen));

        // macOS keymap: Cmd+K and Cmd+W fire in Workspace and pass through in RemoteSession.
        let mac_map = Keymap::new(build_default_bindings(true));
        let cmd_k = [Keystroke::parse("cmd-k").unwrap()];
        let cmd_w = [Keystroke::parse("cmd-w").unwrap()];
        assert_eq!(mac_map.bindings_for_input(&cmd_k, &ws_only).0.len(), 1);
        assert!(mac_map.bindings_for_input(&cmd_k, &ws_and_remote).0.is_empty());
        assert_eq!(mac_map.bindings_for_input(&cmd_w, &ws_only).0.len(), 1);
        assert!(mac_map.bindings_for_input(&cmd_w, &ws_and_remote).0.is_empty());
    }
}
