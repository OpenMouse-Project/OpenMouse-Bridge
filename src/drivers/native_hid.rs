//! Falls back to the bundled Node.js helper (`native-hid/`) for any brand
//! that doesn't have a dependency-free native Rust driver. The helper reuses
//! OpenMouse's own hardware-verified `@openmouse/protocol` WebHID driver
//! classes through a small adapter, instead of Bridge reimplementing every
//! vendor's wire protocol from scratch - see `native-hid/README.md`.

#[cfg(target_os = "windows")]
use std::os::windows::process::CommandExt;
use std::{
    io::{Read, Write},
    path::{Path, PathBuf},
    process::{Child, Command, Output, Stdio},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
#[cfg(target_os = "windows")]
use windows_sys::Win32::System::Threading::CREATE_NO_WINDOW;

use crate::config::ApplicationProfile;

/// Generous: covers Node module resolution/startup plus the helper's own
/// per-candidate probe timeouts (a few seconds each, for a handful of HID
/// interfaces at most).
const HELPER_TIMEOUT: Duration = Duration::from_secs(10);
/// Room for the described devices a request carries (their parsed
/// collections run to a few KiB each).
const HELPER_INPUT_LIMIT: usize = 1024 * 1024;
const HELPER_OUTPUT_LIMIT: usize = 64 * 1024;

const EXIT_OK: i32 = 0;
const EXIT_NO_DRIVER: i32 = 3;

/// The devices a request may use, as Bridge described them (see
/// `drivers::registry`). Without them the helper falls back to its own
/// vendor table.
#[derive(Clone, Debug, Default)]
pub(crate) struct Devices {
    pub described: Vec<crate::hid::DescribedDevice>,
    /// None of the devices is filed under the requested brand: the helper
    /// keeps one whose own status reports the brand.
    pub match_status_brand: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Target<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    devices: Option<&'a [crate::hid::DescribedDevice]>,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    match_status_brand: bool,
}

impl<'a> Target<'a> {
    fn of(devices: Option<&'a Devices>) -> Self {
        Self {
            devices: devices.map(|devices| devices.described.as_slice()),
            match_status_brand: devices.is_some_and(|devices| devices.match_status_brand),
        }
    }
}

#[derive(Serialize)]
struct ApplyRequest<'a> {
    brand: &'a str,
    #[serde(flatten)]
    target: Target<'a>,
    #[serde(skip_serializing_if = "Option::is_none")]
    dpi: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none", rename = "pollingRateHz")]
    polling_rate_hz: Option<u32>,
    /// The profile's opaque panel settings (`ProfileSettings.snapshot`,
    /// e.g. `{"lightforceSwitchMode":"Optical"}`). The helper applies the
    /// fields its driver supports and skips the rest.
    #[serde(skip_serializing_if = "Option::is_none")]
    settings: Option<&'a serde_json::Value>,
}

#[derive(Serialize)]
struct StatusRequest<'a> {
    brand: &'a str,
    action: &'static str,
    #[serde(flatten)]
    target: Target<'a>,
}

/// The battery fields of `mouse-protocol`'s `MouseStatus`, as `apply.mjs`
/// prints them in status mode.
#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
struct StatusReply {
    battery_percent: Option<f64>,
    battery_state: Option<String>,
    /// The driver's own model name (`MouseStatus.name`), when the driver
    /// reports one - better than the receiver-level name discovery gets from
    /// the HID descriptor.
    device_name: Option<String>,
    /// The settings currently in the device's onboard memory, when the
    /// driver can read them. `dpi` is a number or a per-stage list in
    /// `MouseStatus`; anything else parses as `None`.
    dpi: Option<serde_json::Value>,
    polling_rate_hz: Option<f64>,
    switch_mode: Option<String>,
}

/// A battery level read from the mouse over native HID.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeBattery {
    pub percent: u8,
    pub charging: bool,
    /// The model name the driver itself reported, when it did.
    pub reported_name: Option<String>,
}

/// Everything the mouse reports about its own onboard-memory state: the
/// battery plus the settings currently in effect.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NativeStatus {
    /// `None` for a mouse that reports its settings but no battery (the
    /// 8BitDo Retro R8 through its receiver).
    pub battery: Option<NativeBattery>,
    pub dpi: Option<u32>,
    pub polling_rate_hz: Option<u32>,
    /// Logitech's LightForce switch mode; `None` for brands without one.
    pub switch_mode: Option<String>,
}

