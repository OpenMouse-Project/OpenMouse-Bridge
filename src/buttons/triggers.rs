use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, OnceLock, PoisonError},
};

use serde_json::Value;

use super::macros::{Engine, MacroBody};
use crate::config::ApplicationProfile;

pub const F13: u8 = 0x68;
pub const KEYS: u8 = if cfg!(target_os = "macos") { 8 } else { 12 };

type Triggers = BTreeMap<u8, Arc<MacroBody>>;

static WATCHED: Mutex<Triggers> = Mutex::new(BTreeMap::new());

pub fn parse(snapshot: &Value) -> Triggers {
    snapshot
        .get("triggerMacros")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
        .filter_map(|(key, body)| {
            let usage = key
                .parse::<u8>()
                .ok()
                .filter(|u| (F13..F13 + KEYS).contains(u))?;
            Some((usage, Arc::new(MacroBody::parse(body)?)))
        })
        .collect()
}

pub fn update(default: Option<&ApplicationProfile>) {
    let next = default
        .filter(|profile| profile.enabled)
        .and_then(|profile| profile.settings.snapshot.as_ref())
        .map(parse)
        .unwrap_or_default();
    let mut watched = WATCHED.lock().unwrap_or_else(PoisonError::into_inner);
    if *watched == next {
        return;
    }
    if let Some(engine) = ENGINE.get() {
        engine.stop_all();
    }
    if !next.is_empty() {
        hook::install();
    }
    *watched = next;
}

static ENGINE: OnceLock<Engine> = OnceLock::new();

fn on_key(usage: u8, down: bool) -> bool {
    let body = WATCHED
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(&usage)
        .cloned();
    let Some(body) = body else {
        return false;
    };
    let engine = ENGINE.get_or_init(|| Engine::start(super::send_key));
    let slot = 0x100 + u16::from(usage);
    if down {
        engine.press(slot, body);
    } else {
        engine.release(slot);
    }
    true
}

#[cfg(target_os = "windows")]
mod hook {
    use std::sync::Once;

    use windows_sys::Win32::{
        Foundation::{LPARAM, LRESULT, WPARAM},
        System::LibraryLoader::GetModuleHandleW,
        UI::WindowsAndMessaging::{
            CallNextHookEx, GetMessageW, HC_ACTION, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
            SetWindowsHookExW, WH_KEYBOARD_LL, WM_KEYDOWN, WM_SYSKEYDOWN,
        },
    };

    use super::{F13, KEYS, on_key};

    const VK_F13: u32 = 0x7c;

    pub fn install() {
        static INSTALL: Once = Once::new();
        INSTALL.call_once(|| {
            std::thread::spawn(|| unsafe {
                let module = GetModuleHandleW(std::ptr::null());
                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(on_event), module, 0);
                if hook.is_null() {
                    tracing::warn!("Could not watch the macro trigger keys");
                    return;
                }
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {}
            });
        });
    }

    unsafe extern "system" fn on_event(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
        if code == HC_ACTION as i32 {
            let info = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            let index = info.vkCode.wrapping_sub(VK_F13);
            if info.flags & LLKHF_INJECTED == 0 && index < u32::from(KEYS) {
                let down = wparam == WM_KEYDOWN as WPARAM || wparam == WM_SYSKEYDOWN as WPARAM;
                if on_key(F13 + index as u8, down) {
                    return 1;
                }
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }
}

#[cfg(target_os = "linux")]
mod hook {
    pub fn install() {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| super::super::trigger_linux::watch(super::on_key));
    }
}

#[cfg(target_os = "macos")]
mod hook {
    pub fn install() {
        static INSTALL: std::sync::Once = std::sync::Once::new();
        INSTALL.call_once(|| super::super::trigger_macos::watch(super::on_key));
    }
}

#[cfg(not(any(target_os = "windows", target_os = "linux", target_os = "macos")))]
mod hook {
    pub fn install() {}
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn only_f13_and_up_with_a_playable_macro_become_triggers() {
        let tap = json!({ "mode": "toggle", "steps": [{ "usage": 4, "down": true }, { "usage": 4, "down": false, "delay": 30 }] });
        let parsed = parse(&json!({ "triggerMacros": {
            "104": tap,
            "105": { "mode": "toggle", "steps": [] },
            "4": tap,
            "200": tap,
            "F13": tap,
        } }));
        assert_eq!(parsed.keys().copied().collect::<Vec<_>>(), [F13]);
        assert_eq!(parsed[&F13].steps.len(), 2);
        assert!(parse(&json!({})).is_empty());
    }

    #[test]
    fn keys_nobody_asked_for_pass_through() {
        assert!(!on_key(F13 + 11, true));
        assert!(!on_key(0x04, true));
    }
}
