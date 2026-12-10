use super::keymap::mac_key;
use std::ffi::c_void;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicPtr, Ordering};

type EventRef = *mut c_void;
type TapCallback = extern "C" fn(*mut c_void, u32, EventRef, *mut c_void) -> EventRef;

#[link(name = "ApplicationServices", kind = "framework")]
unsafe extern "C" {
    fn CGEventGetIntegerValueField(event: EventRef, field: u32) -> i64;
    fn CGEventTapCreate(
        tap: u32,
        place: u32,
        options: u32,
        mask: u64,
        callback: TapCallback,
        user: *mut c_void,
    ) -> *mut c_void;
    fn CGEventTapEnable(tap: *mut c_void, enable: bool);
}

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn CFMachPortCreateRunLoopSource(
        allocator: *const c_void,
        port: *mut c_void,
        order: isize,
    ) -> *mut c_void;
    fn CFRunLoopGetCurrent() -> *mut c_void;
    fn CFRunLoopAddSource(run_loop: *mut c_void, source: *mut c_void, mode: *const c_void);
    fn CFRunLoopRun();
    static kCFRunLoopCommonModes: *const c_void;
}

const SESSION_TAP: u32 = 1;
const KEY_DOWN: u32 = 10;
const KEY_UP: u32 = 11;
const TAP_DISABLED_BY_TIMEOUT: u32 = 0xffff_fffe;
const TAP_DISABLED_BY_INPUT: u32 = 0xffff_ffff;
const KEYCODE_FIELD: u32 = 9;
const SOURCE_PID_FIELD: u32 = 41;

static TAP: AtomicPtr<c_void> = AtomicPtr::new(std::ptr::null_mut());
static ON_KEY: OnceLock<fn(u8, bool) -> bool> = OnceLock::new();

fn usage_of_key(code: u16) -> Option<u8> {
    (0x68..0x70).find(|usage| mac_key(*usage) == Some(code))
}

extern "C" fn on_event(
    _proxy: *mut c_void,
    kind: u32,
    event: EventRef,
    _user: *mut c_void,
) -> EventRef {
    if kind == TAP_DISABLED_BY_TIMEOUT || kind == TAP_DISABLED_BY_INPUT {
        let tap = TAP.load(Ordering::Relaxed);
        if !tap.is_null() {
            unsafe { CGEventTapEnable(tap, true) };
        }
        return event;
    }
    if kind != KEY_DOWN && kind != KEY_UP {
        return event;
    }
    let ours = unsafe { CGEventGetIntegerValueField(event, SOURCE_PID_FIELD) }
        == i64::from(std::process::id());
    let code = unsafe { CGEventGetIntegerValueField(event, KEYCODE_FIELD) };
    let usage = u16::try_from(code).ok().and_then(usage_of_key);
    match (ours, usage, ON_KEY.get()) {
        (false, Some(usage), Some(on_key)) if on_key(usage, kind == KEY_DOWN) => {
            std::ptr::null_mut()
        }
        _ => event,
    }
}

pub fn watch(on_key: fn(u8, bool) -> bool) {
    if ON_KEY.set(on_key).is_err() {
        return;
    }
    std::thread::spawn(|| unsafe {
        let mask = (1u64 << KEY_DOWN) | (1u64 << KEY_UP);
        let tap = CGEventTapCreate(SESSION_TAP, 0, 0, mask, on_event, std::ptr::null_mut());
        if tap.is_null() {
            tracing::warn!(
                "Could not watch the macro trigger keys; allow OpenMouse Bridge under Accessibility"
            );
            return;
        }
        TAP.store(tap, Ordering::Relaxed);
        let source = CFMachPortCreateRunLoopSource(std::ptr::null(), tap, 0);
        CFRunLoopAddSource(CFRunLoopGetCurrent(), source, kCFRunLoopCommonModes);
        CGEventTapEnable(tap, true);
        CFRunLoopRun();
    });
}
