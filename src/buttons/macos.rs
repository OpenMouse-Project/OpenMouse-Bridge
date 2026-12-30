//! Presses keys and side buttons on macOS by posting CoreGraphics events.
//!
//! macOS only lets a program post input once the user has allowed it under
//! System Settings > Privacy & Security > Accessibility; without that the
//! events are dropped silently, so `prepare` checks and asks for it.

use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

use objc2_app_kit::NSEvent;
use objc2_core_foundation::CGPoint;
use objc2_core_graphics::{
    CGEvent, CGEventField, CGEventTapLocation, CGEventType, CGMouseButton,
    CGPreflightPostEventAccess, CGRequestPostEventAccess,
};

use super::{Action, HeldKeys, KeyAction, Step, keymap};

/// The keys held down, counted, so a modifier two buttons share is not let go early.
static HELD: Mutex<HeldKeys> = Mutex::new(HeldKeys::new());

#[derive(Default)]
struct ClickState {
    /// Time and count of the last press per button, to detect multiple clicks.
    last: BTreeMap<u8, (Instant, i64)>,
    /// Click count of each button currently held, for its matching release.
    active: BTreeMap<u8, i64>,
}

static CLICKS: Mutex<ClickState> = Mutex::new(ClickState {
    last: BTreeMap::new(),
    active: BTreeMap::new(),
});

/// Asks macOS to let Bridge post input, which shows its permission prompt the first time.
pub fn prepare() {
    if !CGPreflightPostEventAccess() {
        CGRequestPostEventAccess();
        tracing::warn!(
            "macOS has not allowed Bridge to press keys, so button assignments do nothing until it is \
             allowed under System Settings > Privacy & Security > Accessibility"
        );
    }
}

pub fn execute(step: Step) {
    match step {
        Step::Down(action) => press(action, true),
        Step::Up(action) => press(action, false),
        Step::SideDown(bit) => side(bit, true),
        Step::SideUp(bit) => side(bit, false),
    }
}

#[link(name = "Carbon", kind = "framework")]
unsafe extern "C" {
    fn LMGetKbdType() -> u8;
    fn KBGetLayoutType(keyboard_type: i16) -> u32;
}

fn on_this_keyboard(code: u16) -> u16 {
    let layout = unsafe { KBGetLayoutType(i16::from(LMGetKbdType())) };
    let iso = layout == u32::from_be_bytes(*b"ISO ");
    if iso && matches!(code, 10 | 50) {
        60 - code
    } else {
        code
    }
}

/// Modifiers go down before the key and come up after it.
fn press(action: Action, down: bool) {
    let Action::Key(KeyAction {
        usage, modifiers, ..
    }) = action
    else {
        tracing::warn!("Media keys cannot be pressed by Bridge on macOS yet");
        return;
    };
    let key = keymap::mac_key(usage);
    if key.is_none() && usage != 0 {
        tracing::warn!(usage, "That key cannot be pressed by Bridge");
        return;
    }
    let mut order = keymap::mac_modifier_keys(modifiers);
    order.extend(key);
    if !down {
        order.reverse();
    }
    let mut held = HELD.lock().unwrap_or_else(PoisonError::into_inner);
    for code in order {
        let changes = if down {
            held.press(code)
        } else {
            held.release(code)
        };
        if !changes {
            continue;
        }
        match CGEvent::new_keyboard_event(None, on_this_keyboard(code), down) {
            Some(event) => CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event)),
            None => tracing::warn!("macOS did not create the key event"),
        }
    }
}

fn click_count(bit: u8, down: bool) -> i64 {
    let interval = Duration::from_secs_f64(NSEvent::doubleClickInterval().max(0.0));
    let mut state = CLICKS.lock().unwrap_or_else(PoisonError::into_inner);
    if down {
        let now = Instant::now();
        let count = state
            .last
            .get(&bit)
            .filter(|(at, _)| now.saturating_duration_since(*at) < interval)
            .map_or(1, |(_, count)| count + 1);
        state.last.insert(bit, (now, count));
        state.active.insert(bit, count);
        count
    } else {
        state.active.remove(&bit).unwrap_or(1)
    }
}

fn side(bit: u8, down: bool) {
    let position =
        CGEvent::new(None).map_or(CGPoint::ZERO, |event| CGEvent::location(Some(&event)));
    let number = bit.trailing_zeros();
    let (kind, button) = match (number, down) {
        (0, true) => (CGEventType::LeftMouseDown, CGMouseButton::Left),
        (0, false) => (CGEventType::LeftMouseUp, CGMouseButton::Left),
        (1, true) => (CGEventType::RightMouseDown, CGMouseButton::Right),
        (1, false) => (CGEventType::RightMouseUp, CGMouseButton::Right),
        (_, true) => (CGEventType::OtherMouseDown, CGMouseButton::Center),
        (_, false) => (CGEventType::OtherMouseUp, CGMouseButton::Center),
    };
    match CGEvent::new_mouse_event(None, kind, position, button) {
        Some(event) => {
            CGEvent::set_integer_value_field(
                Some(&event),
                CGEventField::MouseEventButtonNumber,
                i64::from(number),
            );
            CGEvent::set_integer_value_field(
                Some(&event),
                CGEventField::MouseEventClickState,
                click_count(bit, down),
            );
            CGEvent::post(CGEventTapLocation::HIDEventTap, Some(&event));
        }
        None => tracing::warn!("macOS did not create the mouse event"),
    }
}
