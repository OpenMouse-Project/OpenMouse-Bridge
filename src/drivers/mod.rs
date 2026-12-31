//! Registry of native HID drivers Bridge can push a saved profile's DPI and
//! polling rate to directly, without a browser tab open holding a WebHID
//! connection.
//!
//! Each driver is a Rust port of the matching hardware-verified WebHID
//! driver in the sibling `mouse-protocol` repo (`@openmouse/protocol`),
//! scoped to DPI/polling-rate only - the only settings Bridge profiles
//! store. Dispatch matches `ApplicationProfile.device.id`'s `"<brand>:"`
//! prefix, the same convention the OpenMouse web app writes when it saves a
//! profile (see `openmouse/src/app/InterfaceSettings.tsx`); brand strings
//! come from `mouse-protocol`'s `MouseStatus.brand` union
//! (`src/drivers/mouse-types.ts`). First match wins, same as
//! `mouse-protocol`'s own `src/drivers/registry.ts`.

use std::sync::{Mutex, MutexGuard};

use anyhow::Result;

use crate::config::ApplicationProfile;

pub(crate) mod automation;
mod bluetooth;
pub mod dareu_effects;
pub mod text_macros;

/// A native automation error with the parts that only mean Bridge has no driver
/// for a mouse removed, or `None` if that was all it said.
pub fn without_no_driver_errors(message: &str) -> Option<String> {
    automation::without_no_driver(message)
}
pub mod delux;
mod lamzu;
mod native_hid;
pub mod pulsar;
mod registry;

pub(crate) use bluetooth::BRAND as BLUETOOTH_BRAND;
pub use native_hid::{NativeBattery, NativeStatus, spawn_button_listener};

/// A mouse Bridge discovered by itself, by scanning the HID bus for vendor
/// ids its drivers recognize - no saved profile required.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DetectedMouse {
    /// Stable profile-style id, `"<Brand>:<serial or vid:pid>"` - the same
    /// `"<brand>:"` prefix convention the OpenMouse web app writes.
    pub device_id: String,
    /// Human-readable product name from the HID descriptor.
    pub name: String,
    pub vendor_id: u16,
    pub product_id: u16,
}

/// Discovery's fallback for when the protocol registry cannot be loaded (see
/// [`detect_mice`]), and the brand prefixes [`brand_in_name`] recognises.
///
/// Brand keys and vendor ids, mirroring the helper's `native-hid/src/brands.mjs`
/// (the same drivers the web panel drives, and the same normalization
/// `apply.mjs` gives `device.id` prefixes: trim + lowercase). When several
/// brands share a vendor id, the entry names the brand whose driver class
/// list covers the most sibling hardware - Delux's list includes the Attack
/// Shark and Lamzu clients - or `mouse-protocol`'s registry.ts first match;
/// the loser's devices merely fail their silent battery probe later.
const KNOWN_BRANDS: &[(&str, &[u16])] = &[
    ("Delux", &[0x1d57, 0x248a, 0x373e]),
    ("Logitech", &[0x046d]),
    ("Razer", &[0x1532]),
    ("Zaunkoenig", &[0x0483]),
    ("Finalmouse", &[0x361d]),
    ("Endgame Gear", &[0x3367]),
    ("Teevolution", &[0x3554]),
    ("WLMouse", &[0x36a7]),
    ("moddoMOUSE", &[0x2fe3]),
    ("Ninjutso", &[0x093a, 0x1915]),
    ("ATK", &[0x373b]),
    ("Attack Shark", &[0x25a7]),
    ("Keychron", &[0x3434]),
    ("Fantech", &[0x3151]),
    ("Wooting", &[0x31e3]),
    ("Microsoft", &[0x045e]),
    ("WALLHACK", &[0x3879, 0x1caa]),
];

/// The brand a model name starts with ("Attack Shark R5 Ultra" is Attack
/// Shark's), for mice that vendor-id discovery labels with another brand.
pub fn brand_in_name(name: &str) -> Option<&'static str> {
    let name = name.trim().to_ascii_lowercase();
    KNOWN_BRANDS
        .iter()
        .map(|(brand, _)| *brand)
        .filter(|brand| {
            name.strip_prefix(&brand.to_ascii_lowercase())
                .is_some_and(|rest| rest.starts_with(' '))
        })
        .max_by_key(|brand| brand.len())
}

/// Logitech is special: every Logitech-branded device (keyboards, headsets)
/// shares vendor id 0x046d and the HID++ transport (`mouse-protocol`'s
/// `drivers/logitech/hidpp.ts` has the same limitation - "whether it is a
/// *mouse* cannot be told from descriptors"), so discovery keeps the HID++
/// collections - short/long reports on usage page 0xFF00, Bluetooth on
/// 0xFF43 - and a keyboard merely fails its battery probe silently later.
const LOGITECH_VENDOR_ID: u16 = 0x046d;
const HIDPP_USAGE_PAGE: u16 = 0xff00;
const HIDPP_BLUETOOTH_USAGE_PAGE: u16 = 0xff43;

