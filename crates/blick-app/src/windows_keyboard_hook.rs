//! Windows low-level keyboard hook (`WH_KEYBOARD_LL`) for capturing `VK_LWIN` / `VK_RWIN`
//! while a remote Mac session is focused with Keyboard Capture enabled.
//!
//! Without a low-level hook, the Windows Shell intercepts `Win` (Start Menu) and `Win+<key>`
//! chords (`Win+Space`, `Win+W`, `Win+Q`, `Win+E`, `Win+D`, `Win+Tab`) before `WndProc`
//! ever receives them. Swallowing `VK_LWIN`/`VK_RWIN` only while Blick is the foreground
//! window and actively capturing keeps the Windows Start Menu closed and delivers the physical
//! Win modifier (`Cmd` on the remote Mac) + subsequent keys reliably.

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod imp {
    use std::ffi::c_void;
    use std::ptr;
    use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64, Ordering};
    use std::sync::{Mutex, Once};

    use tokio::sync::mpsc::UnboundedSender;

    type Lresult = isize;
    type Wparam = usize;
    type Lparam = isize;
    type Hhook = *mut c_void;
    type Hinstance = *mut c_void;
    type Hwnd = *mut c_void;
    type Bool = i32;
    type Dword = u32;
    type Uint = u32;

    const WH_KEYBOARD_LL: i32 = 13;
    const WM_KEYDOWN: usize = 0x0100;
    const WM_KEYUP: usize = 0x0101;
    const WM_SYSKEYDOWN: usize = 0x0104;
    const WM_SYSKEYUP: usize = 0x0105;
    const VK_LWIN: u32 = 0x5B;
    const VK_RWIN: u32 = 0x5C;
    const LLKHF_INJECTED: u32 = 0x10;

    const BIT_LWIN: u8 = 1 << 0;
    const BIT_RWIN: u8 = 1 << 1;

    #[allow(dead_code)]
    #[repr(C)]
    struct KbdLlHookStruct {
        vk_code: Dword,
        scan_code: Dword,
        flags: Dword,
        time: Dword,
        extra_info: usize,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[allow(dead_code)]
    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: Uint,
        wparam: Wparam,
        lparam: Lparam,
        time: Dword,
        pt: Point,
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn SetWindowsHookExW(
            id_hook: i32,
            lpfn: unsafe extern "system" fn(i32, Wparam, Lparam) -> Lresult,
            hmod: Hinstance,
            dw_thread_id: Dword,
        ) -> Hhook;
        fn UnhookWindowsHookEx(hhk: Hhook) -> Bool;
        fn CallNextHookEx(hhk: Hhook, n_code: i32, wparam: Wparam, lparam: Lparam) -> Lresult;
        fn GetForegroundWindow() -> Hwnd;
        fn GetWindowThreadProcessId(hwnd: Hwnd, lpdw_process_id: *mut Dword) -> Dword;
        fn GetMessageW(
            lp_msg: *mut Msg,
            hwnd: Hwnd,
            w_msg_filter_min: Uint,
            w_msg_filter_max: Uint,
        ) -> Bool;
        fn TranslateMessage(lp_msg: *const Msg) -> Bool;
        fn DispatchMessageW(lp_msg: *const Msg) -> Lresult;
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetCurrentProcessId() -> Dword;
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
    }

    static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);
    static ACTIVE_OWNER_ID: AtomicU64 = AtomicU64::new(0);
    static CAPTURE_ACTIVE: AtomicBool = AtomicBool::new(false);
    /// Bitmask of Win keys currently held *for the active remote session* (`BIT_LWIN | BIT_RWIN`).
    static WIN_HELD_MASK: AtomicU8 = AtomicU8::new(0);
    /// Bitmask of physical Win keys whose `WM_KEYDOWN` was swallowed by our hook.
    /// Kept across focus loss so the matching `WM_KEYUP` is still swallowed instead of
    /// leaking an orphan Win key-up to the Windows Shell (which would open the Start Menu).
    static SWALLOWED_DOWN_MASK: AtomicU8 = AtomicU8::new(0);
    static OUR_PID: AtomicU32 = AtomicU32::new(0);
    static HOOK_INIT: Once = Once::new();
    static ACTIVE_TX: Mutex<Option<UnboundedSender<bool>>> = Mutex::new(None);

    pub fn next_owner_id() -> u64 {
        NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn is_win_held() -> bool {
        WIN_HELD_MASK.load(Ordering::Acquire) != 0
    }

    pub fn activate(owner_id: u64, tx: UnboundedSender<bool>) {
        ensure_hook_installed();
        if let Ok(mut guard) = ACTIVE_TX.lock() {
            *guard = Some(tx);
        }
        ACTIVE_OWNER_ID.store(owner_id, Ordering::Release);
        CAPTURE_ACTIVE.store(true, Ordering::Release);
    }

    pub fn deactivate_if_owner(owner_id: u64) {
        if ACTIVE_OWNER_ID.load(Ordering::Acquire) == owner_id {
            CAPTURE_ACTIVE.store(false, Ordering::Release);
            WIN_HELD_MASK.store(0, Ordering::Release);
            ACTIVE_OWNER_ID.store(0, Ordering::Release);
            if let Ok(mut guard) = ACTIVE_TX.lock() {
                *guard = None;
            }
        }
    }

    fn ensure_hook_installed() {
        HOOK_INIT.call_once(|| {
            let pid = unsafe { GetCurrentProcessId() };
            OUR_PID.store(pid, Ordering::Release);
            let _ = std::thread::Builder::new()
                .name("blick-win-kbd-hook".to_string())
                .spawn(|| unsafe {
                    let hmod = GetModuleHandleW(ptr::null());
                    let hook = SetWindowsHookExW(WH_KEYBOARD_LL, ll_keyboard_proc, hmod, 0);
                    if hook.is_null() {
                        tracing::warn!("Failed to install Windows WH_KEYBOARD_LL hook");
                        return;
                    }
                    let mut msg = Msg {
                        hwnd: ptr::null_mut(),
                        message: 0,
                        wparam: 0,
                        lparam: 0,
                        time: 0,
                        pt: Point { x: 0, y: 0 },
                    };
                    while GetMessageW(&mut msg, ptr::null_mut(), 0, 0) > 0 {
                        let _ = TranslateMessage(&msg);
                        let _ = DispatchMessageW(&msg);
                    }
                    let _ = UnhookWindowsHookEx(hook);
                });
        });
    }

    #[inline]
    fn is_our_window_foreground() -> bool {
        let fg = unsafe { GetForegroundWindow() };
        if fg.is_null() {
            return false;
        }
        let mut fg_pid: Dword = 0;
        let _ = unsafe { GetWindowThreadProcessId(fg, &mut fg_pid) };
        fg_pid != 0 && fg_pid == OUR_PID.load(Ordering::Acquire)
    }

    #[inline]
    fn notify_win_state(down: bool) {
        // Lock hold time in `activate`/`deactivate_if_owner` is a single pointer swap (~5 ns),
        // so blocking lock avoids dropping a Win-release event under transient contention.
        if let Ok(guard) = ACTIVE_TX.lock()
            && let Some(ref tx) = *guard
        {
            let _ = tx.send(down);
        }
    }

    #[inline]
    fn win_bit_for_vk(vk_code: u32) -> u8 {
        match vk_code {
            VK_LWIN => BIT_LWIN,
            VK_RWIN => BIT_RWIN,
            _ => 0,
        }
    }

    /// Pure state transition helper (also unit-tested directly) returning
    /// `(swallow_event, notify_remote_opt)`.
    #[inline]
    pub(super) fn process_win_key_transition(
        bit: u8,
        is_down: bool,
        is_up: bool,
        capture_active: bool,
        our_foreground: bool,
        held_mask: &AtomicU8,
        swallowed_mask: &AtomicU8,
    ) -> (bool, Option<bool>) {
        if bit == 0 {
            return (false, None);
        }
        if is_up {
            let prev_swallowed = swallowed_mask.fetch_and(!bit, Ordering::AcqRel);
            let prev_held = held_mask.fetch_and(!bit, Ordering::AcqRel);
            let now_held = prev_held & !bit;
            let notify = if prev_held != 0 && now_held == 0 {
                Some(false)
            } else {
                None
            };
            let swallow = (prev_swallowed & bit) != 0 || (prev_held & bit) != 0;
            return (swallow, notify);
        }
        if is_down && capture_active && our_foreground {
            swallowed_mask.fetch_or(bit, Ordering::AcqRel);
            let prev_held = held_mask.fetch_or(bit, Ordering::AcqRel);
            let notify = if prev_held == 0 { Some(true) } else { None };
            return (true, notify);
        }
        (false, None)
    }

    unsafe extern "system" fn ll_keyboard_proc(
        code: i32,
        wparam: Wparam,
        lparam: Lparam,
    ) -> Lresult {
        if code >= 0 && lparam != 0 {
            let kb = unsafe { &*(lparam as *const KbdLlHookStruct) };
            let bit = win_bit_for_vk(kb.vk_code);
            let injected = (kb.flags & LLKHF_INJECTED) != 0;

            if bit != 0 && !injected {
                let is_down = wparam == WM_KEYDOWN || wparam == WM_SYSKEYDOWN;
                let is_up = wparam == WM_KEYUP || wparam == WM_SYSKEYUP;
                let (swallow, notify) = process_win_key_transition(
                    bit,
                    is_down,
                    is_up,
                    CAPTURE_ACTIVE.load(Ordering::Acquire),
                    is_down && is_our_window_foreground(),
                    &WIN_HELD_MASK,
                    &SWALLOWED_DOWN_MASK,
                );
                if let Some(down) = notify {
                    notify_win_state(down);
                }
                if swallow {
                    return 1;
                }
            }
        }
        unsafe { CallNextHookEx(ptr::null_mut(), code, wparam, lparam) }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn focus_loss_while_holding_win_still_swallows_orphan_keyup() {
            let held = AtomicU8::new(0);
            let swallowed = AtomicU8::new(0);

            // Press LWin while capturing in foreground -> swallowed + notifies remote true.
            assert_eq!(
                process_win_key_transition(BIT_LWIN, true, false, true, true, &held, &swallowed),
                (true, Some(true))
            );
            assert_eq!(held.load(Ordering::Acquire), BIT_LWIN);

            // Simulate focus loss (`deactivate_if_owner` clears `held`, keeps `swallowed`).
            held.store(0, Ordering::Release);

            // Releasing LWin after focus loss must STILL swallow the orphan KEYUP (no Start Menu)
            // without sending a duplicate remote notification.
            assert_eq!(
                process_win_key_transition(BIT_LWIN, false, true, false, false, &held, &swallowed),
                (true, None)
            );
            assert_eq!(swallowed.load(Ordering::Acquire), 0);
        }

        #[test]
        fn simultaneous_lwin_and_rwin_track_independently() {
            let held = AtomicU8::new(0);
            let swallowed = AtomicU8::new(0);

            // Press LWin, then RWin.
            assert_eq!(
                process_win_key_transition(BIT_LWIN, true, false, true, true, &held, &swallowed),
                (true, Some(true))
            );
            assert_eq!(
                process_win_key_transition(BIT_RWIN, true, false, true, true, &held, &swallowed),
                (true, None)
            );

            // Release LWin while RWin is still down: swallowed, remote stays held.
            assert_eq!(
                process_win_key_transition(BIT_LWIN, false, true, true, true, &held, &swallowed),
                (true, None)
            );
            assert_eq!(held.load(Ordering::Acquire), BIT_RWIN);

            // Release RWin: swallowed AND notifies remote false.
            assert_eq!(
                process_win_key_transition(BIT_RWIN, false, true, true, true, &held, &swallowed),
                (true, Some(false))
            );
            assert_eq!(held.load(Ordering::Acquire), 0);
            assert_eq!(swallowed.load(Ordering::Acquire), 0);
        }
    }
}

#[cfg(not(target_os = "windows"))]
mod imp {
    use tokio::sync::mpsc::UnboundedSender;

    #[inline]
    pub fn next_owner_id() -> u64 {
        0
    }

    #[inline]
    pub fn is_win_held() -> bool {
        false
    }

    #[inline]
    pub fn activate(_owner_id: u64, _tx: UnboundedSender<bool>) {}

    #[inline]
    pub fn deactivate_if_owner(_owner_id: u64) {}
}

pub use imp::{activate, deactivate_if_owner, is_win_held, next_owner_id};
