//! macOS WindowServer global hotkey suppression (`CGSSetGlobalHotKeyOperatingMode`) while a
//! remote Mac session is focused with Keyboard Capture enabled.
//!
//! Setting the operating mode to `2` (disabled except for accessibility) routes macOS system
//! shortcuts (`Cmd+Tab`, `Cmd+Space`, Mission Control, screenshots) straight to Blick so they
//! can be forwarded to the remote Mac — without requiring Accessibility permissions and while
//! leaving VoiceOver / accessibility shortcuts active.

#[cfg(target_os = "macos")]
#[allow(unsafe_code)]
mod imp {
    use std::ffi::{CStr, c_char, c_int, c_void};
    use std::sync::Once;
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

    type CgsConnectionFn = unsafe extern "C" fn() -> c_int;
    type CgsSetHotKeyModeFn = unsafe extern "C" fn(c_int, c_int) -> c_int;

    const RTLD_DEFAULT: *mut c_void = (-2isize) as *mut c_void;
    const HOTKEY_MODE_ENABLED: c_int = 0;
    const HOTKEY_MODE_DISABLED_EXCEPT_ACCESSIBILITY: c_int = 2;

    unsafe extern "C" {
        fn dlsym(handle: *mut c_void, symbol: *const c_char) -> *mut c_void;
        fn atexit(cb: extern "C" fn()) -> c_int;
    }

    static NEXT_OWNER_ID: AtomicU64 = AtomicU64::new(1);
    static ACTIVE_OWNER_ID: AtomicU64 = AtomicU64::new(0);
    static SUPPRESSED: AtomicBool = AtomicBool::new(false);
    static ATEXIT_INIT: Once = Once::new();

    fn lookup_symbol(name: &CStr) -> *mut c_void {
        unsafe { dlsym(RTLD_DEFAULT, name.as_ptr()) }
    }

    fn resolve_fns() -> Option<(CgsConnectionFn, CgsSetHotKeyModeFn)> {
        let conn_ptr = {
            let p = lookup_symbol(c"CGSMainConnectionID");
            if p.is_null() {
                lookup_symbol(c"_CGSDefaultConnection")
            } else {
                p
            }
        };
        let mode_ptr = lookup_symbol(c"CGSSetGlobalHotKeyOperatingMode");
        if conn_ptr.is_null() || mode_ptr.is_null() {
            return None;
        }
        unsafe {
            Some((
                std::mem::transmute::<*mut c_void, CgsConnectionFn>(conn_ptr),
                std::mem::transmute::<*mut c_void, CgsSetHotKeyModeFn>(mode_ptr),
            ))
        }
    }

    fn apply_mode(mode: c_int) -> bool {
        let Some((conn_fn, set_mode_fn)) = resolve_fns() else {
            return false;
        };
        unsafe {
            let cid = conn_fn();
            let _ = set_mode_fn(cid, mode);
        }
        true
    }

    extern "C" fn restore_on_exit() {
        restore_all();
    }

    pub fn next_owner_id() -> u64 {
        NEXT_OWNER_ID.fetch_add(1, Ordering::Relaxed)
    }

    pub fn activate(owner_id: u64) {
        ATEXIT_INIT.call_once(|| unsafe {
            let _ = atexit(restore_on_exit);
        });
        ACTIVE_OWNER_ID.store(owner_id, Ordering::Release);
        if !SUPPRESSED.swap(true, Ordering::AcqRel) && !apply_mode(HOTKEY_MODE_DISABLED_EXCEPT_ACCESSIBILITY) {
            SUPPRESSED.store(false, Ordering::Release);
        }
    }

    pub fn deactivate_if_owner(owner_id: u64) {
        if ACTIVE_OWNER_ID.load(Ordering::Acquire) == owner_id {
            ACTIVE_OWNER_ID.store(0, Ordering::Release);
            if SUPPRESSED.swap(false, Ordering::AcqRel) {
                let _ = apply_mode(HOTKEY_MODE_ENABLED);
            }
        }
    }

    pub fn restore_all() {
        ACTIVE_OWNER_ID.store(0, Ordering::Release);
        if SUPPRESSED.swap(false, Ordering::AcqRel) {
            let _ = apply_mode(HOTKEY_MODE_ENABLED);
        }
    }
}

#[cfg(not(target_os = "macos"))]
mod imp {
    #[inline]
    pub fn next_owner_id() -> u64 {
        0
    }

    #[inline]
    pub fn activate(_owner_id: u64) {}

    #[inline]
    pub fn deactivate_if_owner(_owner_id: u64) {}

    #[inline]
    pub fn restore_all() {}
}

pub use imp::{activate, deactivate_if_owner, next_owner_id, restore_all};