/// CompX's vendor id, shared by several brands' report-8 hardware.
const COMPX_VENDOR_ID: u16 = 0x3554;

/// Scyrox's products on CompX's vendor id (`mouse-protocol`'s
/// `SCYROX_PRODUCT_IDS`): the V8S wired and on its Turbo 8k dongle, and the
/// V8's 8K dongle.
const SCYROX_PRODUCT_IDS: &[u16] = &[0xf515, 0xf517, 0xf5f7];

/// The brand of a product on CompX's vendor id. Pulsar's 4K Wireless Receiver,
/// Teevolution, VGN and Scyrox
/// share it with disjoint product ids (pulsar-hid.ts's
/// CLAIMED_VGN_PRODUCT_IDS); Noir Gear's 0xf500 rides it too but has no
/// native driver.
fn compx_brand(product_id: u16) -> Option<&'static str> {
    match product_id {
        0xfb56 | 0xfb57 => Some("VGN"),
        id if SCYROX_PRODUCT_IDS.contains(&id) => Some("Scyrox"),
        pulsar::PULSAR_4K_RECEIVER_PRODUCT_ID => Some("Pulsar"),
        0xf500 => None,
        _ => Some("Teevolution"),
    }
}

/// The brand a discovered HID interface belongs to, or `None` when the
/// interface should be skipped (other vendors' hardware, Logitech non-HID++
/// interfaces, Noir's undriven receiver PID).
fn discovered_brand(info: &hidapi::DeviceInfo) -> Option<&'static str> {
    let vendor_id = info.vendor_id();
    if vendor_id == pulsar::VENDOR_ID {
        return Some("Pulsar");
    }
    if vendor_id == LOGITECH_VENDOR_ID {
        let usage_page = info.usage_page();
        let hidpp_transport = (usage_page == HIDPP_USAGE_PAGE
            && matches!(info.usage(), 0x01 | 0x02))
            || usage_page == HIDPP_BLUETOOTH_USAGE_PAGE;
        return hidpp_transport.then_some("Logitech");
    }
    if vendor_id == COMPX_VENDOR_ID {
        return compx_brand(info.product_id());
    }
    KNOWN_BRANDS
        .iter()
        .find(|(_, ids)| ids.contains(&vendor_id))
        .map(|(brand, _)| *brand)
}

/// Every mouse on the bus Bridge can drive, one entry per physical mouse.
///
/// Which devices are mice, and their brands, comes from the control panel's
/// own driver registry (see `registry`). A device is opened only the first
/// time it appears, to read its report descriptors, and only if it matches
/// the registry's filters. Devices the registry does not claim, and every
/// device when it cannot be reached (no Node.js), come from Bridge's
/// vendor-id table.
pub fn detect_mice() -> Vec<DetectedMouse> {
    let mut mice = match registry::devices() {
        Some(devices) => {
            let mut mice = mice_from_registry(devices);
            // Discovery is additive: a mouse the registry does not claim (or
            // whose descriptors could not be read) is still listed by vendor
            // id, so it never vanishes from Bridge. Its battery read just
            // fails softly.
            backfill(&mut mice, detect_by_vendor());
            mice
        }
        None => detect_by_vendor(),
    };
    // Bluetooth mice no HID driver reaches, whose battery the system reads.
    bluetooth::add_battery_only_mice(&mut mice);
    dareu_effects::add_detected_keyboards(&mut mice);
    mice
}

/// Adds the vendor-found mice the registry did not list. The brand prefix of
/// a device id can differ between the two sources, so a physical mouse is
/// compared by the id tail (serial, else `vid:pid`): two mice of one model
/// with different serials stay two.
fn backfill(mice: &mut Vec<DetectedMouse>, found: Vec<DetectedMouse>) {
    fn tail(id: &str) -> &str {
        id.split_once(':').map_or(id, |(_, tail)| tail)
    }
    for mouse in found {
        if !mice
            .iter()
            .any(|known| tail(&known.device_id) == tail(&mouse.device_id))
        {
            mice.push(mouse);
        }
    }
}

fn mice_from_registry(devices: Vec<(crate::hid::DescribedDevice, String)>) -> Vec<DetectedMouse> {
    let mut mice: Vec<DetectedMouse> = Vec::new();
    for (device, brand) in devices {
        let tail = identity_tail(&(device.vendor_id, device.product_id, device.serial.as_str()));
        let device_id = format!("{brand}:{tail}");
        // Without a serial, Windows lists each interface of a mouse as its
        // own device; they are one mouse.
        if mice.iter().any(|mouse| mouse.device_id == device_id) {
            continue;
        }
        mice.push(DetectedMouse {
            device_id,
            name: product_name(&device.product_name, &brand),
            vendor_id: device.vendor_id,
            product_id: device.product_id,
        });
    }
    mice
}