/// `MouseStatus.dpi` is either one number or a per-stage list; the stages
/// have no reliable "active" marker, so a list collapses to its first
/// stage - the one most drivers treat as the default.
fn coerce_dpi(value: Option<&serde_json::Value>) -> Option<u32> {
    match value? {
        serde_json::Value::Number(number) => number.as_u64().map(|dpi| dpi as u32),
        serde_json::Value::Array(stages) => stages
            .iter()
            .find_map(|stage| stage.as_u64().map(|dpi| dpi as u32)),
        _ => None,
    }
}

/// Pushes a profile's DPI/polling rate to the mouse via the Node helper.
/// Returns `Ok(true)` on a confirmed apply, `Ok(false)` when the helper has
/// no driver for this brand (most devices are still driven by the OpenMouse
/// web app over WebHID instead), and `Err` when a driver exists but the
/// apply itself failed (including the helper or Node.js being unavailable).
pub fn apply(profile: &ApplicationProfile, devices: Option<&Devices>) -> Result<bool> {
    let brand = profile.device.id.split(':').next().unwrap_or_default();
    apply_settings_with_snapshot(
        brand,
        profile.settings.dpi,
        profile.settings.polling_rate_hz,
        profile.settings.snapshot.as_ref(),
        devices,
    )
}

/// Pushes an explicit settings request from the local HTTP API. This shares
/// the exact helper path used by automatic profiles, so native device control
/// and profile switching cannot drift into separate protocol implementations.
pub fn apply_settings(
    brand: &str,
    dpi: Option<u32>,
    polling_rate_hz: Option<u32>,
    devices: Option<&Devices>,
) -> Result<bool> {
    apply_settings_with_snapshot(brand, dpi, polling_rate_hz, None, devices)
}

fn apply_settings_with_snapshot(
    brand: &str,
    dpi: Option<u32>,
    polling_rate_hz: Option<u32>,
    settings: Option<&serde_json::Value>,
    devices: Option<&Devices>,
) -> Result<bool> {
    let request = ApplyRequest {
        brand,
        target: Target::of(devices),
        dpi,
        polling_rate_hz,
        settings,
    };
    Ok(run_helper(&request)?.is_some())
}

/// Reads a `brand` mouse's status via the Node helper. `Ok(None)` means
/// the helper has no driver for the brand or the mouse reports no battery
/// (a wired mouse); `Err` means a driver exists but no mouse answered.
pub fn read_status(brand: &str, devices: Option<&Devices>) -> Result<Option<NativeStatus>> {
    let request = StatusRequest {
        brand,
        action: "status",
        target: Target::of(devices),
    };
    let Some(stdout) = run_helper(&request)? else {
        return Ok(None);
    };
    let reply: StatusReply = serde_json::from_slice(&stdout)
        .context("the native-hid helper returned an unreadable status")?;
    Ok(parse_status(reply))
}

/// Reads a `brand` mouse's current DPI and polling rate via the Node helper,
/// battery or not. `Ok(None)` means the helper has no driver for the brand;
/// either value is `None` when the driver cannot read it.
pub(super) fn read_settings(
    brand: &str,
    devices: Option<&Devices>,
) -> Result<Option<(Option<u32>, Option<u32>)>> {
    let request = StatusRequest {
        brand,
        action: "status",
        target: Target::of(devices),
    };
    let Some(stdout) = run_helper(&request)? else {
        return Ok(None);
    };
    let reply: StatusReply = serde_json::from_slice(&stdout)
        .context("the native-hid helper returned an unreadable status")?;
    Ok(Some((
        // Only a single DPI names the active stage; a per-stage list has no
        // reliable marker, so it gives nothing to restore.
        reply
            .dpi
            .as_ref()
            .and_then(serde_json::Value::as_u64)
            .and_then(|dpi| u32::try_from(dpi).ok()),
        reply
            .polling_rate_hz
            .and_then(|rate| u32::try_from(rate.round() as i64).ok()),
    )))
}

/// The reply's battery and settings, or `None` when it carries neither. A
/// driver fills in 0 for DPI and polling rate it could not read (a mouse
/// asleep behind its receiver), so 0 reads as unknown.
fn parse_status(reply: StatusReply) -> Option<NativeStatus> {
    let status = NativeStatus {
        battery: parse_battery(&reply),
        dpi: coerce_dpi(reply.dpi.as_ref()).filter(|dpi| *dpi > 0),
        polling_rate_hz: reply
            .polling_rate_hz
            .and_then(|rate| u32::try_from(rate.round() as i64).ok())
            .filter(|rate| *rate > 0),
        switch_mode: reply.switch_mode.filter(|mode| !mode.trim().is_empty()),
    };
    let has_settings = status.dpi.is_some() || status.polling_rate_hz.is_some();
    (status.battery.is_some() || has_settings).then_some(status)
}

