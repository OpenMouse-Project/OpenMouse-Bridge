use std::{
    collections::{HashMap, HashSet},
    ffi::CString,
    sync::{
        Arc, Mutex, Once, OnceLock, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
    thread,
    time::{Duration, Instant, SystemTime},
};

use axum::extract::ws::{Message, WebSocket};
use hidapi::{HidApi, HidDevice, MAX_REPORT_DESCRIPTOR_SIZE};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, watch};

const MAX_REPORT_BYTES: usize = MAX_REPORT_DESCRIPTOR_SIZE;
const INPUT_QUEUE_CAPACITY: usize = 64;
const SOCKET_SEND_TIMEOUT: Duration = Duration::from_secs(2);
#[cfg(target_os = "windows")]
const READ_TIMEOUT_MS: i32 = 100;
/// How long a shared-handle reader waits between empty polls. The wait happens
/// with the device lock released, so a write never queues behind a read.
#[cfg(not(target_os = "windows"))]
const SHARED_READ_IDLE: std::time::Duration = std::time::Duration::from_millis(2);
const MICROSOFT_VENDOR_ID: u16 = 0x045E;
const RAZER_VENDOR_ID: u16 = 0x1532;
/// FIDO Alliance usage page: security keys (U2F/CTAP). Never offered over the
/// WebSocket, like the browser's own WebHID blocklist, so a page cannot talk
/// to a security key through Bridge.
const FIDO_USAGE_PAGE: u16 = 0xF1D0;
const RAZER_FEATURE_BUFFER_LEN: usize = 91;
const THERMALTAKE_VENDOR_ID: u16 = 0x264A;
/// The Iris's config collection holds only constant items, so Windows gives it
/// no caps and hidapi's rebuilt descriptor declares none of its 2052-byte
/// feature reports. Reads use this buffer (report id plus 2052 bytes) instead.
const THERMALTAKE_FEATURE_BUFFER_LEN: usize = 2053;
const DAREU_VENDOR_ID: u16 = 0x260D;
const DAREU_CONFIG_USAGE_PAGE: u16 = 0x000C;
/// Wired Dareu EK75 PRO (0x260D:0x0046) MI_03 exposes no Windows feature report
/// caps, so hidapi's rebuilt descriptor omits its 65-byte feature reports
/// (report id plus 64 payload bytes).
const DAREU_FEATURE_BUFFER_LEN: usize = 65;
const BEKEN_1D57_VENDOR_ID: u16 = 0x1D57;
const BEKEN_1D57_CONFIG_USAGE_PAGE: u16 = 0x000B;

/// Exact feature report buffer lengths (report id included) for 0x1D57 Beken
/// mice whose 0x0B config collection declares only Constant items, so Windows
/// strips its report caps and hidapi's rebuilt descriptor declares no feature
/// reports. Passing caps.FeatureReportByteLength (262 on wired 1d57:211b)
/// truncates GET_FEATURE to 6 bytes on hardware (262 & 0xff = 6), so reads
/// must request each report's exact length.
fn beken_1d57_feature_buffer_len(report_id: u8) -> Option<usize> {
    match report_id {
        0x04 => Some(56),  // DPI table and sensor switches
        0x05 => Some(15),  // lighting, sleep timers, debounce
        0x06 => Some(9),   // polling rate
        0x07 => Some(8),   // wake-up mode
        0x08 => Some(59),  // 18 button slots
        0x09 => Some(64),  // macro chunk
        0x0A => Some(128), // full profile
        0x0B => Some(8),   // firmware version
        0x0C => Some(10),  // profile header
        0xA0 => Some(8),   // read-back staging and readiness
        _ => None,
    }
}

/// Persistent Win32 HID handle for exact-length `HidD_SetFeature` calls on
/// Windows, closed automatically when the `OpenPath` is dropped.
#[cfg(target_os = "windows")]
struct WinFeatureHandle(isize);

#[cfg(target_os = "windows")]
impl Drop for WinFeatureHandle {
    fn drop(&mut self) {
        use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
        // SAFETY: `self.0` was returned by `CreateFileW` and checked != INVALID_HANDLE_VALUE.
        unsafe {
            CloseHandle(self.0 as HANDLE);
        }
    }
}

/// On Windows hidapi pads every `send_feature_report` buffer up to
/// `caps.FeatureReportByteLength` (262 bytes on wired 1d57:211b), which resets
/// the Beken control channel with ERROR_DEVICE_NOT_CONNECTED (1167). Calling
/// `HidD_SetFeature` directly with the exact report frame length avoids
/// padding while staying on the stock Windows HID driver.
///
/// Reuses one handle per open path and retries transient Beken USB STALLs
/// (Win32 error 31, ERROR_GEN_FAILURE) in place so Bridge never tears down and
/// re-enumerates the whole HID device on a routine stall.
#[cfg(target_os = "windows")]
fn send_exact_feature_report_windows(
    path: &CString,
    cached_handle: &Mutex<Option<WinFeatureHandle>>,
    frame: &[u8],
) -> Result<(), String> {
    use std::ffi::c_void;
    use windows_sys::Win32::{
        Foundation::{
            ERROR_GEN_FAILURE, GENERIC_READ, GENERIC_WRITE, GetLastError, HANDLE,
            INVALID_HANDLE_VALUE,
        },
        Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING},
    };

    #[link(name = "hid")]
    unsafe extern "system" {
        fn HidD_SetFeature(
            hid_device_object: HANDLE,
            report_buffer: *const c_void,
            report_buffer_length: u32,
        ) -> u8;
    }

    const MAX_STALL_ATTEMPTS: u32 = 6;
    const STALL_RETRY_DELAY: Duration = Duration::from_millis(35);

    let report_len = u32::try_from(frame.len())
        .map_err(|_| "HID feature report length exceeds u32".to_owned())?;
    let mut guard = cached_handle
        .lock()
        .map_err(|_| "native HID feature handle lock was poisoned".to_owned())?;

    if guard.is_none() {
        let path_str = path
            .to_str()
            .map_err(|_| "HID device path is not valid UTF-8".to_owned())?;
        let wide: Vec<u16> = path_str.encode_utf16().chain(std::iter::once(0)).collect();
        // SAFETY: `wide` is null-terminated; valid handles are owned by `WinFeatureHandle`.
        let handle = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_READ | GENERIC_WRITE,
                FILE_SHARE_READ | FILE_SHARE_WRITE,
                std::ptr::null(),
                OPEN_EXISTING,
                0,
                std::ptr::null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(format!(
                "could not open HID path for feature write (Win32 error {})",
                unsafe { GetLastError() }
            ));
        }
        *guard = Some(WinFeatureHandle(handle as isize));
    }

    let handle = guard.as_ref().expect("initialized above").0 as HANDLE;
    for attempt in 0..MAX_STALL_ATTEMPTS {
        // SAFETY: `handle` is open for the duration of `guard`, and `frame` is valid for `report_len`.
        let ok = unsafe { HidD_SetFeature(handle, frame.as_ptr().cast(), report_len) };
        if ok != 0 {
            return Ok(());
        }
        let code = unsafe { GetLastError() };
        if code == ERROR_GEN_FAILURE && attempt + 1 < MAX_STALL_ATTEMPTS {
            thread::sleep(STALL_RETRY_DELAY);
            continue;
        }
        if code != ERROR_GEN_FAILURE {
            // Handle may be stale after unplug or bus reset; reopen next time.
            *guard = None;
        }
        return Err(format!("HidD_SetFeature failed (Win32 error {code})"));
    }
    unreachable!()
}
const RESUME_WATCH_STEP: Duration = Duration::from_secs(2);
/// A step that overshoots by this much means the machine was suspended.
const RESUME_GAP_THRESHOLD: Duration = Duration::from_secs(15);
const RESUME_REOPEN_ATTEMPTS: u32 = 8;
const RESUME_REOPEN_DELAY: Duration = Duration::from_secs(1);
static NEXT_SESSION_ID: AtomicU64 = AtomicU64::new(1);
static ACTIVE_SESSIONS: AtomicUsize = AtomicUsize::new(0);
/// Monotonic touch order for open HID devices, so the most recently opened
/// device sorts first without relying on clock resolution.
static ACTIVE_DEVICE_SEQ: AtomicU64 = AtomicU64::new(1);

/// A HID device the control panel currently holds open, as the status view
/// sees it. Device keys are allocated per websocket session (`hid-N`), so the
/// registry is keyed by session: one panel tab re-listing must not clear
/// another tab's open device.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct ActiveDeviceInfo {
    pub key: String,
    pub name: String,
    pub vendor_id: u16,
    pub product_id: u16,
}

struct ActiveDeviceEntry {
    info: ActiveDeviceInfo,
    seq: u64,
}

static ACTIVE_DEVICES: OnceLock<Mutex<HashMap<u64, HashMap<String, ActiveDeviceEntry>>>> =
    OnceLock::new();

fn active_device_registry() -> &'static Mutex<HashMap<u64, HashMap<String, ActiveDeviceEntry>>> {
    ACTIVE_DEVICES.get_or_init(|| Mutex::new(HashMap::new()))
}

fn note_device_opened(session_id: u64, summary: &DeviceSummary) {
    let mut registry = active_device_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    registry.entry(session_id).or_default().insert(
        summary.key.clone(),
        ActiveDeviceEntry {
            info: ActiveDeviceInfo {
                key: summary.key.clone(),
                name: summary.product_name.clone(),
                vendor_id: summary.vendor_id,
                product_id: summary.product_id,
            },
            seq: ACTIVE_DEVICE_SEQ.fetch_add(1, Ordering::Relaxed),
        },
    );
}

fn note_device_closed(session_id: u64, key: &str) {
    let mut registry = active_device_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    if let Some(devices) = registry.get_mut(&session_id) {
        devices.remove(key);
        if devices.is_empty() {
            registry.remove(&session_id);
        }
    }
}

fn note_session_ended(session_id: u64) {
    active_device_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .remove(&session_id);
}

/// The devices the control panel currently holds open over native HID, most
/// recently opened first. Empty when no HID session has a device open - e.g.
/// a wired mouse that was never opened still leaves no trace here, which is
/// why callers fall back to the battery list and the active profile.
pub fn active_devices() -> Vec<ActiveDeviceInfo> {
    let registry = active_device_registry()
        .lock()
        .unwrap_or_else(PoisonError::into_inner);
    let mut devices = registry
        .values()
        .flat_map(|devices| devices.values())
        .collect::<Vec<_>>();
    devices.sort_by_key(|entry| std::cmp::Reverse(entry.seq));
    devices
        .into_iter()
        .map(|entry| entry.info.clone())
        .collect()
}

#[derive(Debug, Deserialize)]
struct ClientMessage {
    id: u64,
    #[serde(flatten)]
    command: Command,
}

#[derive(Debug, Deserialize)]
#[serde(tag = "type", rename_all = "camelCase")]
enum Command {
    List {
        #[serde(rename = "vendorIds")]
        vendor_ids: Vec<u16>,
        #[serde(default)]
        usages: Vec<UsageFilter>,
    },
    Open {
        device: String,
    },
    Close {
        device: String,
    },
    Listen {
        device: String,
    },
    Unlisten {
        device: String,
    },
    SendReport {
        device: String,
        #[serde(rename = "reportId")]
        report_id: u8,
        data: Vec<u8>,
    },
    SendFeatureReport {
        device: String,
        #[serde(rename = "reportId")]
        report_id: u8,
        data: Vec<u8>,
    },
    ReceiveFeatureReport {
        device: String,
        #[serde(rename = "reportId")]
        report_id: u8,
    },
    ReceiveInputReport {
        device: String,
        #[serde(rename = "reportId")]
        report_id: u8,
    },
}

impl Command {
    fn kind(&self) -> &'static str {
        match self {
            Self::List { .. } => "list",
            Self::Open { .. } => "open",
            Self::Close { .. } => "close",
            Self::Listen { .. } => "listen",
            Self::Unlisten { .. } => "unlisten",
            Self::SendReport { .. } => "sendReport",
            Self::SendFeatureReport { .. } => "sendFeatureReport",
            Self::ReceiveFeatureReport { .. } => "receiveFeatureReport",
            Self::ReceiveInputReport { .. } => "receiveInputReport",
        }
    }
}

#[derive(Debug, Serialize)]
struct Reply {
    id: u64,
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    devices: Option<Vec<DeviceSummary>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    data: Option<Vec<u8>>,
}