/// Every HID interface on the bus whose vendor id belongs to a brand in
/// [`KNOWN_BRANDS`], deduplicated to one entry per physical mouse (several
/// interfaces share the same vendor/product/serial).
///
/// Enumeration only, no device is opened.
fn detect_by_vendor() -> Vec<DetectedMouse> {
    let api = match crate::hid::new_api() {
        Ok(api) => api,
        Err(error) => {
            tracing::warn!(%error, "could not enumerate HID devices");
            return Vec::new();
        }
    };
    let mut mice: Vec<DetectedMouse> = Vec::new();
    let mut seen: Vec<(u16, u16, String)> = Vec::new();
    for info in api.device_list() {
        let vendor_id = info.vendor_id();
        let Some(brand) = discovered_brand(info) else {
            continue;
        };
        // A Logitech receiver's per-mouse node on Linux is that receiver
        // again, under the mouse's serial; counting it would list the
        // receiver twice under two ids.
        if crate::hid::is_receiver_child(info.path()) {
            continue;
        }
        // One physical mouse exposes several HID interfaces (boot mouse,
        // consumer control, vendor config, ...). Dedup on the identity
        // triple so the same mouse is not listed three times.
        let tail = identity_tail(&(
            vendor_id,
            info.product_id(),
            info.serial_number().unwrap_or_default(),
        ));
        let identity = (vendor_id, info.product_id(), tail);
        if seen.contains(&identity) {
            continue;
        }
        seen.push(identity.clone());
        mice.push(DetectedMouse {
            device_id: format!("{brand}:{}", identity.2),
            name: product_name(info.product_string().unwrap_or_default(), brand),
            vendor_id,
            product_id: info.product_id(),
        });
    }
    mice
}

/// The stable per-mouse tail of a discovered device id: the serial number
/// when the device reports one, else `vid:pid`.
fn identity_tail(identity: &(u16, u16, &str)) -> String {
    if identity.2.is_empty() {
        format!("{:04x}:{:04x}", identity.0, identity.1)
    } else {
        identity.2.to_owned()
    }
}

/// The HID product string, or the brand name when the device reports none.
fn product_name(product_string: &str, brand: &str) -> String {
    let trimmed = product_string.trim();
    if trimmed.is_empty() {
        format!("{brand} Mouse")
    } else {
        trimmed.to_owned()
    }
}

/// Serializes Bridge's own device access. A profile switch and a battery read
/// can start at the same moment (both run at startup), and on macOS the second
/// open of a receiver fails with "exclusive access"; elsewhere the two would
/// interleave requests on the same device.
static DEVICE_ACCESS: Mutex<automation::ManualIntent> = Mutex::new(automation::ManualIntent::new());

pub(crate) fn device_access() -> MutexGuard<'static, automation::ManualIntent> {
    DEVICE_ACCESS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// How long a background read waits for [`DEVICE_ACCESS`] before giving up.
const DEVICE_ACCESS_WAIT: std::time::Duration = std::time::Duration::from_secs(30);

/// [`device_access`] with a bounded wait, for background work. A native call
/// stuck inside `hidapi` keeps the lock for good, and an unbounded wait would
/// pile every later poll up behind it with no word in the log. The error is
/// `WouldBlock`, so the caller treats the mouse as busy, not asleep.
fn device_access_within(
    wait: std::time::Duration,
) -> Result<MutexGuard<'static, automation::ManualIntent>> {
    let deadline = std::time::Instant::now() + wait;
    loop {
        match DEVICE_ACCESS.try_lock() {
            Ok(guard) => return Ok(guard),
            Err(std::sync::TryLockError::Poisoned(poisoned)) => return Ok(poisoned.into_inner()),
            Err(std::sync::TryLockError::WouldBlock) => {}
        }
        if std::time::Instant::now() >= deadline {
            tracing::warn!(
                wait_secs = wait.as_secs(),
                "Native device access is held by another call; skipping this read"
            );
            return Err(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "native device access is busy",
            )
            .into());
        }
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

pub(crate) fn manual_report_access(
    vendor_id: u16,
) -> Result<MutexGuard<'static, automation::ManualIntent>> {
    let mut access = device_access();
    if vendor_id == 0x0483 {
        access.invalidate("Zaunkoenig", true, true)?;
    }
    Ok(access)
}

/// Serializes tests that drive native HID or the process-wide session count.
#[cfg(test)]
pub(crate) static TEST_NATIVE: Mutex<()> = Mutex::new(());

fn ensure_native_ownership() -> Result<()> {
    if crate::hid::client_session_active() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::WouldBlock,
            "native HID is owned by an active WebSocket session",
        )
        .into());
    }
    Ok(())
}

