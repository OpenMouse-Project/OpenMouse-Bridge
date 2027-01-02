use serde::{Deserialize, Serialize};
use std::path::PathBuf;
use std::sync::{OnceLock, RwLock};

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct TextMacroEntry {
    pub id: String,
    pub name: String,
    pub vk: u32,
    pub text: String,
    pub enabled: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct TextMacroListPayload {
    pub macros: Vec<TextMacroEntry>,
}

static STATE: OnceLock<RwLock<Vec<TextMacroEntry>>> = OnceLock::new();
static INITIALIZED: OnceLock<()> = OnceLock::new();

fn store_path() -> Option<PathBuf> {
    #[cfg(target_os = "windows")]
    let base = std::env::var_os("APPDATA").map(PathBuf::from);
    #[cfg(not(target_os = "windows"))]
    let base = std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config"));
    base.map(|dir| {
        dir.join("OpenMouse")
            .join("OpenMouse Bridge")
            .join("config")
            .join("text_macros.json")
    })
}

fn load_from_disk() -> Vec<TextMacroEntry> {
    let Some(path) = store_path() else {
        return Vec::new();
    };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<TextMacroEntry>>(&raw).unwrap_or_default()
}

fn save_to_disk(entries: &[TextMacroEntry]) -> Result<(), String> {
    let Some(path) = store_path() else {
        return Err("Could not determine OpenMouse config directory".into());
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| format!("Failed to create config dir: {e}"))?;
    }
    let json = serde_json::to_string_pretty(entries)
        .map_err(|e| format!("Failed to serialize text macros: {e}"))?;
    std::fs::write(path, json).map_err(|e| format!("Failed to write text macros: {e}"))
}

fn state() -> &'static RwLock<Vec<TextMacroEntry>> {
    let lock = STATE.get_or_init(|| RwLock::new(load_from_disk()));
    INITIALIZED.get_or_init(|| {
        let has_enabled = lock
            .read()
            .map(|list| {
                list.iter()
                    .any(|m| m.enabled && !m.text.is_empty() && m.vk != 0)
            })
            .unwrap_or(false);
        if has_enabled {
            ensure_hook_started();
        }
    });
    lock
}

pub fn list_text_macros() -> TextMacroListPayload {
    let macros = state()
        .read()
        .map(|guard| guard.clone())
        .unwrap_or_default();
    TextMacroListPayload { macros }
}

pub fn set_text_macros(payload: TextMacroListPayload) -> Result<TextMacroListPayload, String> {
    let sanitized: Vec<TextMacroEntry> = payload
        .macros
        .into_iter()
        .filter(|m| !m.id.trim().is_empty())
        .collect();
    if let Ok(mut guard) = state().write() {
        save_to_disk(&sanitized)?;
        *guard = sanitized.clone();
        clear_held_trigger();
        if sanitized
            .iter()
            .any(|m| m.enabled && !m.text.is_empty() && m.vk != 0)
        {
            ensure_hook_started();
        } else {
            stop_hook();
        }
    }
    Ok(TextMacroListPayload { macros: sanitized })
}