fn parse_battery(reply: &StatusReply) -> Option<NativeBattery> {
    let percent = reply.battery_percent?;
    if !percent.is_finite() {
        return None;
    }
    Some(NativeBattery {
        percent: percent.round().clamp(0.0, 100.0) as u8,
        charging: reply
            .battery_state
            .as_ref()
            .is_some_and(|state| state.starts_with("Charging")),
        reported_name: reply
            .device_name
            .clone()
            .filter(|name| !name.trim().is_empty()),
    })
}

#[cfg(test)]
pub(super) type TestHelper = Box<dyn FnMut(&serde_json::Value) -> Result<Option<Vec<u8>>>>;

#[cfg(test)]
thread_local! {
    static TEST_HELPER: std::cell::RefCell<Option<TestHelper>> = const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(super) fn with_test_helper<R>(helper: TestHelper, operation: impl FnOnce() -> R) -> R {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            TEST_HELPER.with(|helper| *helper.borrow_mut() = None);
        }
    }
    TEST_HELPER.with(|slot| *slot.borrow_mut() = Some(helper));
    let _reset = Reset;
    operation()
}

/// Runs `apply.mjs` with `request` on stdin. Returns its stdout on success,
/// `None` when it has no driver for the brand, and `Err` otherwise.
pub(super) fn run_helper(request: &impl Serialize) -> Result<Option<Vec<u8>>> {
    #[cfg(test)]
    if let Some(result) = TEST_HELPER.with(|helper| {
        helper
            .borrow_mut()
            .as_mut()
            .map(|helper| helper(&serde_json::to_value(request)?))
    }) {
        return result;
    }

    let script = locate_apply_script()?;
    let payload = serde_json::to_vec(request).context("could not encode the native-hid request")?;

    if payload.len() > HELPER_INPUT_LIMIT {
        bail!("native-hid request exceeds the input limit");
    }

    let node = locate_node_binary();
    let mut command = Command::new(node.as_deref().unwrap_or_else(|| Path::new("node")));
    command
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
    let child = command.spawn().with_context(|| match &node {
        Some(bundled) => format!(
            "could not start the bundled Node.js runtime at {}",
            bundled.display()
        ),
        None => format!(
            "could not start Node.js to run {} - is Node.js installed and on PATH?",
            script.display()
        ),
    })?;

    let output = wait_with_timeout(child, payload, HELPER_TIMEOUT)?;
    match output.status.code() {
        Some(EXIT_OK) => Ok(Some(output.stdout)),
        Some(EXIT_NO_DRIVER) => Ok(None),
        Some(code) => bail!(
            "native-hid helper exited with status {code}: {}",
            String::from_utf8_lossy(&output.stderr).trim()
        ),
        None => bail!("native-hid helper was terminated by a signal"),
    }
}

pub fn spawn_button_listener(brand: &str) -> Result<Child> {
    let script = locate_apply_script()?.with_file_name("button-listener.mjs");
    let node = locate_node_binary();
    let mut command = Command::new(node.as_deref().unwrap_or_else(|| Path::new("node")));
    command
        .arg(&script)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(target_os = "windows")]
    command.creation_flags(CREATE_NO_WINDOW);
    command.spawn().with_context(|| {
        format!(
            "could not start {} for the {brand} button listener",
            script.display()
        )
    })
}

/// Finds `native-hid/src/apply.mjs` next to the running executable - how a
/// packaged Bridge release is expected to ship it - falling back to the
/// checkout's own source tree so `cargo run`/`cargo test` work without a
/// packaging step.
fn locate_apply_script() -> Result<PathBuf> {
    let packaged = installed_native_hid_dir().map(|dir| dir.join("src/apply.mjs"));
    let development = PathBuf::from(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/native-hid/src/apply.mjs"
    ));
    packaged
        .filter(|path| path.is_file())
        .or_else(|| {
            (development_checkout_allowed() && development.is_file()).then_some(development)
        })
        .context(
            "could not find native-hid/src/apply.mjs next to the Bridge executable \
             or in the source checkout",
        )
}

/// Whether the checkout Bridge was built from may supply the helper scripts.
/// A release binary carries the build machine's checkout path (a CI runner's
/// `D:\a\...` on Windows), which another account could create and fill on the
/// user's machine; so a release build only uses it when it runs from inside
/// that checkout (`cargo build --release` then `target/release/...`).
fn development_checkout_allowed() -> bool {
    cfg!(debug_assertions) || runs_inside(Path::new(env!("CARGO_MANIFEST_DIR")))
}

