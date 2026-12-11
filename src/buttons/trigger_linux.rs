use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::PathBuf;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

const EV_SYN: u16 = 0;
const EV_KEY: u16 = 1;
const EV_REL: u16 = 2;
const KEY_F13: usize = 183;
const LOGITECH: u16 = 0x046d;
const UI_SET_EVBIT: libc::c_ulong = 0x4004_5564;
const UI_SET_KEYBIT: libc::c_ulong = 0x4004_5565;
const UI_DEV_SETUP: libc::c_ulong = 0x405c_5503;
const UI_DEV_CREATE: libc::c_ulong = 0x5501;
const EVIOCGID: libc::c_ulong = 0x8008_4502;
const EVIOCGRAB: libc::c_ulong = 0x4004_4590;

#[repr(C)]
#[derive(Default)]
struct InputId {
    bustype: u16,
    vendor: u16,
    product: u16,
    version: u16,
}

#[repr(C)]
struct UinputSetup {
    id: InputId,
    name: [u8; 80],
    ff_effects_max: u32,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct InputEvent {
    time: libc::timeval,
    kind: u16,
    code: u16,
    value: i32,
}

static KEYBOARD: Mutex<Option<File>> = Mutex::new(None);
static WARNED: AtomicBool = AtomicBool::new(false);

fn ioctl(file: &File, request: libc::c_ulong, arg: libc::c_ulong) -> std::io::Result<()> {
    if unsafe { libc::ioctl(file.as_raw_fd(), request as _, arg) } < 0 {
        return Err(std::io::Error::last_os_error());
    }
    Ok(())
}

fn eviocgbit(kind: u16, len: usize) -> libc::c_ulong {
    0x8000_0000 | ((len as libc::c_ulong) << 16) | (0x45 << 8) | (0x20 + libc::c_ulong::from(kind))
}

fn create_keyboard() -> std::io::Result<File> {
    let file = OpenOptions::new()
        .write(true)
        .custom_flags(libc::O_NONBLOCK)
        .open("/dev/uinput")?;
    ioctl(&file, UI_SET_EVBIT, libc::c_ulong::from(EV_KEY))?;
    for code in (1..0x100).chain(0x160..0x300) {
        ioctl(&file, UI_SET_KEYBIT, code)?;
    }
    let mut name = [0u8; 80];
    let text = b"OpenMouse Bridge trigger pass-through";
    name[..text.len()].copy_from_slice(text);
    let setup = UinputSetup {
        id: InputId {
            bustype: 0x06,
            ..Default::default()
        },
        name,
        ff_effects_max: 0,
    };
    ioctl(
        &file,
        UI_DEV_SETUP,
        &setup as *const UinputSetup as libc::c_ulong,
    )?;
    ioctl(&file, UI_DEV_CREATE, 0)?;
    std::thread::sleep(Duration::from_millis(300));
    Ok(file)
}

fn pass_through_ready() -> bool {
    let mut keyboard = KEYBOARD.lock().unwrap_or_else(|e| e.into_inner());
    if keyboard.is_none() {
        match create_keyboard() {
            Ok(file) => *keyboard = Some(file),
            Err(error) => {
                if !WARNED.swap(true, Ordering::Relaxed) {
                    tracing::warn!(%error, "Could not create the keyboard that passes keys on past the macro trigger watch");
                }
            }
        }
    }
    keyboard.is_some()
}

fn write_events(events: &[(u16, u16, i32)]) -> bool {
    let mut keyboard = KEYBOARD.lock().unwrap_or_else(|e| e.into_inner());
    let Some(file) = keyboard.as_mut() else {
        return false;
    };
    for &(kind, code, value) in events {
        let event = InputEvent {
            time: libc::timeval {
                tv_sec: 0,
                tv_usec: 0,
            },
            kind,
            code,
            value,
        };
        let bytes = unsafe {
            std::slice::from_raw_parts(
                &event as *const InputEvent as *const u8,
                std::mem::size_of::<InputEvent>(),
            )
        };
        if file.write_all(bytes).is_err() {
            *keyboard = None;
            return false;
        }
    }
    true
}

fn usage_of_key(code: u16) -> Option<u8> {
    let index = code.checked_sub(KEY_F13 as u16).filter(|i| *i < 12)?;
    Some(0x68 + index as u8)
}

fn has_bit(bits: &[u8], bit: usize) -> bool {
    bits.get(bit / 8)
        .is_some_and(|byte| byte & (1 << (bit % 8)) != 0)
}

fn is_trigger_source(file: &File) -> bool {
    let mut id = InputId::default();
    if ioctl(file, EVIOCGID, &mut id as *mut InputId as libc::c_ulong).is_err()
        || id.vendor != LOGITECH
    {
        return false;
    }
    let mut types = [0u8; 4];
    let mut keys = [0u8; 96];
    ioctl(
        file,
        eviocgbit(0, types.len()),
        types.as_mut_ptr() as libc::c_ulong,
    )
    .is_ok()
        && ioctl(
            file,
            eviocgbit(EV_KEY, keys.len()),
            keys.as_mut_ptr() as libc::c_ulong,
        )
        .is_ok()
        && !has_bit(&types, usize::from(EV_REL))
        && has_bit(&keys, KEY_F13)
}

fn read_grabbed(file: File, on_key: fn(u8, bool) -> bool) {
    let mut held = BTreeSet::new();
    pass_keys_on(file, on_key, &mut held);
    let mut ups: Vec<_> = held
        .into_iter()
        .filter(|code| !usage_of_key(*code).is_some_and(|usage| on_key(usage, false)))
        .map(|code| (EV_KEY, code, 0))
        .collect();
    if !ups.is_empty() {
        ups.push((EV_SYN, 0, 0));
        write_events(&ups);
    }
}

fn pass_keys_on(mut file: File, on_key: fn(u8, bool) -> bool, held: &mut BTreeSet<u16>) {
    let size = std::mem::size_of::<InputEvent>();
    let mut buffer = vec![0u8; size * 64];
    loop {
        let read = match file.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => read,
        };
        let mut forward = Vec::new();
        for chunk in buffer[..read].chunks_exact(size) {
            let event = unsafe { std::ptr::read_unaligned(chunk.as_ptr() as *const InputEvent) };
            if event.kind == EV_KEY {
                if event.value == 0 {
                    held.remove(&event.code);
                } else {
                    held.insert(event.code);
                }
            }
            let trigger = (event.kind == EV_KEY)
                .then(|| usage_of_key(event.code))
                .flatten();
            if let Some(usage) = trigger
                && on_key(usage, event.value != 0)
            {
                continue;
            }
            if event.kind == EV_KEY || event.kind == EV_SYN {
                forward.push((event.kind, event.code, event.value));
            }
        }
        if forward.iter().any(|(kind, _, _)| *kind == EV_KEY) && !write_events(&forward) {
            return;
        }
    }
}