impl Reply {
    fn ok(id: u64) -> Self {
        Self {
            id,
            ok: true,
            error: None,
            devices: None,
            data: None,
        }
    }

    fn error(id: u64, error: impl Into<String>) -> Self {
        Self {
            id,
            ok: false,
            error: Some(error.into()),
            devices: None,
            data: None,
        }
    }
}

#[derive(Debug, Serialize)]
struct InputReport {
    #[serde(rename = "type")]
    kind: &'static str,
    device: String,
    #[serde(rename = "reportId")]
    report_id: u8,
    data: Vec<u8>,
}

#[derive(Clone)]
struct InputSender {
    reports: mpsc::Sender<InputReport>,
    failed: watch::Sender<bool>,
}

impl InputSender {
    fn send(&self, report: InputReport) -> Result<(), ()> {
        if *self.failed.borrow() {
            return Err(());
        }
        if self.reports.try_send(report).is_err() {
            self.failed.send_replace(true);
            return Err(());
        }
        Ok(())
    }
}

fn input_channel() -> (
    InputSender,
    mpsc::Receiver<InputReport>,
    watch::Receiver<bool>,
) {
    let (reports, rx) = mpsc::channel(INPUT_QUEUE_CAPACITY);
    let (failed, failure_rx) = watch::channel(false);
    (InputSender { reports, failed }, rx, failure_rx)
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DeviceSummary {
    key: String,
    vendor_id: u16,
    product_id: u16,
    product_name: String,
    collections: Vec<CollectionInfo>,
}

#[derive(Clone, Debug, Default, Serialize)]
#[serde(rename_all = "camelCase")]
struct CollectionInfo {
    usage_page: u16,
    usage: u16,
    input_reports: Vec<ReportInfo>,
    output_reports: Vec<ReportInfo>,
    feature_reports: Vec<ReportInfo>,
    children: Vec<CollectionInfo>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportInfo {
    report_id: u8,
    items: Vec<ReportItem>,
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ReportItem {
    report_size: u32,
    report_count: u32,
}

#[derive(Clone, Debug, Default)]
struct ReportLayout {
    feature_bits: HashMap<u8, usize>,
    input_bits: HashMap<u8, usize>,
    output_bits: HashMap<u8, usize>,
    /// Input reports that only carry pointer movement or key presses.
    system_inputs: HashSet<u8>,
}

/// Whether a top-level collection is the system's own mouse, keyboard or
/// system control. WebHID never gives a page their input reports.
fn is_system_collection(collection: &CollectionInfo) -> bool {
    collection.usage_page == 0x01 && matches!(collection.usage, 0x01 | 0x02 | 0x06 | 0x07 | 0x80)
}

fn input_report_ids(collection: &CollectionInfo, ids: &mut HashSet<u8>) {
    ids.extend(
        collection
            .input_reports
            .iter()
            .map(|report| report.report_id),
    );
    for child in &collection.children {
        input_report_ids(child, ids);
    }
}

/// The input reports declared by system collections and by no other.
fn system_input_reports(collections: &[CollectionInfo]) -> HashSet<u8> {
    let (mut system, mut other) = (HashSet::new(), HashSet::new());
    for collection in collections {
        let ids = if is_system_collection(collection) {
            &mut system
        } else {
            &mut other
        };
        input_report_ids(collection, ids);
    }
    &system - &other
}

impl ReportLayout {
    fn feature_buffer_len(&self, report_id: u8) -> Result<usize, String> {
        let bits = self.feature_bits.get(&report_id).copied().ok_or_else(|| {
            format!("feature report {report_id} is not declared by this interface")
        })?;
        Ok(bits
            .div_ceil(8)
            .saturating_add(1)
            .clamp(2, MAX_REPORT_BYTES))
    }

    fn input_buffer_len_for(&self, report_id: u8) -> Result<usize, String> {
        let bits =
            self.input_bits.get(&report_id).copied().ok_or_else(|| {
                format!("input report {report_id} is not declared by this interface")
            })?;
        Ok(bits
            .div_ceil(8)
            .saturating_add(1)
            .clamp(2, MAX_REPORT_BYTES))
    }

    fn input_buffer_len(&self) -> usize {
        self.input_bits
            .values()
            .copied()
            .max()
            .unwrap_or(8 * 64)
            .div_ceil(8)
            .saturating_add(1)
            .clamp(2, MAX_REPORT_BYTES)
    }

    fn input_uses_report_ids(&self) -> bool {
        self.input_bits.keys().any(|report_id| *report_id != 0)
    }
}

#[derive(Clone)]
struct CandidatePath {
    path: CString,
    layout: ReportLayout,
    usage_pages: Vec<u16>,
}

#[derive(Clone)]
struct Candidate {
    paths: Vec<CandidatePath>,
    summary: DeviceSummary,
}

struct OpenPath {
    #[cfg(target_os = "windows")]
    path: CString,
    #[cfg(target_os = "windows")]
    feature_handle: Mutex<Option<WinFeatureHandle>>,
    device: Arc<Mutex<HidDevice>>,
    layout: ReportLayout,
    usage_pages: Vec<u16>,
}

enum ReaderHandle {
    #[cfg(target_os = "windows")]
    Owned(HidDevice),
    #[cfg(not(target_os = "windows"))]
    Shared(Arc<Mutex<HidDevice>>),
}

impl ReaderHandle {
    fn read(&self, buffer: &mut [u8]) -> Result<usize, String> {
        match self {
            #[cfg(target_os = "windows")]
            Self::Owned(device) => device
                .read_timeout(buffer, READ_TIMEOUT_MS)
                .map_err(|error| error.to_string()),
            // The handle is shared with send_report, and std's Mutex is not
            // fair: a reader that blocks in read_timeout while holding the
            // lock, then immediately re-locks, can starve a writer for many
            // seconds - and the writer holds the session lock meanwhile, so
            // every other command (even `list`) stalls behind it. Read without
            // blocking under the lock and idle with it released instead.
            #[cfg(not(target_os = "windows"))]
            Self::Shared(device) => {
                let size = device
                    .lock()
                    .map_err(|_| "native HID lock was poisoned".to_owned())?
                    .read_timeout(buffer, 0)
                    .map_err(|error| error.to_string())?;
                if size == 0 {
                    thread::sleep(SHARED_READ_IDLE);
                }
                Ok(size)
            }
        }
    }
}

struct OpenDevice {
    paths: Vec<OpenPath>,
    vendor_id: u16,
    listening: bool,
    stop: Option<Arc<AtomicBool>>,
    readers: Vec<thread::JoinHandle<()>>,
}

impl OpenDevice {
    /// True when a listener was started and every reader thread has exited
    /// without being asked to stop.
    fn readers_died(&self) -> bool {
        self.listening
            && !self.readers.is_empty()
            && self.readers.iter().all(thread::JoinHandle::is_finished)
    }

    fn stop_reader(&mut self) {
        if let Some(stop) = self.stop.take() {
            stop.store(true, Ordering::Release);
        }
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
        self.listening = false;
    }
}

impl Drop for OpenDevice {
    fn drop(&mut self) {
        self.stop_reader();
    }
}

struct HidSession {
    session_id: u64,
    api: HidApi,
    device_keys: HashMap<Vec<u8>, String>,
    last_device_keys: Option<Vec<String>>,
    candidates: HashMap<String, Candidate>,
    open_devices: HashMap<String, OpenDevice>,
    listeners: HashSet<String>,
    input_tx: InputSender,
}

impl HidSession {
    fn new(session_id: u64, input_tx: InputSender) -> Result<Self, String> {
        Ok(Self {
            session_id,
            api: new_api().map_err(|error| format!("could not initialize native HID: {error}"))?,
            device_keys: HashMap::new(),
            last_device_keys: None,
            candidates: HashMap::new(),
            open_devices: HashMap::new(),
            listeners: HashSet::new(),
            input_tx,
        })
    }

    fn execute(&mut self, message: ClientMessage) -> Reply {
        let id = message.id;
        let command = message.command.kind();
        let vendor_count = match &message.command {
            Command::List { vendor_ids, .. } => Some(vendor_ids.len()),
            _ => None,
        };
        let started = Instant::now();
        let outcome = match message.command {
            Command::List { vendor_ids, usages } => {
                self.list(vendor_ids, usages).map(|devices| Reply {
                    devices: Some(devices),
                    ..Reply::ok(id)
                })
            }
            Command::Open { device } => self.open(&device).map(|()| Reply::ok(id)),
            Command::Close { device } => self.close(&device).map(|()| Reply::ok(id)),
            Command::Listen { device } => self.listen(&device).map(|()| Reply::ok(id)),
            Command::Unlisten { device } => self.unlisten(&device).map(|()| Reply::ok(id)),
            Command::SendReport {
                device,
                report_id,
                data,
            } => self
                .with_recovery(&device, |session| {
                    session.send_report(&device, report_id, data.clone(), false)
                })
                .map(|()| Reply::ok(id)),
            Command::SendFeatureReport {
                device,
                report_id,
                data,
            } => self
                .with_recovery(&device, |session| {
                    session.send_report(&device, report_id, data.clone(), true)
                })
                .map(|()| Reply::ok(id)),
            Command::ReceiveFeatureReport { device, report_id } => self
                .with_recovery(&device, |session| {
                    session.receive_feature_report(&device, report_id)
                })
                .map(|data| Reply {
                    data: Some(data),
                    ..Reply::ok(id)
                }),
            Command::ReceiveInputReport { device, report_id } => self
                .with_recovery(&device, |session| {
                    session.receive_input_report(&device, report_id)
                })
                .map(|data| Reply {
                    data: Some(data),
                    ..Reply::ok(id)
                }),
        };
        let reply = outcome.unwrap_or_else(|error| Reply::error(id, error));
        let elapsed_ms = started.elapsed().as_millis();
        let device_count = reply.devices.as_ref().map(Vec::len);
        let listed_keys = reply.devices.as_ref().map(|devices| {
            devices
                .iter()
                .map(|device| device.key.clone())
                .collect::<Vec<_>>()
        });
        let inventory_changed = listed_keys
            .as_ref()
            .is_some_and(|keys| self.last_device_keys.as_ref() != Some(keys));
        if let Some(keys) = listed_keys {
            self.last_device_keys = Some(keys);
        }
        if !reply.ok {
            tracing::warn!(
                session_id = self.session_id,
                request_id = id,
                command,
                elapsed_ms,
                error = reply.error.as_deref().unwrap_or("unknown error"),
                "HID command failed"
            );
        } else if command == "list" && elapsed_ms >= 1_000 {
            tracing::warn!(
                session_id = self.session_id,
                request_id = id,
                command,
                elapsed_ms,
                vendor_count,
                device_count,
                "HID enumeration was slow"
            );
        } else if matches!(command, "open" | "close") || (command == "list" && inventory_changed) {
            tracing::info!(
                session_id = self.session_id,
                request_id = id,
                command,
                elapsed_ms,
                vendor_count,
                device_count,
                "HID command completed"
            );
        } else {
            tracing::debug!(
                session_id = self.session_id,
                request_id = id,
                command,
                elapsed_ms,
                "HID command completed"
            );
        }
        reply
    }

    fn list(
        &mut self,
        vendor_ids: Vec<u16>,
        usages: Vec<UsageFilter>,
    ) -> Result<Vec<DeviceSummary>, String> {
        if vendor_ids.len() > 256 || usages.len() > 16 {
            return Err("too many HID vendor ids were requested".into());
        }
        let vendors: HashSet<u16> = vendor_ids.into_iter().collect();
        let usages: Vec<UsageFilter> = usages
            .into_iter()
            .filter(|usage| usage.usage_page >= VENDOR_DEFINED_USAGE_PAGE)
            .collect();
        refresh_api(&mut self.api)
            .map_err(|error| format!("could not refresh HID devices: {error}"))?;

        // Reconcile against the full inventory, not the requested vendor filter:
        // a picker scanning one brand must not close another brand's device.
        let present = self.api.device_list().map(device_group_key).collect();
        self.reconcile_inventory(&present)?;

        if vendors.is_empty() && usages.is_empty() {
            return Ok(Vec::new());
        }

        // Ordered, so devices are keyed and listed the same way every time.
        let mut by_device = std::collections::BTreeMap::<Vec<u8>, Vec<hidapi::DeviceInfo>>::new();
        let blocked = security_key_paths(&self.api);
        for info in self.api.device_list() {
            if (vendors.contains(&info.vendor_id())
                || usages
                    .iter()
                    .any(|usage| usage.matches(info.usage_page(), info.usage())))
                && !blocked.contains(info.path())
                && !is_receiver_child(info.path())
            {
                by_device
                    .entry(device_group_key(info))
                    .or_default()
                    .push(info.clone());
            }
        }

        let mut summaries = Vec::with_capacity(by_device.len());
        for (device_id, infos) in by_device {
            let key = if let Some(key) = self.device_keys.get(&device_id) {
                key.clone()
            } else {
                let key = self.unused_key(stable_device_key(&device_id));
                self.device_keys.insert(device_id, key.clone());
                key
            };
            let paths = infos.iter().map(|info| info.path()).collect::<HashSet<_>>();
            if self.candidates.get(&key).is_none_or(|candidate| {
                candidate.paths.len() != paths.len()
                    || candidate
                        .paths
                        .iter()
                        .any(|path| !paths.contains(path.path.as_c_str()))
            }) {
                if !self.open_devices.contains_key(&key) {
                    let candidate = inspect_candidate(&self.api, key.clone(), &infos)?;
                    self.candidates.insert(key.clone(), candidate);
                } else {
                    self.recover(&key)?;
                }
            }
            if let Some(candidate) = self.candidates.get(&key) {
                summaries.push(candidate.summary.clone());
                tracing::debug!(
                    session_id = self.session_id,
                    device_key = %candidate.summary.key,
                    vendor_id = format_args!("{:#06x}", candidate.summary.vendor_id),
                    product_id = format_args!("{:#06x}", candidate.summary.product_id),
                    product_name = %candidate.summary.product_name,
                    path_count = candidate.paths.len(),
                    "HID device enumerated"
                );
            }
        }
        summaries.sort_by(|left, right| left.key.cmp(&right.key));
        Ok(summaries)
    }

    /// `key`, or with a counter appended when another device in this session
    /// already has it (two identical devices with no serial).
    fn unused_key(&self, key: String) -> String {
        let taken = |candidate: &str| self.device_keys.values().any(|used| used == candidate);
        if !taken(&key) {
            return key;
        }
        (2..)
            .map(|count| format!("{key}-{count}"))
            .find(|candidate| !taken(candidate))
            .unwrap_or(key)
    }

    fn reconcile_inventory(&mut self, present: &HashSet<Vec<u8>>) -> Result<(), String> {
        let removed = self
            .device_keys
            .iter()
            .filter(|(identity, _)| !present.contains(*identity))
            .map(|(identity, key)| (identity.clone(), key.clone()))
            .collect::<Vec<_>>();
        for (identity, key) in removed {
            self.close(&key)?;
            self.listeners.remove(&key);
            self.candidates.remove(&key);
            self.device_keys.remove(&identity);
        }
        Ok(())
    }

    fn open(&mut self, key: &str) -> Result<(), String> {
        if self
            .open_devices
            .get(key)
            .is_some_and(OpenDevice::readers_died)
        {
            // Every reader exited on an I/O error: the handles are dead
            // (typically after hibernate re-enumerated USB).
            return self.recover(key);
        }
        if self.open_devices.contains_key(key) {
            // Re-selecting an already-open device still makes it the current
            // one for status purposes.
            if let Some(candidate) = self.candidates.get(key) {
                note_device_opened(self.session_id, &candidate.summary);
            }
            return Ok(());
        }
        let candidate = self
            .candidates
            .get(key)
            .ok_or_else(|| "the selected HID interface is no longer available".to_owned())?;
        let mut paths = Vec::with_capacity(candidate.paths.len());
        let mut errors = Vec::new();
        for candidate_path in &candidate.paths {
            match self.api.open_path(&candidate_path.path) {
                Ok(device) => paths.push(OpenPath {
                    #[cfg(target_os = "windows")]
                    path: candidate_path.path.clone(),
                    #[cfg(target_os = "windows")]
                    feature_handle: Mutex::new(None),
                    device: Arc::new(Mutex::new(device)),
                    layout: candidate_path.layout.clone(),
                    usage_pages: candidate_path.usage_pages.clone(),
                }),
                Err(error) => errors.push(error.to_string()),
            }
        }
        if paths.is_empty() {
            return Err(format!(
                "could not open the HID interface: {}",
                errors.join("; ")
            ));
        }
        tracing::info!(
            session_id = self.session_id,
            device_key = key,
            vendor_id = format_args!("{:#06x}", candidate.summary.vendor_id),
            product_id = format_args!("{:#06x}", candidate.summary.product_id),
            opened_paths = paths.len(),
            failed_paths = errors.len(),
            "HID device opened"
        );
        self.open_devices.insert(
            key.to_owned(),
            OpenDevice {
                paths,
                vendor_id: candidate.summary.vendor_id,
                listening: false,
                stop: None,
                readers: Vec::new(),
            },
        );
        if self.listeners.contains(key) {
            self.start_reader(key)?;
        }
        if let Some(candidate) = self.candidates.get(key) {
            note_device_opened(self.session_id, &candidate.summary);
        }
        Ok(())
    }

    /// Runs a device I/O operation, and when the handle turns out to be dead
    /// (USB re-enumerated after hibernate/resume) re-resolves the device,
    /// reopens it, and retries once.
    fn with_recovery<T>(
        &mut self,
        key: &str,
        mut operation: impl FnMut(&Self) -> Result<T, String>,
    ) -> Result<T, String> {
        let error = match operation(self) {
            Ok(value) => return Ok(value),
            Err(error) => error,
        };
        if !self.open_devices.contains_key(key) || !error.starts_with("could not ") {
            return Err(error);
        }
        tracing::warn!(
            session_id = self.session_id,
            device_key = key,
            %error,
            "HID I/O failed; re-enumerating and reopening the device"
        );
        if let Err(recover_error) = self.recover(key) {
            return Err(format!("{error} (reopen failed: {recover_error})"));
        }
        operation(self)
    }

    /// After a resume every pre-suspend handle is dead and USB may still be
    /// re-enumerating, so reopen each open device, waiting briefly for it to
    /// reappear. Listeners are kept so readers restart on the new handles.
    fn handle_resume(&mut self) {
        let keys = self.open_devices.keys().cloned().collect::<Vec<_>>();
        if keys.is_empty() {
            let _ = refresh_api(&mut self.api);
            return;
        }
        for key in keys {
            for attempt in 1..=RESUME_REOPEN_ATTEMPTS {
                match self.recover(&key) {
                    Ok(()) => break,
                    Err(error) if attempt == RESUME_REOPEN_ATTEMPTS => {
                        tracing::warn!(
                            session_id = self.session_id,
                            device_key = %key,
                            %error,
                            "HID device did not return after resume"
                        );
                    }
                    Err(_) => thread::sleep(RESUME_REOPEN_DELAY),
                }
            }
        }
    }

    /// Drops the device's handles, re-enumerates, rebuilds its paths from the
    /// fresh inventory, and reopens it.
    fn recover(&mut self, key: &str) -> Result<(), String> {
        self.close(key)?;
        refresh_api(&mut self.api)
            .map_err(|error| format!("could not refresh HID devices: {error}"))?;
        let identity = self
            .device_keys
            .iter()
            .find(|(_, device_key)| device_key.as_str() == key)
            .map(|(identity, _)| identity.clone())
            .ok_or_else(|| "the selected HID interface is no longer available".to_owned())?;
        let blocked = security_key_paths(&self.api);
        let infos = self
            .api
            .device_list()
            .filter(|info| device_group_key(info) == identity && !blocked.contains(info.path()))
            .cloned()
            .collect::<Vec<_>>();
        if infos.is_empty() {
            self.listeners.remove(key);
            self.candidates.remove(key);
            self.device_keys.remove(&identity);
            return Err("the HID device is no longer connected".into());
        }
        let candidate = inspect_candidate(&self.api, key.to_owned(), &infos)?;
        self.candidates.insert(key.to_owned(), candidate);
        self.open(key)
    }

    fn close(&mut self, key: &str) -> Result<(), String> {
        let Some(mut open) = self.open_devices.remove(key) else {
            return Ok(());
        };
        open.stop_reader();
        note_device_closed(self.session_id, key);
        Ok(())
    }

    fn listen(&mut self, key: &str) -> Result<(), String> {
        if !self.candidates.contains_key(key) {
            return Err("the selected HID interface is no longer available".into());
        }
        self.listeners.insert(key.to_owned());
        if self.open_devices.contains_key(key) {
            self.start_reader(key)?;
        }
        Ok(())
    }

    fn start_reader(&mut self, key: &str) -> Result<(), String> {
        let reader_specs = {
            let open = self
                .open_devices
                .get(key)
                .ok_or_else(|| "the HID interface must be open before listening".to_owned())?;
            if open.listening {
                return Ok(());
            }
            open.paths
                .iter()
                // On 0x1D57 Beken devices the 0x000B config collection is feature-only
                // (InputReportByteLength = 0 on Windows); starting ReadFile on it
                // immediately fails with ERROR_INVALID_USER_BUFFER (0x6F8).
                .filter(|path| {
                    !(open.vendor_id == BEKEN_1D57_VENDOR_ID
                        && path.layout.input_bits.is_empty()
                        && path.usage_pages.contains(&BEKEN_1D57_CONFIG_USAGE_PAGE))
                })
                .map(|path| {
                    #[cfg(target_os = "windows")]
                    let device =
                        ReaderHandle::Owned(self.api.open_path(&path.path).map_err(|error| {
                            format!("could not open HID input reader: {error}")
                        })?);
                    #[cfg(not(target_os = "windows"))]
                    let device = ReaderHandle::Shared(Arc::clone(&path.device));
                    Ok((
                        device,
                        path.layout.input_buffer_len(),
                        path.layout.input_uses_report_ids(),
                        path.layout.system_inputs.clone(),
                    ))
                })
                .collect::<Result<Vec<_>, String>>()?
        };

        let open = self
            .open_devices
            .get_mut(key)
            .ok_or_else(|| "the HID interface must be open before listening".to_owned())?;
        let stop = Arc::new(AtomicBool::new(false));
        // Stored before any reader starts, so a later spawn failure can stop and
        // join the readers already running instead of leaving them to block cleanup.
        open.stop = Some(Arc::clone(&stop));
        for (index, (device, buffer_len, uses_report_ids, system_inputs)) in
            reader_specs.into_iter().enumerate()
        {
            let thread_stop = Arc::clone(&stop);
            let tx = self.input_tx.clone();
            let device_key = key.to_owned();
            let reader = thread::Builder::new()
                .name(format!("openmouse-hid-{key}-{index}"))
                .spawn(move || {
                    let mut buffer = vec![0; buffer_len];
                    while !thread_stop.load(Ordering::Acquire) {
                        match device.read(&mut buffer) {
                            Ok(0) => {}
                            Ok(size) => {
                                let (report_id, data) = if uses_report_ids {
                                    (buffer[0], buffer[1..size].to_vec())
                                } else {
                                    (0, buffer[..size].to_vec())
                                };
                                // Movement comes up to 1000 times a second or more.
                                // It filled the queue while a command ran, which
                                // ends the session.
                                if system_inputs.contains(&report_id) {
                                    continue;
                                }
                                if tx
                                    .send(InputReport {
                                        kind: "inputreport",
                                        device: device_key.clone(),
                                        report_id,
                                        data,
                                    })
                                    .is_err()
                                {
                                    thread_stop.store(true, Ordering::Release);
                                    break;
                                }
                            }
                            Err(error) => {
                                tracing::warn!(
                                    device = %device_key,
                                    interface = index,
                                    %error,
                                    "Native HID input reader stopped"
                                );
                                break;
                            }
                        }
                    }
                });
            match reader {
                Ok(reader) => open.readers.push(reader),
                Err(error) => {
                    open.stop_reader();
                    return Err(format!("could not start the HID input reader: {error}"));
                }
            }
        }
        open.listening = true;
        Ok(())
    }

    fn unlisten(&mut self, key: &str) -> Result<(), String> {
        self.listeners.remove(key);
        if let Some(open) = self.open_devices.get_mut(key) {
            open.stop_reader();
        }
        Ok(())
    }

    fn send_report(
        &self,
        key: &str,
        report_id: u8,
        data: Vec<u8>,
        feature: bool,
    ) -> Result<(), String> {
        if data.len() >= MAX_REPORT_BYTES {
            return Err("HID report exceeds the native descriptor limit".into());
        }
        let open = self
            .open_devices
            .get(key)
            .ok_or_else(|| "the HID interface is not open".to_owned())?;
        // An open device has several paths only when `grouped_device_key` matched
        // them by serial or Windows HID interface. A report still goes to exactly one.
        if open.paths.is_empty() {
            return Err("the HID interface has no open path".into());
        }
        let _access = crate::drivers::manual_report_access(open.vendor_id)
            .map_err(|error| error.to_string())?;
        let mut frame = Vec::with_capacity(data.len() + 1);
        frame.push(report_id);
        frame.extend_from_slice(&data);
        let mut last_error = None;
        let layouts: Vec<&ReportLayout> = open.paths.iter().map(|path| &path.layout).collect();
        for index in report_paths(&layouts, report_id, feature) {
            let path = &open.paths[index];
            #[cfg(target_os = "windows")]
            if feature
                && open.vendor_id == BEKEN_1D57_VENDOR_ID
                && !path.layout.feature_bits.contains_key(&report_id)
            {
                if !path.usage_pages.contains(&BEKEN_1D57_CONFIG_USAGE_PAGE) {
                    continue;
                }
                let result = path
                    .device
                    .lock()
                    .map_err(|_| "native HID lock was poisoned".to_owned())
                    .and_then(|_guard| {
                        send_exact_feature_report_windows(&path.path, &path.feature_handle, &frame)
                    });
                match result {
                    Ok(()) => return Ok(()),
                    Err(error) => {
                        last_error = Some(error);
                        continue;
                    }
                }
            }
            let result = path
                .device
                .lock()
                .map_err(|_| "native HID lock was poisoned".to_owned())
                .and_then(|device| {
                    if feature {
                        device.send_feature_report(&frame).map(|_| ())
                    } else {
                        device.write(&frame).map(|_| ())
                    }
                    .map_err(|error| error.to_string())
                });
            // The first path that takes the report is the only one written, so a
            // command never reaches the device twice.
            match result {
                Ok(()) => return Ok(()),
                Err(error) => last_error = Some(error),
            }
        }
        let operation = if feature { "feature" } else { "output" };
        Err(format!(
            "could not send {operation} report {report_id}: {}",
            last_error.unwrap_or_else(|| "no HID path was open".to_owned())
        ))
    }

    fn receive_input_report(&self, key: &str, report_id: u8) -> Result<Vec<u8>, String> {
        let open = self
            .open_devices
            .get(key)
            .ok_or_else(|| "the HID interface is not open".to_owned())?;
        let mut available = false;
        let mut last_error = None;
        for path in &open.paths {
            let buffer_len = match path.layout.input_buffer_len_for(report_id) {
                Ok(length) => length,
                Err(_) if open.vendor_id == MICROSOFT_VENDOR_ID => 73,
                Err(_) => continue,
            };
            available = true;
            let mut data = vec![0; buffer_len];
            data[0] = report_id;
            let result = path
                .device
                .lock()
                .map_err(|_| "native HID lock was poisoned".to_owned())
                .and_then(|device| {
                    device
                        .get_input_report(&mut data)
                        .map_err(|error| error.to_string())
                });
            match result {
                Ok(size) => {
                    tracing::info!(
                        session_id = self.session_id,
                        report_id,
                        size,
                        first_byte = data[0],
                        second_byte = data.get(1).unwrap_or(&0),
                        "DEBUG get_input_report result"
                    );
                    return Ok(report_payload(&data, size));
                }
                Err(error) => last_error = Some(error),
            }
        }
        if !available {
            return Err(format!(
                "input report {report_id} is not declared by this interface"
            ));
        }
        Err(format!(
            "could not receive input report {report_id}: {}",
            last_error.unwrap_or_else(|| "no HID path was open".to_owned())
        ))
    }

    fn receive_feature_report(&self, key: &str, report_id: u8) -> Result<Vec<u8>, String> {
        let open = self
            .open_devices
            .get(key)
            .ok_or_else(|| "the HID interface is not open".to_owned())?;
        let mut available = false;
        let mut fallback_response = None;
        let mut last_error = None;
        for path in &open.paths {
            let buffer_len = match path.layout.feature_buffer_len(report_id) {
                Ok(length) => length,
                Err(_) if open.vendor_id == RAZER_VENDOR_ID => RAZER_FEATURE_BUFFER_LEN,
                Err(_) if open.vendor_id == MICROSOFT_VENDOR_ID => 64,
                Err(_) if open.vendor_id == THERMALTAKE_VENDOR_ID => THERMALTAKE_FEATURE_BUFFER_LEN,
                Err(_) if open.vendor_id == DAREU_VENDOR_ID => {
                    if report_id != 0 || !path.usage_pages.contains(&DAREU_CONFIG_USAGE_PAGE) {
                        continue;
                    }
                    DAREU_FEATURE_BUFFER_LEN
                }
                Err(_) if open.vendor_id == BEKEN_1D57_VENDOR_ID => {
                    if !path.usage_pages.contains(&BEKEN_1D57_CONFIG_USAGE_PAGE) {
                        continue;
                    }
                    let Some(length) = beken_1d57_feature_buffer_len(report_id) else {
                        continue;
                    };
                    length
                }
                Err(_) => continue,
            };
            available = true;
            let mut data = vec![0; buffer_len];
            data[0] = report_id;
            let result = path
                .device
                .lock()
                .map_err(|_| "native HID lock was poisoned".to_owned())
                .and_then(|device| {
                    device
                        .get_feature_report(&mut data)
                        .map_err(|error| error.to_string())
                });
            match result {
                Ok(size) => {
                    let response = report_payload(&data, size);
                    if open.vendor_id != RAZER_VENDOR_ID || response.iter().any(|byte| *byte != 0) {
                        return Ok(response);
                    }
                    fallback_response.get_or_insert(response);
                }
                Err(error) => last_error = Some(error),
            }
        }
        if let Some(response) = fallback_response {
            return Ok(response);
        }
        if !available {
            return Err(format!(
                "feature report {report_id} is not declared by this interface"
            ));
        }
        Err(format!(
            "could not receive feature report {report_id}: {}",
            last_error.unwrap_or_else(|| "no HID path was open".to_owned())
        ))
    }
}

/// The bytes after the report-id byte of a read into `data`. hidapi on Windows
/// adds one to the count when the first byte is 0 (an unnumbered report), so a
/// read that fills the buffer reports one byte more than the buffer holds.
pub(crate) fn report_payload(data: &[u8], size: usize) -> Vec<u8> {
    data.get(1..size.min(data.len()))
        .unwrap_or_default()
        .to_vec()
}

/// hidapi enumerates devices outside its own initialisation lock, and on macOS
/// every enumeration shares one IOHIDManager and run loop, so two threads
/// enumerating at once can crash the process with SIGTRAP. Bridge enumerates
/// from the control-panel session, the battery poll, the 5-second device scan
/// and the tests, so every enumeration goes through this lock.
static ENUMERATION: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// hidapi's macOS backend schedules its IOHIDManager on the run loop of the
/// thread that first initialises it. When that thread exits (a test thread, or
/// a pool thread that went idle) the run loop goes with it, and the next
/// enumeration from any other thread traps. So the one-time initialisation runs
/// on a thread that lives as long as the process.
#[cfg(target_os = "macos")]
fn initialise_on_a_permanent_thread() {
    static INITIALISED: std::sync::Once = std::sync::Once::new();
    INITIALISED.call_once(|| {
        let (done, wait) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("openmouse-hid-init".into())
            .spawn(move || {
                let _ = HidApi::new();
                let _ = done.send(());
                loop {
                    std::thread::park();
                }
            });
        if spawned.is_ok() {
            let _ = wait.recv();
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn initialise_on_a_permanent_thread() {}

/// A new HID context (which enumerates), serialised with every other one.
pub(crate) fn new_api() -> hidapi::HidResult<HidApi> {
    let _guard = ENUMERATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    initialise_on_a_permanent_thread();
    HidApi::new()
}

/// Refreshes a context's device list, serialised with every other enumeration.
pub(crate) fn refresh_api(api: &mut HidApi) -> hidapi::HidResult<()> {
    let _guard = ENUMERATION
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    api.refresh_devices()
}

/// The interfaces of one device that declare a feature report, opened for a
/// native driver that talks to the mouse itself rather than through a control
/// panel session.
pub(crate) struct FeatureInterfaces {
    // Keeps the HID library initialised while the devices are open.
    _api: HidApi,
    pub interfaces: Vec<FeatureInterface>,
}

pub(crate) struct FeatureInterface {
    pub device: HidDevice,
    pub product_id: u16,
    /// Buffer size to read the feature report into, report id byte included.
    pub buffer_len: usize,
}

/// Opens every vendor-defined interface (usage page `0xff00` and up) of the
/// given products whose report descriptor declares feature report `report_id`.
/// Standard mouse, keyboard and consumer interfaces are never opened.
pub(crate) fn feature_interfaces(
    vendor_id: u16,
    product_ids: &[u16],
    report_id: u8,
) -> Result<FeatureInterfaces, String> {
    let api = new_api().map_err(|error| error.to_string())?;
    let mut seen = HashSet::new();
    let mut interfaces = Vec::new();
    for info in api.device_list() {
        if info.vendor_id() != vendor_id
            || !product_ids.contains(&info.product_id())
            || info.usage_page() < 0xff00
            || !seen.insert(info.path().to_bytes().to_vec())
        {
            continue;
        }
        let Ok(device) = api.open_path(info.path()) else {
            continue;
        };
        let mut descriptor = vec![0; MAX_REPORT_DESCRIPTOR_SIZE];
        let Ok(size) = device.get_report_descriptor(&mut descriptor) else {
            continue;
        };
        let Ok((_, layout)) = parse_report_descriptor(&descriptor[..size]) else {
            continue;
        };
        if let Ok(buffer_len) = layout.feature_buffer_len(report_id) {
            interfaces.push(FeatureInterface {
                device,
                product_id: info.product_id(),
                buffer_len,
            });
        }
    }
    Ok(FeatureInterfaces {
        _api: api,
        interfaces,
    })
}

/// Whether `path` is a hidraw node the Linux kernel made for a device paired
/// through a Logitech receiver (`hid-logitech-dj`), rather than the receiver
/// itself. Windows and macOS have no such node, so the control panel never
/// expects one: it reported the receiver's name ("USB Receiver"), was tried
/// first, and its HID++ probes went unanswered for 10-20 s before the panel
/// fell back to the real receiver. The panel reaches paired mice through the
/// receiver, as on the other platforms, so these nodes are left out. Bridge's
/// own bus scan leaves them out too: the receiver stands for its mice.
#[cfg(target_os = "linux")]
pub(crate) fn is_receiver_child(path: &std::ffi::CStr) -> bool {
    let Some(node) = path
        .to_str()
        .ok()
        .and_then(|path| path.strip_prefix("/dev/"))
    else {
        return false;
    };
    std::fs::read_to_string(format!("/sys/class/hidraw/{node}/device/uevent"))
        .is_ok_and(|uevent| is_receiver_child_uevent(&uevent))
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn is_receiver_child(_path: &std::ffi::CStr) -> bool {
    false
}

/// The `uevent` side of [`is_receiver_child`]: the per-device HID++ driver,
/// on a physical path with the receiver's device index appended
/// (`usb-0000:00:14.0-9/input2:1`). Wired and Bluetooth mice on the same
/// driver have no such suffix.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn is_receiver_child_uevent(uevent: &str) -> bool {
    let field = |name: &str| {
        uevent
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix('='))
    };
    field("DRIVER") == Some("logitech-hidpp-device")
        && field("HID_PHYS")
            .and_then(|phys| phys.rsplit_once('/'))
            .and_then(|(_, interface)| interface.split_once(':'))
            .is_some_and(|(input, index)| {
                input.starts_with("input")
                    && !index.is_empty()
                    && index.bytes().all(|byte| byte.is_ascii_digit())
            })
}

fn grouped_device_key(
    vendor_id: u16,
    product_id: u16,
    path: &[u8],
    serial: Option<&str>,
) -> Vec<u8> {
    // A serial is a verified physical identity, so every collection of that
    // device is one candidate. Without one, Windows collections group by their
    // interface's OS-assigned parent instance; anything else stays apart by path.
    let serial = serial.filter(|serial| !serial.is_empty());
    let interface = collection_interface(path);
    let (kind, identity) = match (serial, &interface) {
        (Some(serial), _) => (1, serial.as_bytes()),
        (None, Some(interface)) => (2, interface.as_bytes()),
        (None, None) => (0, path),
    };
    let mut key = Vec::with_capacity(13 + identity.len());
    key.extend_from_slice(&vendor_id.to_le_bytes());
    key.extend_from_slice(&product_id.to_le_bytes());
    key.push(kind);
    key.extend_from_slice(&(identity.len() as u64).to_le_bytes());
    key.extend_from_slice(identity);
    key
}

/// The key a device is listed under: the same for the same device across
/// sessions, page reloads and Bridge restarts, so the control panel can
/// remember what it learned about it (that a receiver carries a mouse, and
/// that mouse's name). Before, keys were numbered per session in no fixed
/// order, so a reload forgot all of it.
///
/// `hid-<vendor><product>-<hash>`, where the hash covers the device's
/// grouping identity (vendor, product and serial, or the interface or path
/// without one). The serial itself is never sent: WebHID does not give pages
/// serial numbers, and Bridge should not either.
fn stable_device_key(identity: &[u8]) -> String {
    // FNV-1a: fixed, unlike `HashMap`'s randomly seeded hasher.
    let hash = identity
        .iter()
        .fold(0xcbf2_9ce4_8422_2325_u64, |hash, byte| {
            (hash ^ u64::from(*byte)).wrapping_mul(0x0100_0000_01b3)
        });
    let id = |at: usize| {
        u16::from_le_bytes([
            identity.get(at).copied().unwrap_or(0),
            identity.get(at + 1).copied().unwrap_or(0),
        ])
    };
    let (vendor, product) = (id(0), id(2));
    format!(
        "hid-{vendor:04x}{product:04x}-{:08x}",
        hash as u32 ^ (hash >> 32) as u32
    )
}

/// The paths that carry a FIDO collection. A path is blocked whole, since one
/// hidraw node can hold a security key's collection beside others.
fn security_key_paths(api: &HidApi) -> HashSet<std::ffi::CString> {
    security_key_paths_in(
        api.device_list()
            .map(|info| (info.path(), info.usage_page())),
    )
}

fn security_key_paths_in<'a>(
    interfaces: impl Iterator<Item = (&'a std::ffi::CStr, u16)>,
) -> HashSet<std::ffi::CString> {
    interfaces
        .filter(|(_, usage_page)| *usage_page == FIDO_USAGE_PAGE)
        .map(|(path, _)| path.to_owned())
        .collect()
}

fn device_group_key(info: &hidapi::DeviceInfo) -> Vec<u8> {
    grouped_device_key(
        info.vendor_id(),
        info.product_id(),
        info.path().to_bytes(),
        info.serial_number(),
    )
}

/// The paths to try for a report, in order: those whose descriptor declares it,
/// or every path when none does (Razer descriptors are not parsed). The sender
/// stops at the first path that takes the report.
fn report_paths(layouts: &[&ReportLayout], report_id: u8, feature: bool) -> Vec<usize> {
    let declares = |layout: &ReportLayout| {
        if feature {
            layout.feature_bits.contains_key(&report_id)
        } else {
            layout.output_bits.contains_key(&report_id)
        }
    };
    let declared: Vec<usize> = (0..layouts.len())
        .filter(|&index| declares(layouts[index]))
        .collect();
    if declared.is_empty() {
        (0..layouts.len()).collect()
    } else {
        declared
    }
}

fn collection_interface(path: &[u8]) -> Option<String> {
    let path = std::str::from_utf8(path).ok()?.to_ascii_lowercase();
    let (hardware, rest) = path.strip_prefix(r"\\?\hid#")?.split_once('#')?;
    let (instance, _) = rest.split_once('#')?;
    let (hardware, _) = hardware.rsplit_once("&col")?;
    let (parent, _) = instance.rsplit_once('&')?;
    Some(format!("{hardware}#{parent}"))
}

fn inspect_candidate(
    api: &HidApi,
    key: String,
    infos: &[hidapi::DeviceInfo],
) -> Result<Candidate, String> {
    let primary = infos
        .first()
        .ok_or_else(|| "HID enumeration returned an empty interface".to_owned())?;
    let mut unique_paths = Vec::new();
    let mut seen_paths = HashSet::new();
    for info in infos {
        if seen_paths.insert(info.path().to_bytes().to_vec()) {
            unique_paths.push(info.path().to_owned());
        }
    }

    let inspect_descriptors = primary.vendor_id() != RAZER_VENDOR_ID;
    let mut collections = Vec::new();
    let mut paths = Vec::with_capacity(unique_paths.len());
    for path in unique_paths {
        let (mut path_collections, layout, _) =
            inspect_path(api, &path, infos, inspect_descriptors);
        let usage_pages = path_collections
            .iter()
            .map(|collection| collection.usage_page)
            .collect();
        collections.append(&mut path_collections);
        paths.push(CandidatePath {
            path,
            layout,
            usage_pages,
        });
    }

    Ok(Candidate {
        paths,
        summary: DeviceSummary {
            key,
            vendor_id: primary.vendor_id(),
            product_id: primary.product_id(),
            product_name: infos
                .iter()
                .find_map(|info| info.product_string().filter(|name| !name.is_empty()))
                .unwrap_or("HID device")
                .to_owned(),
            collections,
        },
    })
}

/// The collections and report layout of one path, parsed from its report
/// descriptor. When the descriptor is not read (`read_descriptor` false, as
/// for Razer) or cannot be, each collection the platform enumerated for the
/// path stands in with its usage page and usage only. The flag is whether the
/// descriptor was actually parsed.
fn inspect_path(
    api: &HidApi,
    path: &CString,
    infos: &[hidapi::DeviceInfo],
    read_descriptor: bool,
) -> (Vec<CollectionInfo>, ReportLayout, bool) {
    let parsed = read_descriptor
        .then(|| {
            api.open_path(path).ok().and_then(|device| {
                let mut descriptor = vec![0; MAX_REPORT_DESCRIPTOR_SIZE];
                let size = device.get_report_descriptor(&mut descriptor).ok()?;
                parse_report_descriptor(&descriptor[..size]).ok()
            })
        })
        .flatten();
    match parsed {
        Some((collections, layout)) => (collections, layout, true),
        None => (
            enumerated_collections(infos, path),
            ReportLayout::default(),
            false,
        ),
    }
}

fn enumerated_collections(infos: &[hidapi::DeviceInfo], path: &CString) -> Vec<CollectionInfo> {
    infos
        .iter()
        .filter(|info| info.path() == path.as_c_str())
        .map(|info| CollectionInfo {
            usage_page: info.usage_page(),
            usage: info.usage(),
            ..CollectionInfo::default()
        })
        .collect()
}

const VENDOR_DEFINED_USAGE_PAGE: u16 = 0xff00;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct UsageFilter {
    pub usage_page: u16,
    pub usage: Option<u16>,
}

impl UsageFilter {
    fn matches(&self, usage_page: u16, usage: u16) -> bool {
        self.usage_page == usage_page && self.usage.is_none_or(|id| id == usage)
    }
}

/// A device filter in the shape OpenMouse passes to
/// `navigator.hid.requestDevice` (`SUPPORTED_HID_FILTERS`): a device matches
/// when its vendor and product match and one of its top-level collections has
/// the usage page and usage, each part only when the filter names it.
#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub(crate) struct HidFilter {
    pub vendor_id: Option<u16>,
    pub product_id: Option<u16>,
    pub usage_page: Option<u16>,
    pub usage: Option<u16>,
}

impl HidFilter {
    fn matches_product(&self, vendor_id: u16, product_id: u16) -> bool {
        self.vendor_id.is_none_or(|id| id == vendor_id)
            && self.product_id.is_none_or(|id| id == product_id)
    }

    fn matches_usage(&self, usage_page: u16, usage: u16) -> bool {
        self.usage_page.is_none_or(|page| page == usage_page)
            && self.usage.is_none_or(|id| id == usage)
    }

    fn matches_info(&self, info: &hidapi::DeviceInfo) -> bool {
        self.matches_product(info.vendor_id(), info.product_id())
            && self.matches_usage(info.usage_page(), info.usage())
    }

    fn matches_device(&self, device: &DescribedDevice) -> bool {
        self.matches_product(device.vendor_id, device.product_id)
            && device
                .collections
                .iter()
                .any(|collection| self.matches_usage(collection.usage_page, collection.usage))
    }
}

/// One device on the bus as the native helper sees it: what WebHID would give
/// the control panel for it (the same grouping and parsed collections as the
/// panel's own Bridge transport), plus the path of each of its collections and
/// the size of every report each declares, so the helper can send a report
/// down the path that declares it, sized the way Windows requires.
#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct DescribedDevice {
    pub key: String,
    pub vendor_id: u16,
    pub product_id: u16,
    pub product_name: String,
    collections: Vec<CollectionInfo>,
    paths: Vec<DescribedPath>,
    /// For Bridge's own device ids only; the helper never sees serials.
    #[serde(skip)]
    pub serial: String,
    /// False when the device was listed from enumeration alone, during a
    /// control panel session, and its descriptors are still to be read.
    #[serde(skip)]
    complete: bool,
}

impl DescribedDevice {
    pub(crate) fn described_fully(&self) -> bool {
        self.complete
    }
}

#[derive(Clone, Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct DescribedPath {
    path: String,
    collections: Vec<CollectionInfo>,
    /// Payload bytes (report id excluded) of each declared report, by id.
    input_reports: std::collections::BTreeMap<u8, usize>,
    output_reports: std::collections::BTreeMap<u8, usize>,
    feature_reports: std::collections::BTreeMap<u8, usize>,
}

fn report_bytes(bits: &HashMap<u8, usize>) -> std::collections::BTreeMap<u8, usize> {
    bits.iter()
        .map(|(id, bits)| (*id, bits.div_ceil(8)))
        .collect()
}

/// Devices already described, by grouping key. A device is opened to read its
/// descriptors only when it first appears or its paths change, not on every
/// scan.
static DESCRIBED: Mutex<Option<HashMap<Vec<u8>, DescribedDevice>>> = Mutex::new(None);

/// Orders descriptor reads against the start of a control-panel session.
/// `describe_devices` holds it shared from the moment it decides it may open
/// a device until it has finished opening them; a new session takes it
/// exclusively while it registers itself. So a session waits for in-flight
/// descriptor reads, and a read that starts afterwards sees the session and
/// stays off the hardware, instead of the two opening the same interfaces at
/// once (which Windows answers with `Access is denied`).
static SESSION_GATE: RwLock<()> = RwLock::new(());

/// Forgets every cached description. A mouse that slept through a suspend
/// comes back with new paths, and a description taken before it is not
/// worth trusting.
fn forget_described() {
    *DESCRIBED.lock().unwrap_or_else(PoisonError::into_inner) = None;
}

/// Every device on the bus that one of `filters` matches, described for the
/// native helper. Only matching collections' devices are opened, and only to
/// read their report descriptors; security keys and Logitech receiver child
/// nodes are left out, as the control panel's own listing leaves them out.
///
/// While the control panel holds a session no device is opened: one that has
/// not been described yet is listed from enumeration alone (usage pages, no
/// reports) and described properly once the session ends.
pub(crate) fn describe_devices(filters: &[HidFilter]) -> Result<Vec<DescribedDevice>, String> {
    let _gate = SESSION_GATE.read().unwrap_or_else(PoisonError::into_inner);
    let api = new_api().map_err(|error| error.to_string())?;
    let blocked = security_key_paths(&api);
    let mut wanted = HashSet::new();
    let mut groups = std::collections::BTreeMap::<Vec<u8>, Vec<hidapi::DeviceInfo>>::new();
    for info in api.device_list() {
        if blocked.contains(info.path()) || is_receiver_child(info.path()) {
            continue;
        }
        let group = device_group_key(info);
        if filters.iter().any(|filter| filter.matches_info(info)) {
            wanted.insert(group.clone());
        }
        groups.entry(group).or_default().push(info.clone());
    }
    groups.retain(|group, _| wanted.contains(group));

    let mut cache = DESCRIBED.lock().unwrap_or_else(PoisonError::into_inner);
    let cache = cache.get_or_insert_with(HashMap::new);
    cache.retain(|group, _| groups.contains_key(group));
    let may_open = !client_session_active();
    let mut described = Vec::with_capacity(groups.len());
    for (group, infos) in groups {
        let paths: std::collections::BTreeSet<String> = infos
            .iter()
            .map(|info| info.path().to_string_lossy().into_owned())
            .collect();
        let cached = cache.get(&group).filter(|device| {
            device.paths.len() == paths.len()
                && device.paths.iter().all(|path| paths.contains(&path.path))
        });
        let device = match cached {
            Some(device) => device.clone(),
            None => {
                let device = describe_group(&api, &group, &infos, may_open);
                // Only a description whose descriptors were really read is
                // remembered; one that fell back to enumeration (a mouse that
                // was asleep, a path that was busy) is retried on the next scan.
                if device.complete {
                    cache.insert(group, device.clone());
                }
                device
            }
        };
        if filters.iter().any(|filter| filter.matches_device(&device)) {
            described.push(device);
        }
    }
    Ok(described)
}

fn describe_group(
    api: &HidApi,
    group: &[u8],
    infos: &[hidapi::DeviceInfo],
    open: bool,
) -> DescribedDevice {
    let primary = &infos[0];
    let read_descriptor = open && primary.vendor_id() != RAZER_VENDOR_ID;
    let mut seen = HashSet::new();
    let mut collections = Vec::new();
    let mut paths = Vec::new();
    let mut complete = open;
    for info in infos {
        let path = info.path().to_owned();
        if !seen.insert(path.clone()) {
            continue;
        }
        let (path_collections, layout, parsed) = inspect_path(api, &path, infos, read_descriptor);
        // A descriptor that was meant to be read and was not leaves the
        // description incomplete, whatever the session state was.
        complete &= parsed || !read_descriptor;
        collections.extend(path_collections.iter().cloned());
        paths.push(DescribedPath {
            path: path.to_string_lossy().into_owned(),
            collections: path_collections,
            input_reports: report_bytes(&layout.input_bits),
            output_reports: report_bytes(&layout.output_bits),
            feature_reports: report_bytes(&layout.feature_bits),
        });
    }
    DescribedDevice {
        key: stable_device_key(group),
        vendor_id: primary.vendor_id(),
        product_id: primary.product_id(),
        product_name: infos
            .iter()
            .find_map(|info| info.product_string().filter(|name| !name.is_empty()))
            .unwrap_or_default()
            .to_owned(),
        collections,
        paths,
        serial: infos
            .iter()
            .find_map(|info| info.serial_number().filter(|serial| !serial.is_empty()))
            .unwrap_or_default()
            .to_owned(),
        complete,
    }
}

#[derive(Clone, Default)]
struct GlobalState {
    usage_page: u16,
    report_id: u8,
    report_size: u32,
    report_count: u32,
}

#[derive(Default)]
struct CollectionNode {
    info: CollectionInfo,
    parent: Option<usize>,
}

/// Deepest collection nesting accepted. Real devices nest a handful deep; a
/// descriptor from a hostile device could otherwise nest ~1,400 deep and
/// drive the recursive tree building and serialization.
const MAX_COLLECTION_DEPTH: usize = 64;

fn parse_report_descriptor(bytes: &[u8]) -> Result<(Vec<CollectionInfo>, ReportLayout), String> {
    let mut globals = GlobalState::default();
    let mut global_stack = Vec::new();
    let mut usages = Vec::<u32>::new();
    let mut nodes = Vec::<CollectionNode>::new();
    let mut collections = Vec::<usize>::new();
    let mut roots = Vec::<usize>::new();
    let mut layout = ReportLayout::default();
    let mut offset = 0;

    while offset < bytes.len() {
        let prefix = bytes[offset];
        offset += 1;
        if prefix == 0xfe {
            if offset + 2 > bytes.len() {
                return Err("truncated long HID item".into());
            }
            let size = bytes[offset] as usize;
            offset += 2;
            if offset + size > bytes.len() {
                return Err("truncated long HID item payload".into());
            }
            offset += size;
            continue;
        }

        let size = match prefix & 0x03 {
            0 => 0,
            1 => 1,
            2 => 2,
            _ => 4,
        };
        if offset + size > bytes.len() {
            return Err("truncated HID item payload".into());
        }
        let data = &bytes[offset..offset + size];
        offset += size;
        let value = item_value(data);
        let item_type = (prefix >> 2) & 0x03;
        let tag = prefix >> 4;

        match (item_type, tag) {
            (1, 0) => globals.usage_page = value as u16,
            (1, 7) => globals.report_size = value,
            (1, 8) => globals.report_id = value as u8,
            (1, 9) => globals.report_count = value,
            (1, 10) => global_stack.push(globals.clone()),
            (1, 11) => {
                globals = global_stack
                    .pop()
                    .ok_or_else(|| "HID descriptor popped an empty global stack".to_owned())?;
            }
            (2, 0) => usages.push(if size == 4 && value > u16::MAX as u32 {
                value
            } else {
                (u32::from(globals.usage_page) << 16) | (value & 0xffff)
            }),
            (0, 10) => {
                if collections.len() >= MAX_COLLECTION_DEPTH {
                    return Err("HID descriptor nests collections too deep".into());
                }
                let usage = usages.first().copied().unwrap_or(0);
                let index = nodes.len();
                let parent = collections.last().copied();
                nodes.push(CollectionNode {
                    info: CollectionInfo {
                        usage_page: (usage >> 16) as u16,
                        usage: usage as u16,
                        ..CollectionInfo::default()
                    },
                    parent,
                });
                if parent.is_none() {
                    roots.push(index);
                }
                collections.push(index);
                usages.clear();
            }
            (0, 12) => {
                collections
                    .pop()
                    .ok_or_else(|| "HID descriptor closed an unopened collection".to_owned())?;
                usages.clear();
            }
            (0, 8 | 9 | 11) => {
                if let Some(collection) = collections.last().copied() {
                    let item = ReportItem {
                        report_size: globals.report_size,
                        report_count: globals.report_count,
                    };
                    let reports = match tag {
                        8 => &mut nodes[collection].info.input_reports,
                        9 => &mut nodes[collection].info.output_reports,
                        _ => &mut nodes[collection].info.feature_reports,
                    };
                    append_report(reports, globals.report_id, item);
                    let bits = usize::try_from(globals.report_size)
                        .unwrap_or(usize::MAX)
                        .saturating_mul(
                            usize::try_from(globals.report_count).unwrap_or(usize::MAX),
                        );
                    let totals = match tag {
                        8 => &mut layout.input_bits,
                        9 => &mut layout.output_bits,
                        11 => &mut layout.feature_bits,
                        _ => {
                            unreachable!("only input, output, and feature items reach this branch")
                        }
                    };
                    *totals.entry(globals.report_id).or_default() = totals
                        .get(&globals.report_id)
                        .copied()
                        .unwrap_or_default()
                        .saturating_add(bits);
                }
                usages.clear();
            }
            (0, _) => usages.clear(),
            _ => {}
        }
    }

    if !collections.is_empty() {
        return Err("HID descriptor ended inside a collection".into());
    }
    let collections: Vec<CollectionInfo> = roots
        .into_iter()
        .map(|index| build_collection(index, &nodes))
        .collect();
    layout.system_inputs = system_input_reports(&collections);
    Ok((collections, layout))
}

fn item_value(bytes: &[u8]) -> u32 {
    bytes.iter().enumerate().fold(0, |value, (shift, byte)| {
        value | (u32::from(*byte) << (shift * 8))
    })
}

fn append_report(reports: &mut Vec<ReportInfo>, report_id: u8, item: ReportItem) {
    if let Some(report) = reports
        .iter_mut()
        .find(|report| report.report_id == report_id)
    {
        report.items.push(item);
    } else {
        reports.push(ReportInfo {
            report_id,
            items: vec![item],
        });
    }
}

fn build_collection(index: usize, nodes: &[CollectionNode]) -> CollectionInfo {
    let mut info = nodes[index].info.clone();
    info.children = nodes
        .iter()
        .enumerate()
        .filter_map(|(child, node)| (node.parent == Some(index)).then_some(child))
        .map(|child| build_collection(child, nodes))
        .collect();
    info
}

/// Bumped each time the machine resumes from sleep or hibernate.
static RESUME_GENERATION: AtomicU64 = AtomicU64::new(0);
static RESUME_WATCH: Once = Once::new();

/// A thread that sleeps in short steps can only wake late if the whole machine
/// was suspended, so a wall-clock jump well past the step means a resume. This
/// works the same on every platform without a hidden window or suspend hook.
pub(crate) fn start_resume_watch() {
    RESUME_WATCH.call_once(|| {
        let spawned = thread::Builder::new()
            .name("openmouse-resume-watch".into())
            .spawn(|| {
                let mut last = SystemTime::now();
                loop {
                    thread::sleep(RESUME_WATCH_STEP);
                    let now = SystemTime::now();
                    if now
                        .duration_since(last)
                        .is_ok_and(|gap| gap >= RESUME_GAP_THRESHOLD)
                    {
                        tracing::info!("System resume detected; HID handles will be reopened");
                        forget_described();
                        RESUME_GENERATION.fetch_add(1, Ordering::AcqRel);
                    }
                    last = now;
                }
            });
        if let Err(error) = spawned {
            tracing::warn!(%error, "could not start the resume watcher");
        }
    });
}

/// Counts the resumes seen so far, for background work that has no session
/// of its own to carry the news.
pub(crate) fn resume_generation() -> u64 {
    RESUME_GENERATION.load(Ordering::Acquire)
}

/// Whether the control panel currently has a HID websocket open. Bridge treats
/// that as a connected client, and background device reads stay off the
/// hardware meanwhile so they never interleave with the panel's traffic.
pub fn client_session_active() -> bool {
    ACTIVE_SESSIONS.load(Ordering::Acquire) > 0
}

struct ActiveSessionGuard;

impl ActiveSessionGuard {
    fn new() -> Self {
        // `device_access` covers native reads and writes; the gate covers
        // descriptor reads. Both are released once the count is final, which
        // is all a later reader needs to see before it stays away. Holding
        // either for the whole session would stall every native call that
        // should simply report the panel as the owner.
        let _access = crate::drivers::device_access();
        let _gate = SESSION_GATE.write().unwrap_or_else(PoisonError::into_inner);
        ACTIVE_SESSIONS.fetch_add(1, Ordering::AcqRel);
        Self
    }
}

impl Drop for ActiveSessionGuard {
    fn drop(&mut self) {
        ACTIVE_SESSIONS.fetch_sub(1, Ordering::AcqRel);
    }
}

/// Counts as an open control-panel HID session until dropped. The counter is
/// process-wide, so callers hold `drivers::TEST_NATIVE` alongside it to keep
/// other native tests from observing the session.
#[cfg(test)]
pub(crate) fn hold_client_session() -> impl Sized {
    ActiveSessionGuard::new()
}

pub async fn serve(mut socket: WebSocket) {
    let session_id = NEXT_SESSION_ID.fetch_add(1, Ordering::Relaxed);
    let Ok(_active) = tokio::task::spawn_blocking(ActiveSessionGuard::new).await else {
        return;
    };
    tracing::info!(session_id, "HID websocket connected");
    start_resume_watch();
    let mut resume_seen = RESUME_GENERATION.load(Ordering::Acquire);
    let mut resume_tick = tokio::time::interval(Duration::from_secs(1));
    let (input_tx, mut input_rx, mut failure_rx) = input_channel();
    let session = match HidSession::new(session_id, input_tx) {
        Ok(session) => Arc::new(Mutex::new(session)),
        Err(error) => {
            tracing::warn!(session_id, %error, "HID session initialization failed");
            let _ = send_json(&mut socket, &Reply::error(0, error)).await;
            return;
        }
    };

    loop {
        tokio::select! {
            biased;
            _ = failure_rx.changed() => {
                tracing::warn!(session_id, "HID input overflow; disconnecting session");
                break;
            }
            message = socket.recv() => {
                let Some(Ok(message)) = message else { break };
                let Message::Text(text) = message else {
                    if matches!(message, Message::Close(_)) { break; }
                    continue;
                };
                let request = match serde_json::from_str::<ClientMessage>(&text) {
                    Ok(request) => request,
                    Err(error) => {
                        tracing::warn!(session_id, %error, "Invalid HID websocket command");
                        if send_json(&mut socket, &Reply::error(0, format!("invalid HID command: {error}"))).await.is_err() {
                            break;
                        }
                        continue;
                    }
                };
                let request_id = request.id;
                let command = request.command.kind();
                let worker = Arc::clone(&session);
                let reply = match tokio::task::spawn_blocking(move || {
                    // A panicked command is answered below with its own error. Left
                    // poisoned, the lock would fail every later command, `list` too.
                    worker
                        .lock()
                        .unwrap_or_else(PoisonError::into_inner)
                        .execute(request)
                }).await {
                    Ok(reply) => reply,
                    Err(error) => {
                        tracing::error!(session_id, request_id, command, %error, "HID command panicked");
                        Reply::error(request_id, format!("native HID worker stopped: {error}"))
                    }
                };
                if send_json(&mut socket, &reply).await.is_err() { break; }
            }
            _ = resume_tick.tick() => {
                let generation = RESUME_GENERATION.load(Ordering::Acquire);
                if generation != resume_seen {
                    resume_seen = generation;
                    let worker = Arc::clone(&session);
                    let _ = tokio::task::spawn_blocking(move || {
                        worker
                            .lock()
                            .unwrap_or_else(PoisonError::into_inner)
                            .handle_resume();
                    }).await;
                }
            }
            report = input_rx.recv() => {
                let Some(report) = report else { break };
                if send_json(&mut socket, &report).await.is_err() { break; }
            }
        }
    }

    drop(session);
    note_session_ended(session_id);
    tracing::info!(session_id, "HID websocket disconnected");
}

trait HidSocket {
    fn send(
        &mut self,
        message: Message,
    ) -> impl std::future::Future<Output = Result<(), String>> + Send;
}

impl HidSocket for WebSocket {
    async fn send(&mut self, message: Message) -> Result<(), String> {
        WebSocket::send(self, message)
            .await
            .map_err(|error| error.to_string())
    }
}

async fn send_json(socket: &mut impl HidSocket, value: &impl Serialize) -> Result<(), String> {
    let json = serde_json::to_string(value).map_err(|error| error.to_string())?;
    tokio::time::timeout(SOCKET_SEND_TIMEOUT, socket.send(Message::Text(json.into())))
        .await
        .map_err(|_| "HID socket send deadline exceeded; session disconnected".to_owned())?
}

#[cfg(test)]
impl DescribedDevice {
    /// A described device with one collection per `(usage_page, usage)`.
    pub(crate) fn for_test(
        key: &str,
        vendor_id: u16,
        product_id: u16,
        serial: &str,
        usages: &[(u16, u16)],
    ) -> Self {
        Self {
            key: key.into(),
            vendor_id,
            product_id,
            product_name: String::new(),
            collections: usages
                .iter()
                .map(|(usage_page, usage)| CollectionInfo {
                    usage_page: *usage_page,
                    usage: *usage,
                    ..CollectionInfo::default()
                })
                .collect(),
            paths: Vec::new(),
            serial: serial.into(),
            complete: true,
        }
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_new_session_waits_for_an_in_flight_descriptor_read() {
        use std::sync::atomic::AtomicBool;
        let _serial = crate::drivers::TEST_NATIVE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let read = super::SESSION_GATE.read().unwrap();
        let started = std::sync::Arc::new(AtomicBool::new(false));
        let registered = std::sync::Arc::new(AtomicBool::new(false));
        let session = {
            let (started, registered) = (started.clone(), registered.clone());
            std::thread::spawn(move || {
                started.store(true, super::Ordering::Release);
                let guard = super::ActiveSessionGuard::new();
                registered.store(true, super::Ordering::Release);
                guard
            })
        };
        while !started.load(super::Ordering::Acquire) {
            std::thread::yield_now();
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
        // The read is still in flight, so the session has not registered and
        // a reader that checks now would still be allowed to open.
        assert!(!registered.load(super::Ordering::Acquire));
        assert!(!super::client_session_active());
        drop(read);
        let guard = session.join().unwrap();
        assert!(registered.load(super::Ordering::Acquire));
        assert!(super::client_session_active());
        drop(guard);
        assert!(!super::client_session_active());
    }

    #[test]
    fn a_filter_matches_a_device_by_product_and_any_collection_usage() {
        use super::{DescribedDevice, HidFilter};
        let filter = |product_id, usage_page, usage| HidFilter {
            vendor_id: Some(0x3434),
            product_id,
            usage_page,
            usage,
        };
        let receiver =
            DescribedDevice::for_test("k", 0x3434, 0xd05a, "", &[(0x01, 0x02), (0xffc1, 0x01)]);
        assert!(filter(Some(0xd05a), Some(0xffc1), Some(0x01)).matches_device(&receiver));
        assert!(filter(None, Some(0xffc1), None).matches_device(&receiver));
        assert!(filter(None, None, None).matches_device(&receiver));
        assert!(!filter(Some(0xd05b), None, None).matches_device(&receiver));
        assert!(!filter(None, Some(0xff0a), None).matches_device(&receiver));
        // The usage page and usage must be one collection's.
        assert!(!filter(None, Some(0xffc1), Some(0x02)).matches_device(&receiver));
    }

    #[test]
    fn a_list_request_may_carry_usages_and_older_ones_without_still_parse() {
        use super::{Command, UsageFilter};
        let with: Command = serde_json::from_str(
            r#"{"type":"list","vendorIds":[],"usages":[{"usagePage":65376,"usage":97}]}"#,
        )
        .expect("parses");
        let Command::List { usages, .. } = with else {
            panic!("a list command");
        };
        assert_eq!(
            usages,
            vec![UsageFilter {
                usage_page: 0xff60,
                usage: Some(0x61)
            }]
        );
        let without: Command =
            serde_json::from_str(r#"{"type":"list","vendorIds":[1]}"#).expect("parses");
        let Command::List { usages, .. } = without else {
            panic!("a list command");
        };
        assert!(usages.is_empty());
    }

    #[test]
    fn a_usage_filter_matches_its_page_and_usage_only() {
        use super::UsageFilter;
        let via = UsageFilter {
            usage_page: 0xff60,
            usage: Some(0x61),
        };
        assert!(via.matches(0xff60, 0x61));
        assert!(!via.matches(0xff60, 0x62));
        assert!(!via.matches(0x01, 0x06));
        let page = UsageFilter {
            usage_page: 0xff60,
            usage: None,
        };
        assert!(page.matches(0xff60, 0x01));
    }

    #[test]
    fn a_filter_without_a_vendor_matches_any_vendors_collection() {
        use super::{DescribedDevice, HidFilter};
        let via: HidFilter =
            serde_json::from_str(r#"{"usagePage":65376,"usage":97}"#).expect("parses");
        let board =
            DescribedDevice::for_test("k", 0x7470, 0x0002, "", &[(0x01, 0x06), (0xff60, 0x61)]);
        let plain = DescribedDevice::for_test("m", 0x7470, 0x0002, "", &[(0x01, 0x06)]);
        assert!(via.matches_device(&board));
        assert!(!via.matches_device(&plain));
    }

    #[test]
    fn device_keys_are_stable_and_never_carry_the_serial() {
        let receiver = grouped_device_key(0x046d, 0xc54d, b"/dev/hidraw2", Some("375D35803234"));
        let key = stable_device_key(&receiver);
        // Same device, another session or interface path: same key.
        assert_eq!(
            stable_device_key(&grouped_device_key(
                0x046d,
                0xc54d,
                b"/dev/hidraw4",
                Some("375D35803234")
            )),
            key
        );
        assert!(key.starts_with("hid-046dc54d-"), "{key}");
        assert!(!key.contains("375D35803234"));
        // Another receiver of the same model.
        assert_ne!(
            stable_device_key(&grouped_device_key(
                0x046d,
                0xc54d,
                b"/dev/hidraw2",
                Some("0000AAAA")
            )),
            key
        );
    }

    #[test]
    fn a_taken_key_gets_a_counter() {
        let (input_tx, _, _) = input_channel();
        let mut session = HidSession::new(u64::MAX - 41_140, input_tx).unwrap();
        session
            .device_keys
            .insert(b"a".to_vec(), "hid-12345678-00000001".into());
        assert_eq!(
            session.unused_key("hid-12345678-00000001".into()),
            "hid-12345678-00000001-2"
        );
        assert_eq!(session.unused_key("hid-other".into()), "hid-other");
    }

    #[test]
    fn only_the_kernels_receiver_children_are_left_out() {
        use super::is_receiver_child_uevent as child;
        // A mouse paired through a Logitech receiver, split out by hid-logitech-dj.
        assert!(child(
            "DRIVER=logitech-hidpp-device\nHID_ID=0003:0000046D:000040B7\n\
             HID_NAME=Logitech PRO X 2c\nHID_PHYS=usb-0000:00:14.0-9/input2:1\n"
        ));
        // The receiver itself.
        assert!(!child(
            "DRIVER=logitech-djreceiver\nHID_ID=0003:0000046D:0000C54D\n\
             HID_PHYS=usb-0000:00:14.0-9/input2\n"
        ));
        // A wired Logitech mouse on the same driver.
        assert!(!child(
            "DRIVER=logitech-hidpp-device\nHID_PHYS=usb-0000:00:14.0-3/input1\n"
        ));
        // A Bluetooth one: the physical path is an address.
        assert!(!child(
            "DRIVER=logitech-hidpp-device\nHID_ID=0005:0000046D:0000B023\n\
             HID_PHYS=aa:bb:cc:dd:ee:ff\n"
        ));
    }

    /// macOS seizes devices opened in exclusive mode, which stops a mouse's
    /// pointer collection from moving the cursor while Bridge holds it.
    #[cfg(target_os = "macos")]
    #[test]
    fn macos_opens_devices_without_seizing_them() {
        // Initialising IOHID traps on the headless macos-14 release runner;
        // Bridge CI still covers this on macOS 26.
        if std::env::var_os("OPENMOUSE_SKIP_IOHID_TEST").is_some() {
            return;
        }
        let api = new_api().expect("HID subsystem should initialize");
        assert!(!api.get_open_exclusive());
    }

    use super::*;

    /// Logitech receivers also split their report paths across several HID
    /// entries; used only to pin the grouping rule for them here.
    const LOGITECH_VENDOR_ID: u16 = 0x046D;

    struct FakeSocket {
        stalled: bool,
        frames: Vec<Message>,
    }

    impl HidSocket for FakeSocket {
        async fn send(&mut self, message: Message) -> Result<(), String> {
            if self.stalled {
                std::future::pending::<()>().await;
            }
            self.frames.push(message);
            Ok(())
        }
    }

    #[test]
    fn input_overflow_is_terminal_and_never_silently_accepts_reports() {
        let (tx, rx, failure) = input_channel();
        let report = || InputReport {
            kind: "inputreport",
            device: "fake".into(),
            report_id: 1,
            data: vec![7],
        };
        for _ in 0..INPUT_QUEUE_CAPACITY {
            tx.send(report()).unwrap();
        }
        assert!(tx.send(report()).is_err());
        assert!(*failure.borrow());
        assert_eq!(rx.len(), INPUT_QUEUE_CAPACITY);
        assert!(tx.send(report()).is_err());
    }

    #[tokio::test]
    async fn protocol_replies_are_delivered_or_fail_at_the_send_deadline() {
        let mut fast = FakeSocket {
            stalled: false,
            frames: Vec::new(),
        };
        send_json(&mut fast, &Reply::ok(77)).await.unwrap();
        let Message::Text(frame) = &fast.frames[0] else {
            panic!("expected text reply");
        };
        let reply: serde_json::Value = serde_json::from_str(frame).unwrap();
        assert_eq!(reply["id"], 77);
        assert_eq!(reply["ok"], true);
        let mut slow = FakeSocket {
            stalled: true,
            frames: Vec::new(),
        };
        let outcome = tokio::time::timeout(
            SOCKET_SEND_TIMEOUT + Duration::from_secs(1),
            send_json(&mut slow, &Reply::ok(78)),
        )
        .await
        .expect("send must return its explicit deadline error");
        assert!(outcome.unwrap_err().contains("deadline"));
        assert!(slow.frames.is_empty());
    }

    #[test]
    fn descriptor_becomes_webhid_collections_and_report_lengths() {
        let descriptor = [
            0x05, 0x01, // Usage Page (Generic Desktop)
            0x09, 0x02, // Usage (Mouse)
            0xa1, 0x01, // Collection (Application)
            0x85, 0x08, // Report ID 8
            0x75, 0x08, // Report Size 8
            0x95, 0x10, // Report Count 16
            0x81, 0x02, // Input
            0x91, 0x02, // Output
            0x85, 0x05, // Report ID 5
            0x95, 0x40, // Report Count 64
            0xb1, 0x02, // Feature
            0xc0, // End Collection
        ];
        let (collections, layout) = parse_report_descriptor(&descriptor).unwrap();
        assert_eq!(collections.len(), 1);
        assert_eq!(collections[0].usage_page, 1);
        assert_eq!(collections[0].usage, 2);
        assert_eq!(collections[0].input_reports[0].report_id, 8);
        assert_eq!(collections[0].input_reports[0].items[0].report_count, 16);
        assert_eq!(collections[0].output_reports[0].report_id, 8);
        assert_eq!(layout.output_bits.get(&8), Some(&128));
        assert_eq!(collections[0].feature_reports[0].report_id, 5);
        assert_eq!(layout.feature_buffer_len(5).unwrap(), 65);
        assert!(layout.input_uses_report_ids());
    }

    #[test]
    fn opaque_interfaces_do_not_merge_without_verified_physical_identity() {
        assert_ne!(
            grouped_device_key(0x046d, 0xc54d, b"opaque-A", None),
            grouped_device_key(0x046d, 0xc54d, b"opaque-B", None)
        );
        assert_eq!(
            grouped_device_key(0x046d, 0xc54d, b"opaque-A", None),
            grouped_device_key(0x046d, 0xc54d, b"opaque-A", None)
        );
        assert_ne!(
            grouped_device_key(0x046d, 0xc54d, b"opaque-A", None),
            grouped_device_key(0x1532, 0xc54d, b"opaque-A", None)
        );
        assert_ne!(
            grouped_device_key(0x046d, 0xc54d, b"opaque-A", Some("")),
            grouped_device_key(0x046d, 0xc54d, b"opaque-B", Some("")),
            "an empty serial is no identity"
        );
    }

    #[test]
    fn collections_of_one_serial_bearing_device_group_together() {
        assert_eq!(
            grouped_device_key(0x1532, 0x00b0, b"col01", Some("receiver-123")),
            grouped_device_key(0x1532, 0x00b0, b"col02", Some("receiver-123"))
        );
        assert_ne!(
            grouped_device_key(0x1532, 0x00b0, b"col01", Some("receiver-123")),
            grouped_device_key(0x1532, 0x00b0, b"col01", Some("receiver-456"))
        );
        // A serial that happens to equal another device's path is still a different identity.
        assert_ne!(
            grouped_device_key(0x1532, 0x00b0, b"same", Some("same")),
            grouped_device_key(0x1532, 0x00b0, b"same", None)
        );
    }

    #[test]
    fn a_report_goes_to_the_paths_that_declare_it_first() {
        let mut vendor = ReportLayout::default();
        vendor.feature_bits.insert(0x11, 160);
        vendor.output_bits.insert(0x10, 48);
        let mouse = ReportLayout::default();
        let mut second = ReportLayout::default();
        second.feature_bits.insert(0x11, 160);
        let layouts = [&mouse, &vendor, &second];
        assert_eq!(report_paths(&layouts, 0x11, true), vec![1, 2]);
        assert_eq!(report_paths(&layouts, 0x10, false), vec![1]);
        // Undeclared (a Razer path without parsed descriptors): every path is a candidate, tried in order.
        assert_eq!(report_paths(&layouts, 0x00, true), vec![0, 1, 2]);
        assert!(report_paths(&[], 0x11, true).is_empty());
    }

    #[test]
    fn concurrent_enumeration_does_not_crash() {
        // Unserialised hidapi enumeration crashes macOS with SIGTRAP, only now
        // and then, so this hammers it from several threads.
        let threads: Vec<_> = (0..6)
            .map(|_| {
                std::thread::spawn(|| {
                    for _ in 0..12 {
                        let mut api = new_api().expect("HID subsystem should initialize");
                        refresh_api(&mut api).expect("refresh");
                    }
                })
            })
            .collect();
        for thread in threads {
            thread.join().expect("enumeration thread");
        }
    }

    #[test]
    fn report_payload_never_reads_past_the_buffer() {
        // A full unnumbered Razer read: hidapi on Windows reports 92 bytes.
        let full = [0; RAZER_FEATURE_BUFFER_LEN];
        assert_eq!(
            report_payload(&full, RAZER_FEATURE_BUFFER_LEN + 1).len(),
            RAZER_FEATURE_BUFFER_LEN - 1
        );
        assert_eq!(report_payload(&[5, 1, 2, 3], 3), vec![1, 2]);
        assert!(report_payload(&full, 0).is_empty());
    }

    #[test]
    fn active_devices_prefer_the_most_recently_opened_device() {
        // A session id no other test uses, so the shared registry is ours.
        let session = u64::MAX - 41_137;
        note_session_ended(session);
        let summary = |key: &str, name: &str| DeviceSummary {
            key: key.into(),
            vendor_id: RAZER_VENDOR_ID,
            product_id: 0x00b0,
            product_name: name.into(),
            collections: Vec::new(),
        };
        note_device_opened(session, &summary("hid-1", "PRO SUPERLIGHT 2C"));
        note_device_opened(session, &summary("hid-2", "DeathAdder V3"));
        let names = active_devices()
            .iter()
            .map(|device| device.name.clone())
            .collect::<Vec<_>>();
        let newer = names.iter().position(|name| name == "DeathAdder V3");
        let older = names.iter().position(|name| name == "PRO SUPERLIGHT 2C");
        assert!(newer.is_some() && older.is_some() && newer < older);

        // Closing the current device falls back to the previous one, and a
        // dead session leaves no stale entry behind.
        note_device_closed(session, "hid-2");
        let names = active_devices()
            .iter()
            .map(|device| device.name.clone())
            .collect::<Vec<_>>();
        assert!(!names.iter().any(|name| name == "DeathAdder V3"));
        assert!(names.iter().any(|name| name == "PRO SUPERLIGHT 2C"));
        note_session_ended(session);
        assert!(
            active_devices()
                .iter()
                .all(|device| device.name != "PRO SUPERLIGHT 2C")
        );
    }

    #[test]
    fn inventory_removal_cleans_handles_and_preserves_other_sessions() {
        let session_id = u64::MAX - 41_138;
        let other_session_id = u64::MAX - 41_139;
        let (input_tx, _, _) = input_channel();
        let mut session = HidSession::new(session_id, input_tx).unwrap();
        for (key, vendor_id, name) in [
            ("hid-1", RAZER_VENDOR_ID, "unplugged-test-mouse"),
            ("hid-2", LOGITECH_VENDOR_ID, "remaining-test-mouse"),
        ] {
            let summary = DeviceSummary {
                key: key.into(),
                vendor_id,
                product_id: 1,
                product_name: name.into(),
                collections: Vec::new(),
            };
            session
                .device_keys
                .insert(key.as_bytes().to_vec(), key.into());
            session.candidates.insert(
                key.into(),
                Candidate {
                    paths: Vec::new(),
                    summary: summary.clone(),
                },
            );
            session.open_devices.insert(
                key.into(),
                OpenDevice {
                    paths: Vec::new(),
                    vendor_id,
                    listening: false,
                    stop: None,
                    readers: Vec::new(),
                },
            );
            session.listeners.insert(key.into());
            note_device_opened(session_id, &summary);
            if key == "hid-1" {
                note_device_opened(other_session_id, &summary);
            }
        }

        session
            .reconcile_inventory(&HashSet::from([b"hid-2".to_vec()]))
            .unwrap();
        assert!(!session.open_devices.contains_key("hid-1"));
        assert!(!session.candidates.contains_key("hid-1"));
        assert!(!session.listeners.contains("hid-1"));
        assert!(!session.device_keys.contains_key(b"hid-1".as_slice()));
        assert!(session.open("hid-1").is_err());
        assert!(session.open_devices.contains_key("hid-2"));
        {
            let registry = active_device_registry().lock().unwrap();
            assert!(!registry[&session_id].contains_key("hid-1"));
            assert!(registry[&session_id].contains_key("hid-2"));
            assert!(registry[&other_session_id].contains_key("hid-1"));
        }
        // Even an empty vendor filter must refresh the inventory and retire
        // the remaining synthetic device, while returning no devices.
        assert!(session.list(Vec::new(), Vec::new()).unwrap().is_empty());
        assert!(
            !active_device_registry()
                .lock()
                .unwrap()
                .contains_key(&session_id)
        );
        note_session_ended(other_session_id);
    }

    #[test]
    fn movement_and_key_presses_are_not_forwarded() {
        // The two interfaces of a Rapoo MT760 receiver that carry input.
        let layout = |hex: &str| {
            let bytes: Vec<u8> = (0..hex.len())
                .step_by(2)
                .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
                .collect();
            parse_report_descriptor(&bytes).unwrap().1
        };
        let mouse = layout(concat!(
            "05010902a1010901a1000509190129051500250175019505810275039501810105010930",
            "093116008026ff7f75109502810609381581257f750895018106050c0a38029501810",
            "6c0c0"
        ));
        assert_eq!(mouse.system_inputs, HashSet::from([0]));

        // Keyboard 1, system control 2, consumer 3, settings 0xba and 0xbb.
        let keys_and_settings = layout(concat!(
            "05010906a1018501050719e029e715002501750195088102950175088103950575010508",
            "19012905910295017503910395067508150025650507190029ff8100c005010980a10185",
            "0205011981298315002501950375018106950175058101c0050c0901a101850315002680",
            "0319002a8003751095018100c00600ff090ea10185ba7508951f150026ff000901810009",
            "019100c00600ff0902a10185bb75089506150026ff000902810009029100c0",
        ));
        assert_eq!(keys_and_settings.system_inputs, HashSet::from([1, 2]));

        // An id the vendor collection declares too is still forwarded.
        let collection = |usage_page, usage, report_id| CollectionInfo {
            usage_page,
            usage,
            input_reports: vec![ReportInfo {
                report_id,
                items: Vec::new(),
            }],
            ..CollectionInfo::default()
        };
        assert_eq!(
            system_input_reports(&[
                collection(0x01, 0x02, 1),
                collection(0x01, 0x06, 2),
                collection(0xff00, 0x01, 2),
            ]),
            HashSet::from([1])
        );
    }

    #[test]
    fn descriptor_preserves_nested_collections() {
        let descriptor = [
            0x06, 0x00, 0xff, // Usage Page 0xff00
            0x09, 0x01, 0xa1, 0x01, // top-level collection
            0x09, 0x02, 0xa1, 0x02, // child collection
            0x75, 0x01, 0x95, 0x08, 0x81, 0x02, // eight one-bit inputs
            0xc0, 0xc0,
        ];
        let (collections, _) = parse_report_descriptor(&descriptor).unwrap();
        assert_eq!(collections[0].usage_page, 0xff00);
        assert_eq!(collections[0].children.len(), 1);
        assert_eq!(collections[0].children[0].usage, 2);
        assert_eq!(
            collections[0].children[0].input_reports[0].items[0].report_size,
            1
        );
    }

    #[test]
    fn descriptor_nesting_is_capped() {
        let nested = |depth: usize| {
            let mut descriptor = vec![0x06, 0x00, 0xff, 0x09, 0x01];
            descriptor.extend(std::iter::repeat_n([0xa1, 0x02], depth).flatten());
            descriptor.extend(std::iter::repeat_n(0xc0, depth));
            descriptor
        };
        assert!(parse_report_descriptor(&nested(MAX_COLLECTION_DEPTH)).is_ok());
        assert!(parse_report_descriptor(&nested(MAX_COLLECTION_DEPTH + 1)).is_err());
        assert!(parse_report_descriptor(&nested(1_400)).is_err());
    }

    #[test]
    fn a_path_with_a_security_key_collection_is_blocked_whole() {
        let key = c"/dev/hidraw3";
        let mouse = c"/dev/hidraw1";
        let blocked = security_key_paths_in(
            [
                (mouse, 0x0001),
                (mouse, 0xff00),
                (key, 0x0001),
                (key, FIDO_USAGE_PAGE),
            ]
            .into_iter(),
        );
        assert!(blocked.contains(key));
        assert!(!blocked.contains(mouse));
    }

    #[test]
    fn beken_1d57_feature_lengths_stay_below_8bit_truncation_limit() {
        let expected = [
            (0x04, 56),
            (0x05, 15),
            (0x06, 9),
            (0x08, 59),
            (0x0A, 128),
            (0x0B, 8),
            (0xA0, 8),
        ];
        for (report_id, length) in expected {
            assert_eq!(beken_1d57_feature_buffer_len(report_id), Some(length));
            assert!(
                length < 256,
                "report 0x{report_id:02x} length {length} would truncate under 8-bit wLength"
            );
        }
        assert_eq!(beken_1d57_feature_buffer_len(0xFF), None);
    }
}