fn runs_inside(checkout: &Path) -> bool {
    let (Ok(exe), Ok(checkout)) = (
        std::env::current_exe().and_then(|exe| exe.canonicalize()),
        checkout.canonicalize(),
    ) else {
        return false;
    };
    exe.starts_with(checkout)
}

/// Finds the Node.js runtime a packaged Bridge release bundles at
/// `native-hid/node/` next to the executable (see `.github/workflows/release.yml`).
/// `None` means no bundled runtime was found, so the caller should fall back
/// to `node` on `PATH` - the normal case for `cargo run`/`cargo test`, which
/// don't produce a packaged layout.
fn locate_node_binary() -> Option<PathBuf> {
    let dir = installed_native_hid_dir()?.join("node");
    let candidate = if cfg!(target_os = "windows") {
        dir.join("node.exe")
    } else {
        dir.join("bin/node")
    };
    candidate.is_file().then_some(candidate)
}

/// The `native-hid/` directory a packaged Bridge release ships next to its
/// executable (or, in a macOS `.app`, under `Contents/Resources/`), if the
/// executable's location can be determined at all (it's an `Option` rather
/// than a hard error because the fallback paths this module's callers use
/// don't need it to succeed).
fn installed_native_hid_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    if let Some(bundle) = crate::platform::bundle_root() {
        return Some(bundle.join("Contents/Resources/native-hid"));
    }
    Some(std::env::current_exe().ok()?.parent()?.join("native-hid"))
}

fn read_capped(pipe: impl Read) -> Result<Vec<u8>> {
    let mut bytes = Vec::new();
    pipe.take((HELPER_OUTPUT_LIMIT + 1) as u64)
        .read_to_end(&mut bytes)?;
    if bytes.len() > HELPER_OUTPUT_LIMIT {
        bail!("native-hid helper exceeded the output limit");
    }
    Ok(bytes)
}