/// Pushes a profile's DPI/polling rate to the mouse over native HID, if
/// Bridge has a driver for that device.
///
/// Returns `Ok(true)` when a driver claimed the device and applied the
/// settings, `Ok(false)` when no driver recognizes this device (most
/// devices are still driven by the OpenMouse web app over WebHID instead),
/// and `Err` when a driver claimed the device but applying failed (e.g. the
/// mouse is asleep or disconnected).
///
/// Brands with a dependency-free native Rust driver (currently Pulsar and Delux)
/// are handled directly; everything else falls back to the bundled Node.js
/// helper, which reuses `@openmouse/protocol`'s own hardware-verified
/// driver classes rather than Bridge reimplementing each vendor's protocol
/// (see `native_hid` and `native-hid/README.md`).
pub fn apply_profile(profile: &ApplicationProfile) -> Result<bool> {
    let brand = profile
        .device
        .id
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase();
    let mut access = device_access_within(DEVICE_ACCESS_WAIT)?;
    ensure_native_ownership()?;
    access.invalidate(
        &brand,
        profile.settings.dpi.is_some(),
        profile.settings.polling_rate_hz.is_some(),
    )?;
    match brand.as_str() {
        pulsar::BRAND => {
            pulsar::apply(profile)?;
            Ok(true)
        }
        delux::BRAND => {
            if delux::apply(profile)? {
                Ok(true)
            } else {
                native_hid::apply(profile, registry::devices_for(&brand).as_ref())
            }
        }
        _ => native_hid::apply(profile, registry::devices_for(&brand).as_ref()),
    }
}

/// Whether an automatic reconcile pass reached the hardware.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Reconciled {
    Done,
    /// The control panel holds the HID session, so nothing was sent. The
    /// automation state is untouched, so a later pass after the panel
    /// disconnects still applies or restores whatever is due.
    Deferred,
}

/// Background counterpart of the manual entry points. A panel session is the
/// expected owner of the mouse, not a failure, so this defers instead of
/// returning the ownership error. The check runs under `device_access`, which
/// a new session also takes, so no write can interleave with its traffic.
pub(crate) fn reconcile_automatic(
    automation: &mut automation::NativeAutomation,
    desired: Option<&ApplicationProfile>,
) -> Result<Reconciled> {
    let access = match device_access_within(DEVICE_ACCESS_WAIT) {
        Ok(access) => access,
        // A stuck native call holds the lock: leave the automation state
        // alone and try again on the next pass.
        Err(_) => return Ok(Reconciled::Deferred),
    };
    automation.observe_manual_intent(&access);
    if crate::hid::client_session_active() {
        return Ok(Reconciled::Deferred);
    }
    automation.reconcile(
        desired,
        &mut automation::DriverIo {
            helper: automation::HelperIo(|request: &serde_json::Value| {
                native_hid::run_helper(request)
            }),
            read: read_settings_held,
            write: write_settings_held,
        },
    )?;
    Ok(Reconciled::Done)
}

/// The DPI and polling rate the mouse `device_id` names is running now, with
/// [`device_access`] already held. `Ok(None)` when Bridge has no driver for
/// its brand.
fn read_settings_held(device_id: &str) -> Result<Option<automation::Readback>> {
    let brand = device_id.split(':').next().unwrap_or_default();
    if brand.eq_ignore_ascii_case(pulsar::BRAND) {
        return pulsar::read_settings().map(Some);
    }
    native_hid::read_settings(brand, registry::devices_for(brand).as_ref())
}

/// Sets the DPI and/or polling rate of the mouse `device_id` names through
/// the same drivers as [`apply_profile`], with [`device_access`] already
/// held. `Ok(false)` when Bridge has no driver for its brand.
fn write_settings_held(
    device_id: &str,
    dpi: Option<u32>,
    polling_rate_hz: Option<u32>,
) -> Result<bool> {
    let brand = device_id.split(':').next().unwrap_or_default();
    if brand.eq_ignore_ascii_case(pulsar::BRAND) {
        pulsar::apply_settings(dpi, polling_rate_hz)?;
        return Ok(true);
    }
    if brand.eq_ignore_ascii_case(delux::BRAND) && delux::apply_settings(dpi, polling_rate_hz)? {
        return Ok(true);
    }
    native_hid::apply_settings(
        brand,
        dpi,
        polling_rate_hz,
        registry::devices_for(brand).as_ref(),
    )
}

/// Reads the onboard-memory state of the mouse `device_id` names
/// (`"<brand>:<name>"`) over native HID - battery, and the current DPI /
/// polling rate / switch mode wherever the driver can read them.
/// `Ok(None)` means Bridge has no reader for the brand or the mouse reports
/// no battery; `Err` means a driver exists but the mouse did not answer
/// (e.g. asleep or disconnected).
pub fn read_status(device_id: &str) -> Result<Option<NativeStatus>> {
    let brand = device_id.split(':').next().unwrap_or_default();
    // Read from the system's Bluetooth stack, not the HID bus.
    if brand.eq_ignore_ascii_case(bluetooth::BRAND) {
        return bluetooth::read_status(device_id);
    }
    let _access = device_access_within(DEVICE_ACCESS_WAIT)?;
    ensure_native_ownership()?;
    if brand.eq_ignore_ascii_case(pulsar::BRAND) {
        return pulsar::read_status();
    }
    if dareu_effects::handles_device_id(device_id) {
        return dareu_effects::read_keyboard_status();
    }
    // The Attack Shark R5 Ultra is labelled "Delux" by its vendor id. The node
    // helper cannot read it, so it is read natively; a mouse that is not
    // plugged in falls through to the helper like any other Delux device.
    if lamzu::handles(brand)
        && let Some(status) = lamzu::read_status()?
    {
        return Ok(Some(status));
    }
    native_hid::read_status(brand, registry::devices_for(brand).as_ref())
}

