use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex, PoisonError},
};

use serde_json::Value;

use super::macros::{Engine, MacroBody};
use crate::config::ApplicationProfile;

pub const F13: u8 = 0x68;
pub const KEYS: u8 = if cfg!(target_os = "macos") { 8 } else { 12 };
const FIRST_SLOT: u16 = 0x100;

type Triggers = BTreeMap<u8, Arc<MacroBody>>;

struct Keys {
    watched: Triggers,
    down: BTreeMap<u8, bool>,
    engine: Option<Engine>,
    stopped: bool,
}

#[derive(Debug, PartialEq)]
enum Verdict {
    Pass,
    Consume,
    Press(Arc<MacroBody>),
    Release,
}

impl Keys {
    fn judge(&mut self, usage: u8, down: bool) -> Verdict {
        if !down {
            return match self.down.remove(&usage) {
                Some(true) => Verdict::Release,
                _ => Verdict::Pass,
            };
        }
        match self.down.get(&usage) {
            Some(true) => return Verdict::Consume,
            Some(false) => return Verdict::Pass,
            None => {}
        }
        let body = self.watched.get(&usage).cloned();
        self.down.insert(usage, body.is_some());
        body.map_or(Verdict::Pass, Verdict::Press)
    }
}

static STATE: Mutex<Keys> = Mutex::new(Keys {
    watched: BTreeMap::new(),
    down: BTreeMap::new(),
    engine: None,
    stopped: false,
});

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
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    if state.stopped || state.watched == next {
        return;
    }
    if let Some(engine) = &state.engine {
        engine.stop_changed(FIRST_SLOT, &state.watched, &next);
    }
    if !next.is_empty() {
        hook::install();
    }
    state.watched = next;
}

pub fn shutdown() {
    let engine = {
        let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
        state.stopped = true;
        state.watched.clear();
        state.engine.take()
    };
    drop(engine);
}

fn on_key(usage: u8, down: bool) -> bool {
    let mut state = STATE.lock().unwrap_or_else(PoisonError::into_inner);
    let slot = FIRST_SLOT + u16::from(usage);
    match state.judge(usage, down) {
        Verdict::Pass => return false,
        Verdict::Consume => {}
        Verdict::Press(body) => state
            .engine
            .get_or_insert_with(|| Engine::start(super::send_key))
            .press(slot, body),
        Verdict::Release => {
            if let Some(engine) = &state.engine {
                engine.release(slot);
            }
        }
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

    fn watching() -> (Keys, Arc<MacroBody>) {
        let body = Arc::new(
            MacroBody::parse(&json!({ "mode": "toggle", "steps": [{ "usage": 4, "down": true }] }))
                .unwrap(),
        );
        let keys = Keys {
            watched: [(F13, Arc::clone(&body))].into(),
            down: BTreeMap::new(),
            engine: None,
            stopped: false,
        };
        (keys, body)
    }

    #[test]
    fn a_held_trigger_key_presses_its_macro_once() {
        let (mut keys, body) = watching();
        assert_eq!(keys.judge(F13, true), Verdict::Press(Arc::clone(&body)));
        assert_eq!(keys.judge(F13, true), Verdict::Consume);
        assert_eq!(keys.judge(F13, false), Verdict::Release);
        assert_eq!(keys.judge(F13, true), Verdict::Press(body));
    }

    #[test]
    fn a_key_keeps_its_treatment_until_it_comes_up() {
        let (mut keys, body) = watching();
        keys.judge(F13, true);
        assert_eq!(keys.judge(F13 + 1, true), Verdict::Pass);
        keys.watched = [(F13 + 1, body)].into();
        assert_eq!(keys.judge(F13 + 1, true), Verdict::Pass);
        assert_eq!(keys.judge(F13 + 1, false), Verdict::Pass);
        assert_eq!(keys.judge(F13, true), Verdict::Consume);
        assert_eq!(keys.judge(F13, false), Verdict::Release);
        assert_eq!(keys.judge(F13, true), Verdict::Pass);
    }

    #[test]
    fn shutting_down_releases_a_running_macro_and_keeps_the_triggers_off() {
        static SENT: Mutex<Vec<(u16, bool)>> = Mutex::new(Vec::new());
        let profile: ApplicationProfile = serde_json::from_value(json!({
            "application": { "name": "Default", "executable": "", "path": "" },
            "device": { "id": "Logitech:Mouse", "name": "Mouse" },
            "settings": { "snapshot": { "triggerMacros": { "104": {
                "mode": "toggle",
                "delays": "after",
                "steps": [{ "usage": 4, "down": true, "delay": 60_000 }, { "usage": 4, "down": false }],
            } } } },
        }))
        .unwrap();
        {
            let mut state = STATE.lock().unwrap();
            state.watched = parse(profile.settings.snapshot.as_ref().unwrap());
            state.engine = Some(Engine::start(|event| {
                SENT.lock().unwrap().push((event.usage, event.down));
            }));
        }
        assert!(on_key(F13, true));
        assert!(on_key(F13, false));
        shutdown();
        assert_eq!(*SENT.lock().unwrap(), [(4, true), (4, false)]);
        update(Some(&profile));
        assert!(STATE.lock().unwrap().watched.is_empty());
    }

    #[test]
    fn keys_nobody_asked_for_pass_through() {
        assert!(!on_key(F13 + 11, true));
        assert!(!on_key(0x04, true));
    }
}