#[cfg(target_os = "windows")]
mod win_hook {
    use super::state;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc::{self, Sender};
    use std::sync::{Mutex, OnceLock};
    use windows_sys::Win32::Foundation::{GlobalFree, HANDLE, HGLOBAL, LPARAM, LRESULT, WPARAM};
    use windows_sys::Win32::System::DataExchange::{
        CloseClipboard, EmptyClipboard, EnumClipboardFormats, GetClipboardData,
        GetClipboardSequenceNumber, OpenClipboard, SetClipboardData,
    };
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::System::Memory::{
        GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
    };
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
        GetAsyncKeyState, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYEVENTF_KEYUP, SendInput,
        VK_CONTROL, VK_LWIN, VK_MENU, VK_RWIN,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CallNextHookEx, DispatchMessageW, GetMessageW, KBDLLHOOKSTRUCT, LLKHF_INJECTED, MSG,
        PostThreadMessageW, SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
        WH_KEYBOARD_LL, WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
    };

    const CF_UNICODETEXT: u32 = 13;
    static TX: OnceLock<Sender<String>> = OnceLock::new();
    static HOOK_THREAD_ID: Mutex<Option<u32>> = Mutex::new(None);
    static HOOK_STOP_REQUESTED: AtomicBool = AtomicBool::new(false);
    static HELD_TRIGGER_VK: AtomicU32 = AtomicU32::new(0);

    unsafe extern "system" fn ll_keyboard_proc(
        code: i32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        let msg_id = wparam as u32;
        if code >= 0
            && (msg_id == WM_KEYDOWN
                || msg_id == WM_SYSKEYDOWN
                || msg_id == WM_KEYUP
                || msg_id == WM_SYSKEYUP)
        {
            let kb = unsafe { &*(lparam as *const KBDLLHOOKSTRUCT) };
            if (kb.flags & LLKHF_INJECTED) == 0 {
                if msg_id == WM_KEYUP || msg_id == WM_SYSKEYUP {
                    if HELD_TRIGGER_VK
                        .compare_exchange(kb.vkCode, 0, Ordering::AcqRel, Ordering::Relaxed)
                        .is_ok()
                    {
                        return 1;
                    }
                    return unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) };
                }
                let modifier_held = unsafe {
                    GetAsyncKeyState(VK_CONTROL as i32) < 0
                        || GetAsyncKeyState(VK_MENU as i32) < 0
                        || GetAsyncKeyState(VK_LWIN as i32) < 0
                        || GetAsyncKeyState(VK_RWIN as i32) < 0
                };
                if !modifier_held
                    && let Ok(guard) = state().read()
                    && let Some(entry) = guard
                        .iter()
                        .find(|m| m.enabled && m.vk == kb.vkCode && !m.text.is_empty())
                {
                    if HELD_TRIGGER_VK.swap(kb.vkCode, Ordering::AcqRel) != kb.vkCode {
                        tracing::info!(vk = kb.vkCode, id = %entry.id, "text_macros: trigger matched");
                        if let Some(tx) = TX.get() {
                            let _ = tx.send(entry.text.clone());
                        }
                    }
                    return 1;
                }
            }
        }
        unsafe { CallNextHookEx(std::ptr::null_mut(), code, wparam, lparam) }
    }

    fn backup_clipboard_formats() -> Option<Vec<(u32, Vec<u8>)>> {
        const MAX_FORMAT_BYTES: usize = 32 * 1024 * 1024;
        // Skip GDI/handle-backed formats that are not HGLOBAL memory blocks.
        const SKIP_FORMATS: [u32; 4] = [2, 3, 9, 14];
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return None;
            }
            let mut saved = Vec::new();
            let mut fmt = EnumClipboardFormats(0);
            while fmt != 0 {
                if !SKIP_FORMATS.contains(&fmt) && !(0x0200..=0x03FF).contains(&fmt) {
                    let handle = GetClipboardData(fmt);
                    if !handle.is_null() {
                        let size = GlobalSize(handle as HGLOBAL);
                        if size > 0 && size <= MAX_FORMAT_BYTES {
                            let ptr = GlobalLock(handle as HGLOBAL) as *const u8;
                            if !ptr.is_null() {
                                let bytes = std::slice::from_raw_parts(ptr, size).to_vec();
                                saved.push((fmt, bytes));
                                GlobalUnlock(handle as HGLOBAL);
                            }
                        }
                    }
                }
                fmt = EnumClipboardFormats(fmt);
            }
            CloseClipboard();
            Some(saved)
        }
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum ClipboardWriteStatus {
        Ok,
        NotCleared,
        FailedAfterClear,
    }

    fn restore_clipboard_formats(formats: &[(u32, Vec<u8>)], expected_seq: Option<u32>) -> bool {
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return false;
            }
            if let Some(seq) = expected_seq
                && GetClipboardSequenceNumber() != seq
            {
                CloseClipboard();
                return false;
            }
            EmptyClipboard();
            for (fmt, bytes) in formats {
                let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes.len());
                if hmem.is_null() {
                    continue;
                }
                let dst = GlobalLock(hmem) as *mut u8;
                if dst.is_null() {
                    GlobalFree(hmem);
                    continue;
                }
                std::ptr::copy_nonoverlapping(bytes.as_ptr(), dst, bytes.len());
                GlobalUnlock(hmem);
                if SetClipboardData(*fmt, hmem as HANDLE).is_null() {
                    GlobalFree(hmem);
                }
            }
            CloseClipboard();
            true
        }
    }

    fn write_clipboard_utf16(utf16_nul: &[u16]) -> ClipboardWriteStatus {
        unsafe {
            if OpenClipboard(std::ptr::null_mut()) == 0 {
                return ClipboardWriteStatus::NotCleared;
            }
            let bytes = std::mem::size_of_val(utf16_nul);
            let hmem = GlobalAlloc(GMEM_MOVEABLE, bytes);
            if hmem.is_null() {
                CloseClipboard();
                return ClipboardWriteStatus::NotCleared;
            }
            let dst = GlobalLock(hmem) as *mut u16;
            if dst.is_null() {
                GlobalFree(hmem);
                CloseClipboard();
                return ClipboardWriteStatus::NotCleared;
            }
            std::ptr::copy_nonoverlapping(utf16_nul.as_ptr(), dst, utf16_nul.len());
            GlobalUnlock(hmem);
            EmptyClipboard();
            let ok = !SetClipboardData(CF_UNICODETEXT, hmem as HANDLE).is_null();
            if !ok {
                GlobalFree(hmem);
            }
            CloseClipboard();
            if ok {
                ClipboardWriteStatus::Ok
            } else {
                ClipboardWriteStatus::FailedAfterClear
            }
        }
    }

    fn send_unicode_text(text: &str) {
        std::thread::sleep(std::time::Duration::from_millis(15));
        let prev = backup_clipboard_formats();
        let mut utf16: Vec<u16> = text.encode_utf16().collect();
        utf16.push(0);
        match write_clipboard_utf16(&utf16) {
            ClipboardWriteStatus::Ok => {}
            ClipboardWriteStatus::NotCleared => {
                tracing::warn!("text_macros: failed to open/prepare clipboard");
                return;
            }
            ClipboardWriteStatus::FailedAfterClear => {
                tracing::warn!("text_macros: failed to write clipboard after clear");
                if let Some(prev_formats) = prev {
                    let _ = restore_clipboard_formats(&prev_formats, None);
                }
                return;
            }
        }
        let seq_after_write = unsafe { GetClipboardSequenceNumber() };
        let ctrl_v = [
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_CONTROL,
                        wScan: 0,
                        dwFlags: 0,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0x56, // 'V'
                        wScan: 0,
                        dwFlags: 0,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: 0x56,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
            INPUT {
                r#type: INPUT_KEYBOARD,
                Anonymous: INPUT_0 {
                    ki: KEYBDINPUT {
                        wVk: VK_CONTROL,
                        wScan: 0,
                        dwFlags: KEYEVENTF_KEYUP,
                        time: 0,
                        dwExtraInfo: 0,
                    },
                },
            },
        ];
        let sent = unsafe {
            SendInput(
                ctrl_v.len() as u32,
                ctrl_v.as_ptr(),
                std::mem::size_of::<INPUT>() as i32,
            )
        };
        tracing::info!(sent, "text_macros: Ctrl+V paste sent");
        if sent != ctrl_v.len() as u32 {
            tracing::warn!(
                expected = ctrl_v.len(),
                sent,
                "text_macros: SendInput incomplete"
            );
        }
        if let Some(prev_formats) = prev {
            std::thread::sleep(std::time::Duration::from_millis(90));
            let _ = restore_clipboard_formats(&prev_formats, Some(seq_after_write));
        }
    }

    pub fn clear_held_trigger() {
        HELD_TRIGGER_VK.store(0, Ordering::Release);
    }

    fn ensure_sender_started() {
        TX.get_or_init(|| {
            let (tx, rx) = mpsc::channel::<String>();
            std::thread::Builder::new()
                .name("dareu-text-macro-sender".into())
                .spawn(move || {
                    while let Ok(text) = rx.recv() {
                        send_unicode_text(&text);
                    }
                })
                .ok();
            tx
        });
    }

    pub fn ensure_hook_started() {
        ensure_sender_started();
        HOOK_STOP_REQUESTED.store(false, Ordering::Release);
        let Ok(mut guard) = HOOK_THREAD_ID.lock() else {
            return;
        };
        if guard.is_some() {
            return;
        }
        *guard = Some(0);
        drop(guard);
        std::thread::Builder::new()
            .name("dareu-text-macro-hook".into())
            .spawn(|| unsafe {
                let tid = GetCurrentThreadId();
                let hmod = GetModuleHandleW(std::ptr::null());
                let hook = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), hmod, 0);
                if hook.is_null() {
                    if let Ok(mut g) = HOOK_THREAD_ID.lock() {
                        *g = None;
                    }
                    tracing::warn!("text_macros: failed to install WH_KEYBOARD_LL hook");
                    return;
                }
                if HOOK_STOP_REQUESTED.load(Ordering::Acquire) {
                    UnhookWindowsHookEx(hook);
                    if let Ok(mut g) = HOOK_THREAD_ID.lock() {
                        *g = None;
                    }
                    return;
                }
                if let Ok(mut g) = HOOK_THREAD_ID.lock() {
                    *g = Some(tid);
                }
                tracing::info!("text_macros: WH_KEYBOARD_LL hook installed");
                let mut msg: MSG = std::mem::zeroed();
                while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
                    TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                UnhookWindowsHookEx(hook);
                if let Ok(mut g) = HOOK_THREAD_ID.lock() {
                    *g = None;
                }
                tracing::info!("text_macros: WH_KEYBOARD_LL hook uninstalled");
            })
            .ok();
    }

    pub fn stop_hook() {
        HOOK_STOP_REQUESTED.store(true, Ordering::Release);
        let tid = HOOK_THREAD_ID
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .unwrap_or(0);
        if tid != 0 {
            unsafe {
                PostThreadMessageW(tid, WM_QUIT, 0, 0);
            }
        }
    }
}

#[cfg(target_os = "windows")]
use win_hook::{clear_held_trigger, ensure_hook_started, stop_hook};

#[cfg(not(target_os = "windows"))]
fn clear_held_trigger() {}

#[cfg(not(target_os = "windows"))]
fn ensure_hook_started() {}

#[cfg(not(target_os = "windows"))]
fn stop_hook() {}
