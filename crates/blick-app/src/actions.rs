//! Application-wide GPUI actions and platform keybindings.
//!
//! Local app shortcuts (`Cmd+W`, `Cmd+Q`, `Cmd+T`, `Cmd+K`, etc.) are scoped to `!RemoteSession`
//! so that when the user is focused inside a connected Mac session, every standard macOS
//! shortcut goes straight to the remote Mac instead of closing or controlling Blick.

use gpui::{App, KeyBinding, actions};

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

const NOT_REMOTE: Option<&str> = Some("!RemoteSession");

/// Register default platform keybindings on startup.
pub fn bind_default_keys(cx: &mut App) {
    if cfg!(target_os = "macos") {
        cx.bind_keys([
            // Always-available escape/fullscreen bindings even while capturing remote input.
            KeyBinding::new("ctrl-alt-g", ToggleKeyboardCapture, None),
            KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
            // Local Blick shortcuts (disabled while focused inside a capturing remote Mac session).
            KeyBinding::new("cmd-k", OpenCommandPalette, NOT_REMOTE),
            KeyBinding::new("cmd-g", OpenObserveGrid, NOT_REMOTE),
            KeyBinding::new("cmd-t", QuickConnect, NOT_REMOTE),
            KeyBinding::new("cmd-shift-c", QuickConnect, NOT_REMOTE),
            KeyBinding::new("cmd-shift-a", AddHost, NOT_REMOTE),
            KeyBinding::new("cmd-,", OpenSettings, NOT_REMOTE),
            KeyBinding::new("cmd-\\", ToggleSidebar, NOT_REMOTE),
            KeyBinding::new("cmd-b", ToggleSidebar, NOT_REMOTE),
            KeyBinding::new("cmd-shift-l", LockVault, NOT_REMOTE),
            KeyBinding::new("cmd-n", NewWindow, NOT_REMOTE),
            KeyBinding::new("cmd-w", CloseTab, NOT_REMOTE),
            KeyBinding::new("cmd-shift-w", CloseWindow, NOT_REMOTE),
            KeyBinding::new("cmd-shift-]", NextTab, NOT_REMOTE),
            KeyBinding::new("cmd-shift-[", PrevTab, NOT_REMOTE),
            KeyBinding::new("ctrl-tab", NextTab, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-tab", PrevTab, NOT_REMOTE),
            KeyBinding::new("cmd-shift-p", PopOutSession, NOT_REMOTE),
            KeyBinding::new("cmd-0", ToggleScaling, NOT_REMOTE),
            KeyBinding::new("cmd-shift-o", ToggleObserveOnly, NOT_REMOTE),
            KeyBinding::new("cmd-q", Quit, NOT_REMOTE),
        ]);
    } else {
        cx.bind_keys([
            KeyBinding::new("ctrl-alt-g", ToggleKeyboardCapture, None),
            KeyBinding::new("f11", ToggleFullScreen, None),
            KeyBinding::new("ctrl-k", OpenCommandPalette, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-g", OpenObserveGrid, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-t", QuickConnect, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-c", QuickConnect, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-a", AddHost, NOT_REMOTE),
            KeyBinding::new("ctrl-,", OpenSettings, NOT_REMOTE),
            KeyBinding::new("ctrl-b", ToggleSidebar, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-l", LockVault, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-n", NewWindow, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-w", CloseTab, NOT_REMOTE),
            KeyBinding::new("ctrl-tab", NextTab, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-tab", PrevTab, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-p", PopOutSession, NOT_REMOTE),
            KeyBinding::new("ctrl-0", ToggleScaling, NOT_REMOTE),
            KeyBinding::new("ctrl-shift-o", ToggleObserveOnly, NOT_REMOTE),
            KeyBinding::new("alt-f4", Quit, NOT_REMOTE),
        ]);
    }
}
