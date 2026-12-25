//! Application-wide GPUI actions and platform keybindings.

use gpui::{App, KeyBinding, actions};

actions!(
    blick,
    [
        OpenCommandPalette,
        OpenObserveGrid,
        QuickConnect,
        AddHost,
        OpenSettings,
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

/// Register default platform keybindings on startup.
pub fn bind_default_keys(cx: &mut App) {
    if cfg!(target_os = "macos") {
        cx.bind_keys([
            KeyBinding::new("cmd-k", OpenCommandPalette, None),
            KeyBinding::new("cmd-g", OpenObserveGrid, None),
            KeyBinding::new("cmd-t", QuickConnect, None),
            KeyBinding::new("cmd-shift-c", QuickConnect, None),
            KeyBinding::new("cmd-shift-a", AddHost, None),
            KeyBinding::new("cmd-,", OpenSettings, None),
            KeyBinding::new("cmd-b", ToggleSidebar, None),
            KeyBinding::new("cmd-shift-l", LockVault, None),
            KeyBinding::new("cmd-n", NewWindow, None),
            KeyBinding::new("cmd-w", CloseTab, None),
            KeyBinding::new("cmd-shift-w", CloseWindow, None),
            KeyBinding::new("cmd-shift-]", NextTab, None),
            KeyBinding::new("cmd-shift-[", PrevTab, None),
            KeyBinding::new("ctrl-tab", NextTab, None),
            KeyBinding::new("ctrl-shift-tab", PrevTab, None),
            KeyBinding::new("cmd-shift-p", PopOutSession, None),
            KeyBinding::new("cmd-0", ToggleScaling, None),
            KeyBinding::new("ctrl-alt-g", ToggleKeyboardCapture, None),
            KeyBinding::new("cmd-shift-o", ToggleObserveOnly, None),
            KeyBinding::new("ctrl-cmd-f", ToggleFullScreen, None),
            KeyBinding::new("cmd-q", Quit, None),
        ]);
    } else {
        cx.bind_keys([
            KeyBinding::new("ctrl-k", OpenCommandPalette, None),
            KeyBinding::new("ctrl-shift-g", OpenObserveGrid, None),
            KeyBinding::new("ctrl-shift-t", QuickConnect, None),
            KeyBinding::new("ctrl-shift-c", QuickConnect, None),
            KeyBinding::new("ctrl-shift-a", AddHost, None),
            KeyBinding::new("ctrl-,", OpenSettings, None),
            KeyBinding::new("ctrl-b", ToggleSidebar, None),
            KeyBinding::new("ctrl-shift-l", LockVault, None),
            KeyBinding::new("ctrl-shift-n", NewWindow, None),
            KeyBinding::new("ctrl-shift-w", CloseTab, None),
            KeyBinding::new("ctrl-tab", NextTab, None),
            KeyBinding::new("ctrl-shift-tab", PrevTab, None),
            KeyBinding::new("ctrl-shift-p", PopOutSession, None),
            KeyBinding::new("ctrl-0", ToggleScaling, None),
            KeyBinding::new("ctrl-alt-g", ToggleKeyboardCapture, None),
            KeyBinding::new("ctrl-shift-o", ToggleObserveOnly, None),
            KeyBinding::new("f11", ToggleFullScreen, None),
            KeyBinding::new("alt-f4", Quit, None),
        ]);
    }
}