/// local Bridge. Native-only devices use this path when WebHID cannot access
/// their protected configuration interface.
pub fn apply_settings(brand: &str, dpi: Option<u32>, polling_rate_hz: Option<u32>) -> Result<bool> {
    let mut access = device_access_within(DEVICE_ACCESS_WAIT)?;
    ensure_native_ownership()?;
    access.invalidate(brand, dpi.is_some(), polling_rate_hz.is_some())?;
    native_hid::apply_settings(
        brand,
        dpi,
        polling_rate_hz,
        registry::devices_for(brand).as_ref(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ProfileApplication, ProfileDevice, ProfileSettings};
    use crate::hid::DescribedDevice;

    fn mouse(id: &str) -> DetectedMouse {
        DetectedMouse {
            device_id: id.into(),
            name: "m".into(),
            vendor_id: 1,
            product_id: 2,
        }
    }

    #[test]
    fn backfill_adds_unclaimed_mice_but_not_ones_already_listed() {
        let mut mice = vec![mouse("Razer:AAA")];
        backfill(
            &mut mice,
            vec![
                mouse("Razer:AAA"),
                mouse("Razer:BBB"),
                mouse("Acme:0001:0002"),
            ],
        );
        let ids: Vec<_> = mice.iter().map(|m| m.device_id.as_str()).collect();
        // Same model, different serial: kept. Same serial: not repeated.
        assert_eq!(ids, ["Razer:AAA", "Razer:BBB", "Acme:0001:0002"]);
    }

    #[test]
    fn registry_mice_keep_the_device_id_shape_and_merge_a_mouses_interfaces() {
        let mice = mice_from_registry(vec![
            (
                DescribedDevice::for_test("a", 0x3434, 0xd05a, "F5156C34962F36D9", &[]),
                "Keychron".into(),
            ),
            // No serial: Windows lists each interface separately.
            (
                DescribedDevice::for_test("b", 0x3367, 0x1964, "", &[]),
                "Endgame Gear".into(),
            ),
            (
                DescribedDevice::for_test("c", 0x3367, 0x1964, "", &[]),
                "Endgame Gear".into(),
            ),
        ]);
        let ids: Vec<&str> = mice.iter().map(|mouse| mouse.device_id.as_str()).collect();
        assert_eq!(ids, ["Keychron:F5156C34962F36D9", "Endgame Gear:3367:1964"]);
        assert_eq!(mice[1].name, "Endgame Gear Mouse");
    }

    fn profile(device_id: &str) -> ApplicationProfile {
        ApplicationProfile {
            application: ProfileApplication {
                name: "Test Game".into(),
                executable: "test.exe".into(),
                path: "/games/test".into(),
                local_id: None,
                activation: None,
                bundle_path: None,
                bundle_identifier: None,
            },
            device: ProfileDevice {
                id: device_id.into(),
                name: "Test Mouse".into(),
            },
            settings: ProfileSettings {
                dpi: Some(800),
                polling_rate_hz: Some(1000),
                snapshot: None,
            },
            enabled: true,
        }
    }

    struct FakeNative {
        dpi: u32,
        hz: u32,
        fail_manual: bool,
        calls: Vec<serde_json::Value>,
    }

    fn fake_native() -> (std::sync::Arc<Mutex<FakeNative>>, native_hid::TestHelper) {
        let values = std::sync::Arc::new(Mutex::new(FakeNative {
            dpi: 800,
            hz: 1000,
            fail_manual: false,
            calls: Vec::new(),
        }));
        let device = values.clone();
        (
            values,
            Box::new(move |request| {
                let mut device = device.lock().unwrap();
                device.calls.push(request.clone());
                let identity = serde_json::json!({"vendorId":1155,"productId":42082,"path":"fake-a","serialNumber":"serial-a","interface":2});
                if request["action"] == "automatic-read" {
                    return Ok(Some(serde_json::to_vec(
                        &serde_json::json!({"identity":identity,"dpi":device.dpi,"pollingRateHz":device.hz}),
                    )?));
                }
                if request["action"] == "automatic-apply" {
                    assert_eq!(request["identity"], identity);
                }
                if let Some(dpi) = request["dpi"].as_u64() {
                    device.dpi = dpi as u32;
                }
                if request["action"].is_null() && device.fail_manual {
                    anyhow::bail!("manual write failed after possible partial change");
                }
                if let Some(hz) = request["pollingRateHz"].as_u64() {
                    device.hz = hz as u32;
                }
                Ok(Some(serde_json::to_vec(
                    &serde_json::json!({"identity":identity}),
                )?))
            }),
        )
    }

    #[test]
    fn a_bounded_wait_for_device_access_gives_up_while_it_is_held() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let wait = std::time::Duration::from_millis(120);
        {
            let _held = device_access();
            let error = device_access_within(wait).err().expect("the lock is held");
            let kind = error
                .downcast_ref::<std::io::Error>()
                .map(std::io::Error::kind);
            // WouldBlock reads as busy, so the poll does not mark the mouse asleep.
            assert_eq!(kind, Some(std::io::ErrorKind::WouldBlock));
        }
        assert!(device_access_within(wait).is_ok());
    }

    #[test]
    fn a_bounded_wait_gets_the_lock_when_it_is_released_in_time() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (locked_tx, locked_rx) = std::sync::mpsc::channel();
        let releaser = std::thread::spawn(move || {
            let _held = device_access();
            locked_tx.send(()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(100));
        });
        locked_rx.recv().unwrap();
        assert!(device_access_within(std::time::Duration::from_secs(5)).is_ok());
        releaser.join().unwrap();
    }

    #[test]
    fn manual_settings_takeover_preserves_3200_on_automatic_exit() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            game.settings.polling_rate_hz = None;
            reconcile_automatic(&mut automation, Some(&game)).unwrap();
            assert_eq!(values.lock().unwrap().dpi, 1600);
            assert!(apply_settings("Zaunkoenig", Some(3200), None).unwrap());
            reconcile_automatic(&mut automation, None).unwrap();
            assert_eq!(values.lock().unwrap().dpi, 3200);
        });
    }

    #[test]
    fn open_panel_session_defers_automatic_apply_until_it_closes() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            game.settings.polling_rate_hz = None;

            let session = crate::hid::hold_client_session();
            for _ in 0..3 {
                assert_eq!(
                    reconcile_automatic(&mut automation, Some(&game)).unwrap(),
                    Reconciled::Deferred
                );
            }
            assert!(values.lock().unwrap().calls.is_empty());
            assert_eq!(values.lock().unwrap().dpi, 800);
            drop(session);

            assert_eq!(
                reconcile_automatic(&mut automation, Some(&game)).unwrap(),
                Reconciled::Done
            );
            assert_eq!(values.lock().unwrap().dpi, 1600);
        });
    }

    #[test]
    fn open_panel_session_defers_automatic_restore_until_it_closes() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            game.settings.polling_rate_hz = None;
            reconcile_automatic(&mut automation, Some(&game)).unwrap();
            assert_eq!(values.lock().unwrap().dpi, 1600);

            let session = crate::hid::hold_client_session();
            let calls = values.lock().unwrap().calls.len();
            assert_eq!(
                reconcile_automatic(&mut automation, None).unwrap(),
                Reconciled::Deferred
            );
            assert_eq!(values.lock().unwrap().calls.len(), calls);
            assert_eq!(automation.pending_restores_for(None), 1);
            drop(session);

            assert_eq!(
                reconcile_automatic(&mut automation, None).unwrap(),
                Reconciled::Done
            );
            assert_eq!(values.lock().unwrap().dpi, 800);
            assert_eq!(automation.pending_restores_for(None), 0);
        });
    }

    #[test]
    fn open_panel_session_still_refuses_direct_native_writes() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let _session = crate::hid::hold_client_session();
            for error in [
                apply_settings("Zaunkoenig", Some(3200), None).unwrap_err(),
                apply_profile(&profile("Zaunkoenig:M3K")).unwrap_err(),
                read_status("Zaunkoenig:M3K").unwrap_err(),
            ] {
                assert_eq!(
                    error
                        .downcast_ref::<std::io::Error>()
                        .map(std::io::Error::kind),
                    Some(std::io::ErrorKind::WouldBlock)
                );
            }
            assert!(values.lock().unwrap().calls.is_empty());
        });
    }

    #[test]
    fn manual_profile_and_partial_failure_preserve_requested_fields_and_restore_untouched_fields() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        for fail in [false, true] {
            let (values, helper) = fake_native();
            native_hid::with_test_helper(helper, || {
                let mut automation = automation::NativeAutomation::default();
                let mut game = profile("Zaunkoenig:M3K");
                game.settings.dpi = Some(1600);
                game.settings.polling_rate_hz = Some(2000);
                reconcile_automatic(&mut automation, Some(&game)).unwrap();
                values.lock().unwrap().fail_manual = fail;
                let mut manual = game.clone();
                manual.settings.dpi = Some(3200);
                manual.settings.polling_rate_hz = None;
                assert_eq!(apply_profile(&manual).is_err(), fail);
                let error = reconcile_automatic(&mut automation, Some(&game)).unwrap_err();
                assert!(error.to_string().contains("manual intent"));
                assert_eq!(values.lock().unwrap().dpi, 3200);
                reconcile_automatic(&mut automation, None).unwrap();
                let device = values.lock().unwrap();
                assert_eq!((device.dpi, device.hz), (3200, 1000));
                assert!(device.calls.last().unwrap()["dpi"].is_null());
            });
        }
    }

    #[test]
    fn new_automatic_acquisition_captures_manual_baseline_without_losing_other_original_field() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            game.settings.polling_rate_hz = Some(2000);
            reconcile_automatic(&mut automation, Some(&game)).unwrap();
            apply_settings("zaunkoenig", Some(3200), None).unwrap();
            let mut next = game.clone();
            next.application.name = "Next".into();
            next.settings.dpi = Some(6400);
            reconcile_automatic(&mut automation, Some(&next)).unwrap();
            assert_eq!(values.lock().unwrap().dpi, 6400);
            reconcile_automatic(&mut automation, None).unwrap();
            let device = values.lock().unwrap();
            assert_eq!((device.dpi, device.hz), (3200, 1000));
        });
    }

    #[test]
    fn browser_report_takeover_invalidates_unknown_fields_before_native_restore() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            reconcile_automatic(&mut automation, Some(&game)).unwrap();
            {
                let _access = manual_report_access(0x0483).unwrap();
                values.lock().unwrap().dpi = 3200;
            }
            reconcile_automatic(&mut automation, None).unwrap();
            assert_eq!(values.lock().unwrap().dpi, 3200);
        });
    }

    #[test]
    fn helper_accepted_brand_whitespace_cannot_bypass_manual_takeover() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            game.settings.polling_rate_hz = None;
            reconcile_automatic(&mut automation, Some(&game)).unwrap();
            let brand = " \u{feff}ZaUnKoEnIg \t";
            apply_settings(brand, Some(3200), None).unwrap();
            assert_eq!(values.lock().unwrap().calls.last().unwrap()["brand"], brand);
            reconcile_automatic(&mut automation, None).unwrap();
            assert_eq!(values.lock().unwrap().dpi, 3200);
        });
    }

    #[test]
    fn polling_manual_intent_preserves_manual_rate_and_restores_only_dpi() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            game.settings.polling_rate_hz = Some(2000);
            reconcile_automatic(&mut automation, Some(&game)).unwrap();
            apply_settings("Zaunkoenig", None, Some(4000)).unwrap();
            reconcile_automatic(&mut automation, None).unwrap();
            let device = values.lock().unwrap();
            assert_eq!((device.dpi, device.hz), (800, 4000));
            assert!(device.calls.last().unwrap()["pollingRateHz"].is_null());
        });
    }

    #[test]
    fn partially_failed_manual_request_relinquishes_every_requested_field() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        let (values, helper) = fake_native();
        native_hid::with_test_helper(helper, || {
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            game.settings.polling_rate_hz = Some(2000);
            reconcile_automatic(&mut automation, Some(&game)).unwrap();
            values.lock().unwrap().fail_manual = true;
            assert!(apply_settings("Zaunkoenig", Some(3200), Some(4000)).is_err());
            reconcile_automatic(&mut automation, None).unwrap();
            {
                let device = values.lock().unwrap();
                assert_eq!((device.dpi, device.hz), (3200, 2000));
                assert_eq!(device.calls.len(), 3);
            }
            reconcile_automatic(&mut automation, Some(&game)).unwrap();
            reconcile_automatic(&mut automation, None).unwrap();
            let device = values.lock().unwrap();
            assert_eq!((device.dpi, device.hz), (3200, 2000));
        });
    }

    #[test]
    fn queued_automatic_exit_waits_for_manual_intent_and_partial_completion() {
        let _serial = TEST_NATIVE.lock().unwrap_or_else(|e| e.into_inner());
        for fail in [false, true] {
            let (values, helper) = fake_native();
            let mut automation = automation::NativeAutomation::default();
            let mut game = profile("Zaunkoenig:M3K");
            game.settings.dpi = Some(1600);
            game.settings.polling_rate_hz = None;
            native_hid::with_test_helper(helper, || {
                reconcile_automatic(&mut automation, Some(&game))
            })
            .unwrap();
            values.lock().unwrap().fail_manual = fail;
            let (started_tx, started_rx) = std::sync::mpsc::channel();
            let (release_tx, release_rx) = std::sync::mpsc::channel();
            let manual_values = values.clone();
            let manual = std::thread::spawn(move || {
                native_hid::with_test_helper(
                    Box::new(move |request| {
                        manual_values.lock().unwrap().dpi = request["dpi"].as_u64().unwrap() as u32;
                        started_tx.send(()).unwrap();
                        release_rx
                            .recv_timeout(std::time::Duration::from_secs(5))
                            .unwrap();
                        if fail {
                            anyhow::bail!("manual partial failure");
                        }
                        Ok(Some(Vec::new()))
                    }),
                    || apply_settings("Zaunkoenig", Some(3200), None),
                )
            });
            started_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert!(DEVICE_ACCESS.try_lock().is_err());
            let (queued_tx, queued_rx) = std::sync::mpsc::channel();
            let automatic = std::thread::spawn(move || {
                native_hid::with_test_helper(
                    Box::new(|_| panic!("manual takeover leaves no automatic write to restore")),
                    || {
                        queued_tx.send(()).unwrap();
                        reconcile_automatic(&mut automation, None)
                    },
                )
            });
            queued_rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            release_tx.send(()).unwrap();
            assert_eq!(manual.join().unwrap().is_err(), fail);
            automatic.join().unwrap().unwrap();
            assert_eq!(values.lock().unwrap().dpi, 3200);
        }
    }

    /// Exercises the real Rust -> Node.js round trip, so it needs Node.js on
    /// PATH and the native-hid/ checkout present next to Cargo.toml - not
    /// guaranteed in every CI environment, so it's opt-in rather than part
    /// of the default `cargo test` run. Run explicitly with
    /// `cargo test -- --ignored native_hid`.
    #[test]
    #[ignore = "requires Node.js on PATH and the native-hid/ checkout"]
    fn native_hid_helper_reports_no_driver_for_an_unknown_brand() {
        let outcome = apply_profile(&profile("NotARealBrand:Some Mouse"));
        assert!(!outcome.unwrap());
    }

    #[test]
    #[ignore = "requires Node.js on PATH and the native-hid/ checkout"]
    fn native_hid_helper_errors_when_no_matching_device_is_connected() {
        let outcome = apply_profile(&profile("Razer:Viper V3 Pro"));
        assert!(
            outcome.is_err(),
            "expected an error with no Razer mouse connected, got {outcome:?}"
        );
    }

    /// Discovery must see every vendor id the helper can drive, and every
    /// brand discovery writes into `device.id` must normalize to a helper
    /// brand key - otherwise a mouse is discovered but its battery or
    /// settings can never be read. Parses `native-hid/src/brands.mjs` (the
    /// helper's own table) so the two cannot drift apart silently.
    #[test]
    fn discovery_table_matches_the_native_hid_helper_brand_table() {
        let source = std::fs::read_to_string(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/native-hid/src/brands.mjs"
        ))
        .expect("the native-hid checkout ships next to Cargo.toml");
        let mut after_table = false;
        let mut helper_keys = Vec::new();
        let mut helper_vendor_ids = Vec::new();
        for line in source.lines() {
            if line.starts_with("export const BRAND_DRIVERS") {
                after_table = true;
                continue;
            }
            if !after_table {
                continue;
            }
            if let Some(start) = line.find("vendorIds: [") {
                let rest = &line[start + "vendorIds: [".len()..];
                let end = rest.find(']').expect("vendorIds lists close on their line");
                for value in rest[..end].split(',') {
                    let value = value.trim();
                    if value.is_empty() {
                        continue;
                    }
                    helper_vendor_ids.push(
                        u16::from_str_radix(value.trim_start_matches("0x"), 16)
                            .expect("brands.mjs vendor ids are hex"),
                    );
                }
            } else if let Some(key) = line.strip_suffix(": {") {
                helper_keys.push(key.trim().trim_matches('"').to_owned());
            }
        }
        assert!(
            !helper_vendor_ids.is_empty(),
            "parsed no vendor ids - did brands.mjs's format change?"
        );
        let discoverable = |id: u16| {
            // The special-cased vendor ids in `discovered_brand`: CompX's
            // shared page, Logitech's HID++ transport, and Pulsar's own
            // Rust-driver vendor id.
            [pulsar::VENDOR_ID, COMPX_VENDOR_ID, LOGITECH_VENDOR_ID].contains(&id)
                || delux::SUPPORTED_VENDOR_IDS.contains(&id)
                || KNOWN_BRANDS.iter().any(|(_, ids)| ids.contains(&id))
        };
        for id in helper_vendor_ids {
            assert!(
                discoverable(id),
                "vendor id 0x{id:04x} is in brands.mjs but discovery cannot see it"
            );
        }
        let compx_brands = [0xf520, 0xfb56, 0xf5f7].map(|id| compx_brand(id).unwrap());
        for brand in KNOWN_BRANDS
            .iter()
            .map(|(brand, _)| *brand)
            .chain(compx_brands)
        {
            let key = brand.trim().to_lowercase();
            assert!(
                helper_keys.contains(&key),
                "discovery brand {brand:?} has no {key:?} key in brands.mjs"
            );
        }
    }

    #[test]
    fn compx_products_go_to_their_own_brand() {
        // Teevolution Terra Pro, VGN Dragonfly F2 Master+, Noir Gear M1-NEX.
        assert_eq!(compx_brand(0xf520), Some("Teevolution"));
        assert_eq!(compx_brand(0xfb57), Some("VGN"));
        assert_eq!(compx_brand(0xf500), None);
        // Pulsar 4K Wireless Receiver: native Pulsar driver, not Teevolution.
        assert_eq!(compx_brand(0xf509), Some("Pulsar"));
        // Scyrox V8S wired, its Turbo 8k dongle and the V8's 8K dongle, which
        // the Teevolution client cannot drive.
        for id in [0xf515, 0xf517, 0xf5f7] {
            assert_eq!(compx_brand(id), Some("Scyrox"));
        }
    }

    #[test]
    #[ignore = "prints what discovery sees on live hardware; needs a supported mouse connected"]
    fn discovery_lists_the_connected_mice() {
        let mice = detect_mice();
        for mouse in &mice {
            println!("{mouse:?}");
        }
        assert!(!mice.is_empty(), "discovery found no mice");
    }
}