fn wait_with_timeout(mut child: Child, payload: Vec<u8>, timeout: Duration) -> Result<Output> {
    let deadline = Instant::now() + timeout;
    let outcome = (|| {
        let stdin = child
            .stdin
            .take()
            .context("native-hid helper stdin unavailable")?;
        let stdout = child
            .stdout
            .take()
            .context("native-hid helper stdout unavailable")?;
        let stderr = child
            .stderr
            .take()
            .context("native-hid helper stderr unavailable")?;
        let (tx, rx) = std::sync::mpsc::channel::<(usize, Result<Vec<u8>>)>();
        for (index, pipe) in [
            (1, Box::new(stdout) as Box<dyn Read + Send>),
            (2, Box::new(stderr) as Box<dyn Read + Send>),
        ] {
            let tx = tx.clone();
            std::thread::Builder::new()
                .name(format!("openmouse-helper-output-{index}"))
                .spawn(move || {
                    let _ = tx.send((index, read_capped(pipe)));
                })
                .context("could not start native-hid output reader")?;
        }
        std::thread::Builder::new()
            .name("openmouse-helper-input".into())
            .spawn(move || {
                let mut stdin = stdin;
                let result = stdin
                    .write_all(&payload)
                    .map(|()| Vec::new())
                    .map_err(anyhow::Error::from);
                drop(stdin);
                let _ = tx.send((0, result));
            })
            .context("could not start native-hid input writer")?;
        let mut received: [Option<Vec<u8>>; 3] = [None, None, None];
        let mut status = None;
        loop {
            if status.is_none() {
                status = child
                    .try_wait()
                    .context("could not poll the native-hid helper")?;
            }
            if let Some(status) = status
                && received.iter().all(Option::is_some)
            {
                return Ok(Output {
                    status,
                    stdout: received[1].take().unwrap(),
                    stderr: received[2].take().unwrap(),
                });
            }
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                bail!(
                    "the native-hid helper did not finish within {}s",
                    timeout.as_secs()
                );
            }
            match rx.recv_timeout(remaining.min(Duration::from_millis(10))) {
                Ok((index, result)) => received[index] = Some(result?),
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                    if received.iter().any(Option::is_none) {
                        bail!("native-hid I/O worker stopped");
                    }
                    std::thread::sleep(remaining.min(Duration::from_millis(10)));
                }
            }
        }
    })();
    if outcome.is_err() {
        let _ = child.kill();
        let _ = child.wait();
    }
    outcome
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn helper_output_is_bounded_before_json_decoding() {
        assert_eq!(
            read_capped(std::io::Cursor::new(vec![1; HELPER_OUTPUT_LIMIT]))
                .unwrap()
                .len(),
            HELPER_OUTPUT_LIMIT
        );
        assert!(read_capped(std::io::Cursor::new(vec![1; HELPER_OUTPUT_LIMIT + 1])).is_err());
    }

    fn reply(percent: Option<f64>, state: Option<&str>) -> StatusReply {
        StatusReply {
            battery_percent: percent,
            battery_state: state.map(str::to_owned),
            device_name: None,
            dpi: None,
            polling_rate_hz: None,
            switch_mode: None,
        }
    }

    fn named_reply(name: &str) -> StatusReply {
        StatusReply {
            battery_percent: Some(41.0),
            battery_state: Some("Discharging".into()),
            device_name: Some(name.to_owned()),
            dpi: None,
            polling_rate_hz: None,
            switch_mode: None,
        }
    }

    #[test]
    fn parses_battery_from_status() {
        assert_eq!(
            parse_status(reply(Some(41.0), Some("Discharging"))),
            Some(NativeStatus {
                battery: Some(NativeBattery {
                    percent: 41,
                    charging: false,
                    reported_name: None,
                }),
                dpi: None,
                polling_rate_hz: None,
                switch_mode: None,
            })
        );
        assert_eq!(
            parse_status(reply(Some(87.6), Some("Charging slowly"))),
            Some(NativeStatus {
                battery: Some(NativeBattery {
                    percent: 88,
                    charging: true,
                    reported_name: None,
                }),
                dpi: None,
                polling_rate_hz: None,
                switch_mode: None,
            })
        );
        assert_eq!(parse_status(reply(None, Some("Unknown"))), None);
        assert_eq!(
            parse_status(reply(Some(140.0), None))
                .and_then(|status| status.battery)
                .map(|battery| battery.percent),
            Some(100)
        );
        // The driver's model name rides along for better tray labels.
        assert_eq!(
            parse_status(named_reply("G Pro X Superlight 2")),
            Some(NativeStatus {
                battery: Some(NativeBattery {
                    percent: 41,
                    charging: false,
                    reported_name: Some("G Pro X Superlight 2".into()),
                }),
                dpi: None,
                polling_rate_hz: None,
                switch_mode: None,
            })
        );
        // A blank name is treated as no name.
        assert_eq!(
            parse_status(named_reply("   "))
                .and_then(|status| status.battery)
                .and_then(|battery| battery.reported_name),
            None
        );
    }

    #[test]
    fn parses_the_onboard_settings_from_status() {
        let mut logitech = reply(Some(81.0), Some("Discharging"));
        logitech.device_name = Some("G Pro X Superlight 2".into());
        logitech.dpi = Some(serde_json::json!(800));
        logitech.polling_rate_hz = Some(1000.0);
        logitech.switch_mode = Some("Optical".into());
        assert_eq!(
            parse_status(logitech),
            Some(NativeStatus {
                battery: Some(NativeBattery {
                    percent: 81,
                    charging: false,
                    reported_name: Some("G Pro X Superlight 2".into()),
                }),
                dpi: Some(800),
                polling_rate_hz: Some(1000),
                switch_mode: Some("Optical".into()),
            })
        );
        // Drivers that report a stage list collapse to the first stage, and
        // blank switch modes read as none.
        let mut staged = reply(Some(81.0), None);
        staged.dpi = Some(serde_json::json!([400, 800, 1600]));
        staged.switch_mode = Some("  ".into());
        let status = parse_status(staged).expect("staged status parses");
        assert_eq!(status.dpi, Some(400));
        assert_eq!(status.switch_mode, None);
    }

    #[test]
    fn keeps_the_settings_of_a_mouse_without_a_battery() {
        // The 8BitDo Retro R8 through its receiver: settings, no battery.
        let mut r8 = reply(None, Some("Unknown"));
        r8.dpi = Some(serde_json::json!(1200));
        r8.polling_rate_hz = Some(500.0);
        assert_eq!(
            parse_status(r8),
            Some(NativeStatus {
                battery: None,
                dpi: Some(1200),
                polling_rate_hz: Some(500),
                switch_mode: None,
            })
        );
        // Asleep, the driver fills both in with 0: nothing was read.
        let mut asleep = reply(None, Some("Unknown"));
        asleep.dpi = Some(serde_json::json!(0));
        asleep.polling_rate_hz = Some(0.0);
        assert_eq!(parse_status(asleep), None);
    }

    #[test]
    fn a_release_build_uses_the_checkout_only_from_inside_it() {
        let exe = std::env::current_exe().unwrap();
        assert!(runs_inside(exe.parent().unwrap()));
        assert!(!runs_inside(Path::new(
            "/no/such/checkout/openmouse-bridge"
        )));
        assert!(cfg!(not(debug_assertions)) || development_checkout_allowed());
    }
}