pub fn watch(on_key: fn(u8, bool) -> bool) {
    std::thread::spawn(move || {
        let grabbed: std::sync::Arc<Mutex<BTreeSet<PathBuf>>> = Default::default();
        let mut prepared = false;
        loop {
            if !pass_through_ready() {
                std::thread::sleep(Duration::from_secs(2));
                continue;
            }
            if !prepared {
                super::inject::prepare();
                prepared = true;
            }
            let nodes = std::fs::read_dir("/dev/input")
                .into_iter()
                .flatten()
                .flatten()
                .map(|e| e.path());
            for path in nodes.filter(|p| {
                p.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with("event"))
            }) {
                if grabbed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .contains(&path)
                {
                    continue;
                }
                let Ok(file) = File::open(&path) else {
                    continue;
                };
                if !is_trigger_source(&file) || ioctl(&file, EVIOCGRAB, 1).is_err() {
                    continue;
                }
                tracing::info!(path = %path.display(), "Watching for macro trigger keys");
                grabbed
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .insert(path.clone());
                let grabbed = grabbed.clone();
                std::thread::spawn(move || {
                    read_grabbed(file, on_key);
                    grabbed
                        .lock()
                        .unwrap_or_else(|e| e.into_inner())
                        .remove(&path);
                });
            }
            std::thread::sleep(Duration::from_secs(2));
        }
    });
}
